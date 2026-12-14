//! Shared hunter against a mock visa portal.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use lightning_bot_api::hunter::{
    config::{HunterConfig, SubmitVia},
    events::{MemorySink, WorkerBooker},
    routes::{router, HunterState},
    Hunter, Registration, SessionState,
};
use serde_json::{json, Value};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

// {"alg":"none"}.{"exp":4102444800}
fn token(user: &str) -> String {
    format!("Bearer eyJhbGciOiJub25lIn0.eyJleHAiOjQxMDI0NDQ4MDB9.{user}")
}

fn registration(base: &str, user: &str, min: &str, max: &str) -> Registration {
    serde_json::from_value(json!({
        "baseUrl": base,
        "mode": "pending",
        "auth": { "authorization": token(user), "cookie": format!("sid={user}") },
        "availability": {
            "applicantId": format!("AP-{user}"), "applicationId": format!("APP-{user}"),
            "locationType": "POST", "postUserId": 483, "visaClass": "B1/B2", "visaType": "NIV"
        },
        "appointment": {
            "applicantId": format!("AP-{user}"), "applicantUUID": null, "applicationId": format!("APP-{user}"),
            "appointmentId": format!("A-{user}"), "appointmentLocationType": "POST", "postUserId": "483"
        },
        "preferences": { "minDate": min, "maxDate": max }
    }))
    .unwrap()
}

fn config(via: SubmitVia) -> HunterConfig {
    HunterConfig { submit_via: via, poll: Duration::from_millis(50), jitter_ms: 0, ..HunterConfig::default() }
}

struct NoBooker;
#[async_trait]
impl WorkerBooker for NoBooker {
    async fn book(&self, _r: Value, _t: Duration) -> Result<Value, String> {
        Err("unused".into())
    }
}

/// Echoes the submitted appointment back as booked, unless its slot is in
/// `conflicts` (409) or `fail` is set (500).
struct BookingResponder {
    conflicts: Vec<&'static str>,
    fail: bool,
}

impl Respond for BookingResponder {
    fn respond(&self, req: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let mut appt = body[0].clone();
        if self.conflicts.contains(&appt["slotId"].as_str().unwrap_or("")) {
            return ResponseTemplate::new(409);
        }
        if self.fail {
            return ResponseTemplate::new(500);
        }
        appt["appointmentStatus"] = json!("SCHEDULED");
        ResponseTemplate::new(200).set_body_json(json!([appt]))
    }
}

async fn portal(slots: Value) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/visaadministrationapi/v1/modifyslot/getFirstAvailableMonth"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "date": "2026-12-16T00:00:00.000+00:00", "message": "Slot is available", "present": true
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/visaadministrationapi/v1/modifyslot/getSlotDates"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            "2026-12-16T00:00:00.000+00:00", "2026-12-22T00:00:00.000+00:00", "2027-01-20T00:00:00.000+00:00"
        ])))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/visaadministrationapi/v1/modifyslot/getSlotTime"))
        .respond_with(ResponseTemplate::new(200).set_body_json(slots))
        .mount(&server)
        .await;
    server
}

fn slot(id: &str, time: &str) -> Value {
    json!({"slotId": id, "startTime": format!("2026-12-16T{time}:00.000+00:00"), "slotStatus": "UNBOOKED", "status": "A"})
}

fn three_slots() -> Value {
    json!([slot("S1", "07:30"), slot("S2", "07:45"), slot("S3", "08:00")])
}

async fn requests_to(server: &MockServer, p: &str) -> Vec<Request> {
    server.received_requests().await.unwrap().into_iter().filter(|r| r.url.path() == p).collect()
}

const SUBMIT: &str = "/visaappointmentapi/appointments/schedule/group";
const FIRST: &str = "/visaadministrationapi/v1/modifyslot/getFirstAvailableMonth";

async fn join(handles: Vec<(String, tokio::task::JoinHandle<()>)>) {
    for (_, h) in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn one_scan_books_every_signed_in_user_on_distinct_slots() {
    let server = portal(three_slots()).await;
    Mock::given(method("PUT"))
        .and(path(SUBMIT))
        .respond_with(BookingResponder { conflicts: vec![], fail: false })
        .mount(&server)
        .await;
    let sink = MemorySink::default();
    let hunter = Hunter::new(config(SubmitVia::Direct), Arc::new(sink.clone()), Arc::new(NoBooker));
    for user in ["u1", "u2", "u3"] {
        hunter.register(user, registration(&server.uri(), user, "2026-12-15", "2027-01-05")).unwrap();
    }

    // Scan with one user's token, then fan out to everyone.
    let entries = ["u1", "u2", "u3"];
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    assert_eq!(dates.len(), 2, "dates outside every window are dropped");
    join(hunter.fan_out(&dates, &ready)).await;

    assert_eq!(requests_to(&server, FIRST).await.len(), 1, "one shared scan");
    let confirmed = sink.of_type("BOOKING_CONFIRMED");
    assert_eq!(confirmed.len(), 3);
    let mut slots: Vec<&str> = confirmed.iter().map(|e| e["slotId"].as_str().unwrap()).collect();
    slots.sort();
    assert_eq!(slots, vec!["S1", "S2", "S3"], "each user gets a different slot");

    // Each booking carries the booking user's own token, cookie and context.
    let submits = requests_to(&server, SUBMIT).await;
    assert_eq!(submits.len(), 3);
    for req in submits {
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let user = body[0]["applicantId"].as_str().unwrap().trim_start_matches("AP-").to_string();
        assert_eq!(req.headers.get("authorization").unwrap().to_str().unwrap(), token(&user));
        assert_eq!(req.headers.get("cookie").unwrap().to_str().unwrap(), format!("sid={user}"));
    }
    for user in entries {
        assert_eq!(hunter.state_of(user), Some(SessionState::Booked));
    }
}

#[tokio::test]
async fn users_outside_the_dates_found_are_not_booked() {
    let server = portal(three_slots()).await;
    Mock::given(method("PUT"))
        .and(path(SUBMIT))
        .respond_with(BookingResponder { conflicts: vec![], fail: false })
        .mount(&server)
        .await;
    let sink = MemorySink::default();
    let hunter = Hunter::new(config(SubmitVia::Direct), Arc::new(sink.clone()), Arc::new(NoBooker));
    hunter.register("inside", registration(&server.uri(), "inside", "2026-12-15", "2027-01-05")).unwrap();
    hunter.register("later", registration(&server.uri(), "later", "2027-03-01", "2027-03-31")).unwrap();
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    join(hunter.fan_out(&dates, &ready)).await;
    assert_eq!(hunter.state_of("inside"), Some(SessionState::Booked));
    assert_eq!(hunter.state_of("later"), Some(SessionState::Ready));
    assert_eq!(requests_to(&server, SUBMIT).await.len(), 1);
}

#[tokio::test]
async fn conflict_falls_back_to_another_slot() {
    let server = portal(three_slots()).await;
    Mock::given(method("PUT"))
        .and(path(SUBMIT))
        .respond_with(BookingResponder { conflicts: vec!["S1"], fail: false })
        .mount(&server)
        .await;
    let sink = MemorySink::default();
    let hunter = Hunter::new(config(SubmitVia::Direct), Arc::new(sink.clone()), Arc::new(NoBooker));
    hunter.register("u1", registration(&server.uri(), "u1", "2026-12-15", "2027-01-05")).unwrap();
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    join(hunter.fan_out(&dates, &ready)).await;
    assert_eq!(sink.of_type("BOOKING_CONFLICT").len(), 1);
    let confirmed = sink.of_type("BOOKING_CONFIRMED");
    assert_eq!(confirmed[0]["slotId"], json!("S2"));
    assert_eq!(requests_to(&server, SUBMIT).await.len(), 2);
}

#[tokio::test]
async fn ambiguous_submit_is_verified_and_never_replayed() {
    let server = portal(three_slots()).await;
    Mock::given(method("PUT"))
        .and(path(SUBMIT))
        .respond_with(BookingResponder { conflicts: vec![], fail: true })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/visaappointmentapi/appointments/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let sink = MemorySink::default();
    let hunter = Hunter::new(config(SubmitVia::Direct), Arc::new(sink.clone()), Arc::new(NoBooker));
    hunter.register("u1", registration(&server.uri(), "u1", "2026-12-15", "2027-01-05")).unwrap();
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    join(hunter.fan_out(&dates, &ready)).await;
    assert_eq!(requests_to(&server, SUBMIT).await.len(), 1, "final mutation sent once");
    assert_eq!(requests_to(&server, "/visaappointmentapi/appointments/search").await.len(), 1);
    assert_eq!(sink.of_type("MANUAL_VERIFICATION").len(), 1);
    assert_eq!(hunter.state_of("u1"), Some(SessionState::Paused));
}

#[tokio::test]
async fn dry_run_builds_payload_without_submitting() {
    let server = portal(three_slots()).await;
    let sink = MemorySink::default();
    let cfg = HunterConfig { dry_run: true, ..config(SubmitVia::Direct) };
    let hunter = Hunter::new(cfg, Arc::new(sink.clone()), Arc::new(NoBooker));
    hunter.register("u1", registration(&server.uri(), "u1", "2026-12-15", "2027-01-05")).unwrap();
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    join(hunter.fan_out(&dates, &ready)).await;
    assert!(requests_to(&server, SUBMIT).await.is_empty());
    let dry = sink.of_type("DRY_RUN_BOOKING");
    assert_eq!(dry.len(), 1);
    assert_eq!(dry[0]["payload"]["slotId"], json!("S1"));
    assert_eq!(dry[0]["payload"]["appointmentDt"], json!("2026-12-16T00:00:00.000+00:00"));
    assert_eq!(hunter.state_of("u1"), Some(SessionState::Ready));
}

#[derive(Default, Clone)]
struct RecordingBooker {
    requests: Arc<Mutex<Vec<Value>>>,
}
#[async_trait]
impl WorkerBooker for RecordingBooker {
    async fn book(&self, request: Value, _t: Duration) -> Result<Value, String> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(json!({"outcome": "confirmed", "appointment": {"appointmentId": "X"}}))
    }
}

#[tokio::test]
async fn worker_mode_delegates_the_final_request() {
    let server = portal(three_slots()).await;
    let sink = MemorySink::default();
    let booker = RecordingBooker::default();
    let hunter = Hunter::new(config(SubmitVia::Worker), Arc::new(sink.clone()), Arc::new(booker.clone()));
    hunter.register("u1", registration(&server.uri(), "u1", "2026-12-15", "2027-01-05")).unwrap();
    hunter.register("u2", registration(&server.uri(), "u2", "2026-12-15", "2027-01-05")).unwrap();
    let ready = hunter.ready_sessions().await;
    let dates = hunter.scan_once(&ready[0], &ready).await.unwrap();
    join(hunter.fan_out(&dates, &ready)).await;
    assert!(requests_to(&server, SUBMIT).await.is_empty(), "Rust never submits in worker mode");
    let reqs = booker.requests.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r["type"] == "BOOK_REQUEST" && r["selectedDate"] == "2026-12-16"));
    assert_ne!(reqs[0]["selectedSlot"]["slotId"], reqs[1]["selectedSlot"]["slotId"]);
    assert_eq!(sink.of_type("BOOKING_CONFIRMED").len(), 2);
}

#[tokio::test]
async fn scan_rotates_tokens_and_skips_users_needing_sign_in() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(FIRST))
        .and(header("authorization", token("bad").as_str()))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(FIRST))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"present": false})))
        .mount(&server)
        .await;
    let sink = MemorySink::default();
    let hunter = Hunter::new(config(SubmitVia::Direct), Arc::new(sink.clone()), Arc::new(NoBooker));
    hunter.register("bad", registration(&server.uri(), "bad", "2026-12-15", "2027-01-05")).unwrap();
    hunter.register("good", registration(&server.uri(), "good", "2026-12-15", "2027-01-05")).unwrap();
    let task = tokio::spawn(Arc::clone(&hunter).run());
    tokio::time::sleep(Duration::from_millis(600)).await;
    task.abort();

    assert_eq!(hunter.state_of("bad"), Some(SessionState::NeedsReauth));
    let reauth = sink.of_type("REAUTH_REQUIRED");
    assert_eq!(reauth.len(), 1);
    assert_eq!(reauth[0]["sessionId"], json!("bad"));
    let scans = requests_to(&server, FIRST).await;
    let by_good = scans
        .iter()
        .filter(|r| r.headers.get("authorization").unwrap().to_str().unwrap() == token("good"))
        .count();
    assert_eq!(scans.len() - by_good, 1, "the expired user is not used again");
    assert!(by_good >= 3, "scans continue with the remaining user");

    // Signing in again puts the user back in the rotation.
    hunter.register("bad", registration(&server.uri(), "bad", "2026-12-15", "2027-01-05")).unwrap();
    assert_eq!(hunter.state_of("bad"), Some(SessionState::Ready));
}

#[tokio::test]
async fn internal_api_requires_the_shared_secret() {
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    let hunter = Hunter::new(config(SubmitVia::Worker), Arc::new(MemorySink::default()), Arc::new(NoBooker));
    let app = router(HunterState { hunter: Arc::clone(&hunter), secret: Some("s3cret".into()) });
    let body = serde_json::to_string(&json!({
        "auth": {"authorization": token("u1")},
        "availability": {}, "appointment": {}, "preferences": {"minDate": "2026-12-15"}
    }))
    .unwrap();
    let put = |secret: &str| {
        HttpRequest::put("/internal/hunt/sessions/u1")
            .header("content-type", "application/json")
            .header("x-hunter-secret", secret)
            .body(Body::from(body.clone()))
            .unwrap()
    };
    assert_eq!(app.clone().oneshot(put("wrong")).await.unwrap().status(), 401);
    assert_eq!(app.clone().oneshot(put("s3cret")).await.unwrap().status(), 200);
    assert_eq!(hunter.state_of("u1"), Some(SessionState::Ready));
    let del = HttpRequest::delete("/internal/hunt/sessions/u1")
        .header("x-hunter-secret", "s3cret")
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(del).await.unwrap().status(), 200);
    assert_eq!(hunter.state_of("u1"), None);
}
