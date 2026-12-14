//! Shared date hunter.
//!
//! The Node backend keeps one browser per user for sign-in and token capture.
//! Each signed-in user registers their captured session here. A single scan
//! loop then looks for dates on behalf of everyone, taking turns on whose
//! token makes the request, and when dates appear it books for every user
//! whose date rules match, each with their own credentials and a different
//! slot.

pub mod client;
pub mod config;
pub mod dates;
pub mod events;
pub mod routes;
pub mod scheduler;
pub mod slots;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use client::{Auth, RequestOptions, VisaClient, VisaError};
use config::{HunterConfig, SubmitVia};
use dates::{build_month_scan_plan, fmt_date, month_range_for, parse_date, union_window, Mode, Preferences};
use events::{event, EventSink, WorkerBooker};
use scheduler::ScanScheduler;
use slots::{appointment_matches_submission, build_appointment_payload, list_usable_slots, Slot};

/// What a worker sends when its user is signed in and ready to hunt.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Registration {
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub mode: Mode,
    pub auth: Auth,
    /// applicantId, applicationId, locationType, postUserId, visaClass, visaType
    pub availability: Value,
    /// The appointment record used to build the booking payload.
    pub appointment: Value,
    #[serde(default)]
    pub preferences: Preferences,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionState {
    Ready,
    Booking,
    NeedsReauth,
    Booked,
    Paused,
    Blocked,
}

pub struct HuntSession {
    pub id: String,
    pub mode: Mode,
    pub availability: Value,
    pub appointment: Value,
    pub prefs: Preferences,
    pub current_appointment: Option<NaiveDate>,
    pub client: VisaClient,
    pub generation: u64,
}

struct Entry {
    session: Arc<HuntSession>,
    state: SessionState,
    cooldown_until: Option<Instant>,
    last_dry_run_key: Option<String>,
}

#[derive(Default)]
struct Stats {
    scans: u64,
    latency_total_ms: u64,
    last_first_available: Option<String>,
    rate_limited: u64,
    failures: u64,
    conflicts: u64,
    total_scans: u64,
    last_scan_at: Option<String>,
    last_dates_found: Vec<String>,
}

enum SubmitOutcome {
    Confirmed(Value),
    Conflict,
    DryRun(Value),
    Manual(String),
    Unauthorized,
    Failed(String),
}

pub struct Hunter {
    cfg: HunterConfig,
    entries: Mutex<HashMap<String, Entry>>,
    generation: AtomicU64,
    round_robin: AtomicUsize,
    events: Arc<dyn EventSink>,
    booker: Arc<dyn WorkerBooker>,
    claimed: Mutex<HashSet<String>>,
    wake: Notify,
    stats: Mutex<Stats>,
    throttle: Mutex<String>,
}

const DRY_RUN_COOLDOWN: Duration = Duration::from_secs(30);

impl Hunter {
    pub fn new(cfg: HunterConfig, events: Arc<dyn EventSink>, booker: Arc<dyn WorkerBooker>) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            entries: Mutex::new(HashMap::new()),
            generation: AtomicU64::new(0),
            round_robin: AtomicUsize::new(0),
            events,
            booker,
            claimed: Mutex::new(HashSet::new()),
            wake: Notify::new(),
            stats: Mutex::new(Stats::default()),
            throttle: Mutex::new("normal".into()),
        })
    }

    pub fn config(&self) -> &HunterConfig {
        &self.cfg
    }

    /// Adds a user or refreshes their credentials and context.
    pub fn register(&self, id: &str, reg: Registration) -> Result<SessionState, String> {
        let client = VisaClient::new(reg.base_url.as_deref(), reg.proxy_url.as_deref(), reg.auth)?;
        if client.token_expires_at().is_none() {
            tracing::warn!(session = id, "registered token has no readable expiry");
        }
        let current_appointment = reg
            .appointment
            .get("appointmentDt")
            .and_then(Value::as_str)
            .and_then(parse_date);
        let session = Arc::new(HuntSession {
            id: id.to_string(),
            mode: reg.mode,
            availability: reg.availability,
            appointment: reg.appointment,
            prefs: reg.preferences,
            current_appointment,
            client,
            generation: self.generation.fetch_add(1, Ordering::SeqCst) + 1,
        });
        let mut entries = self.entries.lock().unwrap();
        let state = match entries.get(id).map(|e| e.state) {
            // A booking in flight keeps going with the session it started with.
            Some(s @ (SessionState::Booking | SessionState::Booked | SessionState::Paused)) => s,
            _ => SessionState::Ready,
        };
        let (cooldown_until, last_dry_run_key) = entries
            .get(id)
            .map(|e| (e.cooldown_until, e.last_dry_run_key.clone()))
            .unwrap_or_default();
        entries.insert(id.to_string(), Entry { session, state, cooldown_until, last_dry_run_key });
        drop(entries);
        self.wake.notify_one();
        Ok(state)
    }

    pub fn unregister(&self, id: &str) -> bool {
        self.entries.lock().unwrap().remove(id).is_some()
    }

    pub fn state_of(&self, id: &str) -> Option<SessionState> {
        self.entries.lock().unwrap().get(id).map(|e| e.state)
    }

    fn set_state(&self, id: &str, state: SessionState) {
        if let Some(e) = self.entries.lock().unwrap().get_mut(id) {
            e.state = state;
        }
    }

    fn try_begin_booking(&self, id: &str, generation: u64) -> bool {
        let mut entries = self.entries.lock().unwrap();
        match entries.get_mut(id) {
            Some(e)
                if e.state == SessionState::Ready
                    && e.session.generation == generation
                    && e.cooldown_until.map_or(true, |t| Instant::now() >= t) =>
            {
                e.state = SessionState::Booking;
                true
            }
            _ => false,
        }
    }

    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// Ready sessions with a usable token, sorted by id. Sessions whose token
    /// has run out are asked to sign in again.
    pub async fn ready_sessions(&self) -> Vec<Arc<HuntSession>> {
        let lead = self.cfg.token_expiry_lead_ms;
        let now = Self::now_ms();
        let mut expired = Vec::new();
        let ready = {
            let mut entries = self.entries.lock().unwrap();
            let mut ready = Vec::new();
            for e in entries.values_mut() {
                if e.state != SessionState::Ready {
                    continue;
                }
                match e.session.client.token_expires_at() {
                    Some(exp) if exp - lead <= now => {
                        e.state = SessionState::NeedsReauth;
                        expired.push(e.session.id.clone());
                    }
                    _ => ready.push(e.session.clone()),
                }
            }
            ready.sort_by(|a, b| a.id.cmp(&b.id));
            ready
        };
        for id in expired {
            self.events
                .emit(event("REAUTH_REQUIRED", Some(&id), json!({"reason": "token_expired"})))
                .await;
        }
        ready
    }

    async fn forward_rotation(&self, session: &HuntSession) {
        if let Some(rotation) = session.client.take_rotation() {
            self.events
                .emit(event("AUTH_UPDATED", Some(&session.id), json!({"auth": rotation})))
                .await;
        }
    }

    async fn mark_needs_reauth(&self, session: &HuntSession, reason: &str) {
        self.set_state(&session.id, SessionState::NeedsReauth);
        self.events
            .emit(event("REAUTH_REQUIRED", Some(&session.id), json!({"reason": reason})))
            .await;
    }

    async fn mark_blocked(&self, session: &HuntSession) {
        self.set_state(&session.id, SessionState::Blocked);
        self.events.emit(event("BLOCKED", Some(&session.id), json!({}))).await;
    }

    /// One shared availability scan with `scanner`'s credentials. Returns every
    /// date found inside the combined window of `ready`.
    pub async fn scan_once(&self, scanner: &HuntSession, ready: &[Arc<HuntSession>]) -> Result<Vec<NaiveDate>, VisaError> {
        let started = Instant::now();
        let scan_opts = RequestOptions::scan(self.cfg.scan_timeout);
        let lookup_opts = RequestOptions::lookup(self.cfg.scan_timeout);
        let first = scanner.client.get_first_available_month(&scanner.availability, scan_opts).await;
        let first_date = first
            .as_ref()
            .ok()
            .filter(|v| v.get("present").and_then(Value::as_bool).unwrap_or(false))
            .and_then(|v| v.get("date").and_then(Value::as_str))
            .and_then(parse_date);
        {
            let mut stats = self.stats.lock().unwrap();
            if first.is_ok() {
                stats.scans += 1;
                stats.total_scans += 1;
                stats.latency_total_ms += started.elapsed().as_millis() as u64;
                stats.last_first_available = first_date.map(fmt_date);
                stats.last_scan_at = Some(chrono::Utc::now().to_rfc3339());
            }
        }
        first?;
        let Some(first_date) = first_date else {
            return Ok(vec![]);
        };

        let prefs: Vec<&Preferences> = ready.iter().map(|s| &s.prefs).collect();
        let (min, max) = union_window(&prefs);
        let plan: Vec<_> = build_month_scan_plan(first_date, min, max)
            .into_iter()
            .take(self.cfg.max_months)
            .collect();

        let mut found: Vec<NaiveDate> = Vec::new();
        for batch in plan.chunks(self.cfg.date_lookup_concurrency.max(1)) {
            let results = join_all(
                batch
                    .iter()
                    .map(|range| scanner.client.get_slot_dates(&scanner.availability, *range, lookup_opts)),
            )
            .await;
            for (range, result) in batch.iter().zip(results) {
                for raw in result? {
                    let date = match &raw {
                        Value::String(s) => parse_date(s),
                        Value::Object(_) => raw
                            .get("date")
                            .or_else(|| raw.get("slotDate"))
                            .and_then(Value::as_str)
                            .and_then(parse_date),
                        _ => None,
                    };
                    if let Some(d) = date.filter(|d| *d >= range.from && *d <= range.to) {
                        found.push(d);
                    }
                }
            }
            found.sort();
            found.dedup();
            // Stop once every user already has something to try.
            let all_covered = ready
                .iter()
                .all(|s| !s.prefs.order_candidates(&found, s.mode, s.current_appointment).is_empty());
            if all_covered {
                break;
            }
        }
        if !found.is_empty() {
            self.stats.lock().unwrap().last_dates_found = found.iter().copied().map(fmt_date).collect();
        }
        Ok(found)
    }

    /// Starts a booking task for every ready user with acceptable dates.
    /// Returns the ids that started booking.
    pub fn fan_out(self: &Arc<Self>, dates: &[NaiveDate], ready: &[Arc<HuntSession>]) -> Vec<(String, tokio::task::JoinHandle<()>)> {
        let mut started = Vec::new();
        for session in ready {
            let candidates = session.prefs.order_candidates(dates, session.mode, session.current_appointment);
            if candidates.is_empty() || !self.try_begin_booking(&session.id, session.generation) {
                continue;
            }
            let hunter = Arc::clone(self);
            let session = Arc::clone(session);
            let id = session.id.clone();
            let handle = tokio::spawn(async move { hunter.book_user(session, candidates).await });
            started.push((id, handle));
        }
        started
    }

    /// Slot options for one user, in their preference order, using their own
    /// credentials.
    async fn find_slots(&self, session: &HuntSession, candidates: &[NaiveDate]) -> Result<Vec<(NaiveDate, Slot)>, VisaError> {
        let opts = RequestOptions::lookup(self.cfg.scan_timeout);
        let mut options = Vec::new();
        for batch in candidates.chunks(self.cfg.slot_lookup_concurrency.max(1)) {
            let results = join_all(batch.iter().map(|date| {
                session
                    .client
                    .get_slot_time(&session.availability, *date, month_range_for(*date), opts)
            }))
            .await;
            let mut batch_has_slots = false;
            for (date, result) in batch.iter().zip(results) {
                let usable = list_usable_slots(&result?);
                batch_has_slots |= !usable.is_empty();
                options.extend(usable.into_iter().map(|slot| (*date, slot)));
            }
            if batch_has_slots {
                break;
            }
        }
        Ok(options)
    }

    fn claim(&self, slot_id: &str) -> bool {
        self.claimed.lock().unwrap().insert(slot_id.to_string())
    }

    fn release(&self, slot_id: &str) {
        self.claimed.lock().unwrap().remove(slot_id);
    }

    async fn book_user(self: Arc<Self>, session: Arc<HuntSession>, candidates: Vec<NaiveDate>) {
        let id = session.id.clone();
        let options = self.find_slots(&session, &candidates).await;
        self.forward_rotation(&session).await;
        let options = match options {
            Ok(o) => o,
            Err(VisaError::Unauthorized { .. }) => return self.mark_needs_reauth(&session, "slot_lookup_401").await,
            Err(VisaError::Forbidden { .. }) => return self.mark_blocked(&session).await,
            Err(e) => {
                tracing::warn!(session = %id, error = %e, "slot lookup failed");
                return self.set_state(&id, SessionState::Ready);
            }
        };
        if options.is_empty() {
            return self.set_state(&id, SessionState::Ready);
        }

        let max_attempts = 1 + self.cfg.conflict_fallback_limit;
        let mut attempts = 0;
        for (date, slot) in options {
            if attempts >= max_attempts {
                break;
            }
            // Another user is already submitting this slot.
            if !self.claim(&slot.slot_id) {
                continue;
            }
            attempts += 1;
            let outcome = self.submit(&session, date, &slot, attempts).await;
            self.forward_rotation(&session).await;
            let detail = json!({
                "selectedDate": fmt_date(date),
                "appointmentTime": slot.appointment_time(),
                "slotId": slot.slot_id,
            });
            match outcome {
                SubmitOutcome::Confirmed(appointment) => {
                    self.set_state(&id, SessionState::Booked);
                    let mut data = detail;
                    data["appointment"] = appointment;
                    self.events.emit(event("BOOKING_CONFIRMED", Some(&id), data)).await;
                    return;
                }
                SubmitOutcome::Conflict => {
                    self.release(&slot.slot_id);
                    self.stats.lock().unwrap().conflicts += 1;
                    self.events.emit(event("BOOKING_CONFLICT", Some(&id), detail)).await;
                }
                SubmitOutcome::DryRun(payload) => {
                    self.release(&slot.slot_id);
                    let key = format!("{}|{}", fmt_date(date), slot.slot_id);
                    let first_time = {
                        let mut entries = self.entries.lock().unwrap();
                        let entry = entries.get_mut(&id);
                        let first = entry.as_ref().map_or(false, |e| e.last_dry_run_key.as_deref() != Some(key.as_str()));
                        if let Some(e) = entry {
                            e.last_dry_run_key = Some(key);
                            e.cooldown_until = Some(Instant::now() + DRY_RUN_COOLDOWN);
                        }
                        first
                    };
                    if first_time {
                        let mut data = detail;
                        data["payload"] = payload;
                        self.events.emit(event("DRY_RUN_BOOKING", Some(&id), data)).await;
                    }
                    return self.set_state(&id, SessionState::Ready);
                }
                SubmitOutcome::Manual(reason) => {
                    self.set_state(&id, SessionState::Paused);
                    let mut data = detail;
                    data["reason"] = json!(reason);
                    self.events.emit(event("MANUAL_VERIFICATION", Some(&id), data)).await;
                    return;
                }
                SubmitOutcome::Unauthorized => {
                    self.release(&slot.slot_id);
                    return self.mark_needs_reauth(&session, "booking_401").await;
                }
                SubmitOutcome::Failed(reason) => {
                    self.release(&slot.slot_id);
                    let mut data = detail;
                    data["reason"] = json!(reason);
                    self.events.emit(event("BOOKING_FAILED", Some(&id), data)).await;
                    return self.set_state(&id, SessionState::Ready);
                }
            }
        }
        self.set_state(&id, SessionState::Ready);
    }

    async fn submit(&self, session: &HuntSession, date: NaiveDate, slot: &Slot, attempt: usize) -> SubmitOutcome {
        let payload = match build_appointment_payload(&session.appointment, date, slot, session.mode) {
            Ok(p) => p,
            Err(e) => return SubmitOutcome::Failed(e),
        };
        if self.cfg.dry_run {
            return SubmitOutcome::DryRun(payload);
        }
        self.events
            .emit(event(
                "BOOKING_SUBMITTED",
                Some(&session.id),
                json!({
                    "selectedDate": fmt_date(date),
                    "appointmentTime": slot.appointment_time(),
                    "slotId": slot.slot_id,
                    "attempt": attempt,
                    "via": if self.cfg.submit_via == SubmitVia::Worker { "worker" } else { "direct" },
                }),
            ))
            .await;
        match self.cfg.submit_via {
            SubmitVia::Worker => self.submit_via_worker(session, date, slot).await,
            SubmitVia::Direct => self.submit_direct(session, &payload).await,
        }
    }

    async fn submit_via_worker(&self, session: &HuntSession, date: NaiveDate, slot: &Slot) -> SubmitOutcome {
        let request = event(
            "BOOK_REQUEST",
            Some(&session.id),
            json!({ "selectedDate": fmt_date(date), "selectedSlot": slot.raw }),
        );
        match self.booker.book(request, self.cfg.booking_timeout).await {
            Ok(reply) => {
                let reason = reply.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                match reply.get("outcome").and_then(Value::as_str).unwrap_or("") {
                    "confirmed" => SubmitOutcome::Confirmed(reply.get("appointment").cloned().unwrap_or(Value::Null)),
                    "conflict" => SubmitOutcome::Conflict,
                    "unauthorized" => SubmitOutcome::Unauthorized,
                    "failed" => SubmitOutcome::Failed(reason),
                    // "manual" and anything unexpected: never replay.
                    _ => SubmitOutcome::Manual(if reason.is_empty() { "unrecognized worker reply".into() } else { reason }),
                }
            }
            // The worker may have sent the request; only a person can tell.
            Err(e) if e == "timeout" => SubmitOutcome::Manual("worker did not answer before the booking timeout".into()),
            // The backend refused or never received it, so nothing was sent.
            Err(e) => SubmitOutcome::Failed(e),
        }
    }

    async fn submit_direct(&self, session: &HuntSession, payload: &Value) -> SubmitOutcome {
        let reschedule = session.mode == Mode::Reschedule;
        let opts = RequestOptions::mutation(Duration::from_secs(30));
        let response = session.client.submit(payload, reschedule, opts).await;
        let failure = match response {
            Ok(body) => {
                let records = match body {
                    Value::Array(items) => items,
                    Value::Null => vec![],
                    other => vec![other],
                };
                if let Some(hit) = records.iter().find(|r| appointment_matches_submission(r, payload, session.mode)) {
                    return SubmitOutcome::Confirmed(hit.clone());
                }
                None
            }
            Err(VisaError::Conflict { .. }) => return SubmitOutcome::Conflict,
            Err(VisaError::Unauthorized { .. }) => return SubmitOutcome::Unauthorized,
            Err(e) => Some(e.to_string()),
        };
        // Unconfirmed outcome: one read-only check, never a replay.
        let application_id = payload.get("applicationId").cloned().unwrap_or(Value::Null);
        let lookup = session
            .client
            .search_appointments(&application_id, RequestOptions::lookup(self.cfg.scan_timeout))
            .await
            .unwrap_or_default();
        if let Some(hit) = lookup.iter().find(|r| appointment_matches_submission(r, payload, session.mode)) {
            return SubmitOutcome::Confirmed(hit.clone());
        }
        SubmitOutcome::Manual(match failure {
            Some(err) => format!("final request not confirmed after verification: {err}"),
            None => "final response did not match the selected appointment".into(),
        })
    }

    fn pick_scanner(&self, ready: &[Arc<HuntSession>]) -> Arc<HuntSession> {
        let index = self.round_robin.fetch_add(1, Ordering::Relaxed) % ready.len();
        Arc::clone(&ready[index])
    }

    async fn maybe_heartbeat(&self, last: &mut Instant) {
        if last.elapsed() < self.cfg.heartbeat {
            return;
        }
        *last = Instant::now();
        let summary = {
            let mut s = self.stats.lock().unwrap();
            let avg = if s.scans > 0 { s.latency_total_ms / s.scans } else { 0 };
            let summary = json!({
                "scans": s.scans,
                "averageLatencyMs": avg,
                "firstAvailable": s.last_first_available,
                "rateLimited": s.rate_limited,
                "failures": s.failures,
                "conflicts": s.conflicts,
            });
            s.scans = 0;
            s.latency_total_ms = 0;
            s.rate_limited = 0;
            s.failures = 0;
            s.conflicts = 0;
            summary
        };
        let sessions: Vec<Value> = self
            .entries
            .lock()
            .unwrap()
            .values()
            .map(|e| json!({"sessionId": e.session.id, "state": e.state}))
            .collect();
        if sessions.is_empty() {
            return;
        }
        let mut data = summary;
        data["throttle"] = json!(*self.throttle.lock().unwrap());
        data["sessions"] = json!(sessions);
        self.events.emit(event("SCAN_HEARTBEAT", None, data)).await;
    }

    /// The single shared scan loop. Runs forever.
    pub async fn run(self: Arc<Self>) {
        let mut scheduler = ScanScheduler::new(self.cfg.poll.as_millis() as u64, self.cfg.jitter_ms);
        let mut last_heartbeat = Instant::now();
        tracing::info!(
            dry_run = self.cfg.dry_run,
            submit_via = ?self.cfg.submit_via,
            poll_ms = self.cfg.poll.as_millis() as u64,
            "shared hunter started"
        );
        loop {
            let ready = self.ready_sessions().await;
            if ready.is_empty() {
                tokio::select! {
                    _ = self.wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
                self.maybe_heartbeat(&mut last_heartbeat).await;
                continue;
            }
            let scanner = self.pick_scanner(&ready);
            let started = Instant::now();
            let result = self.scan_once(&scanner, &ready).await;
            self.forward_rotation(&scanner).await;
            let wait = match result {
                Ok(dates) => {
                    scheduler.on_success();
                    if !dates.is_empty() {
                        // Re-read states: a user may have changed while scanning.
                        let ready_now = self.ready_sessions().await;
                        self.fan_out(&dates, &ready_now);
                    }
                    scheduler.delay_until_next_scan(started)
                }
                Err(VisaError::Unauthorized { .. }) => {
                    // Rotate to the next user right away.
                    self.mark_needs_reauth(&scanner, "scan_401").await;
                    Duration::ZERO
                }
                Err(VisaError::Forbidden { .. }) => {
                    self.mark_blocked(&scanner).await;
                    Duration::ZERO
                }
                Err(VisaError::RateLimited { retry_after_ms, .. }) => {
                    self.stats.lock().unwrap().rate_limited += 1;
                    scheduler.on_rate_limited(retry_after_ms)
                }
                Err(e) => {
                    self.stats.lock().unwrap().failures += 1;
                    tracing::warn!(scanner = %scanner.id, error = %e, "shared scan failed");
                    scheduler.on_failure()
                }
            };
            *self.throttle.lock().unwrap() = scheduler.throttle_state();
            self.maybe_heartbeat(&mut last_heartbeat).await;
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }

    pub fn status(&self) -> Value {
        let stats = self.stats.lock().unwrap();
        let sessions: Vec<Value> = {
            let entries = self.entries.lock().unwrap();
            let mut list: Vec<Value> = entries
                .values()
                .map(|e| {
                    json!({
                        "sessionId": e.session.id,
                        "state": e.state,
                        "mode": e.session.mode,
                        "minDate": e.session.prefs.min_date.map(fmt_date),
                        "maxDate": e.session.prefs.max_date.map(fmt_date),
                        "tokenExpiresAt": e.session.client.token_expires_at(),
                    })
                })
                .collect();
            list.sort_by(|a, b| a["sessionId"].as_str().cmp(&b["sessionId"].as_str()));
            list
        };
        json!({
            "sessions": sessions,
            "totalScans": stats.total_scans,
            "lastScanAt": stats.last_scan_at,
            "lastFirstAvailable": stats.last_first_available,
            "lastDatesFound": stats.last_dates_found,
            "throttle": *self.throttle.lock().unwrap(),
            "dryRun": self.cfg.dry_run,
            "submitVia": if self.cfg.submit_via == SubmitVia::Worker { "worker" } else { "direct" },
        })
    }
}
