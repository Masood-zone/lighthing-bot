//! Per-user visa platform client, ported from
//! `backend/src/services/visaApi/visaApiClient.js`.
//!
//! Each registered user gets their own client: their bearer token, refresh and
//! CSRF headers, cookies and proxy. Rotated tokens returned in response headers
//! are kept so the next request uses them, and reported to the owning worker so
//! the browser session never drifts from the API session.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use super::dates::{fmt_date, MonthRange};

pub const DEFAULT_BASE_URL: &str = "https://www.usvisaappt.com";

#[derive(Debug, Error, Clone, PartialEq)]
pub enum VisaError {
    #[error("{op}: HTTP 401 unauthorized")]
    Unauthorized { op: &'static str },
    #[error("{op}: HTTP 403 forbidden")]
    Forbidden { op: &'static str },
    #[error("{op}: HTTP 409 slot conflict")]
    Conflict { op: &'static str },
    #[error("{op}: HTTP 429 rate limited")]
    RateLimited { op: &'static str, retry_after_ms: Option<u64> },
    #[error("{op}: platform unavailable ({detail})")]
    Unavailable { op: &'static str, detail: String },
    #[error("{op}: HTTP {status} rejected")]
    Rejected { op: &'static str, status: u16, body: String },
    #[error("{op}: unexpected response ({detail})")]
    Contract { op: &'static str, detail: String },
}

impl VisaError {
    fn retryable_read(&self) -> bool {
        matches!(self, VisaError::RateLimited { .. } | VisaError::Unavailable { .. })
    }
}

/// Authentication captured by the worker's browser session.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Auth {
    /// `Bearer <jwt>`; a bare token is accepted and normalized.
    pub authorization: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default)]
    pub csrf_token: Option<String>,
    #[serde(default)]
    pub correlation_key: Option<String>,
    #[serde(default)]
    pub language_id: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    /// `name=value; name2=value2` for the platform origin.
    #[serde(default)]
    pub cookie: Option<String>,
    /// Epoch milliseconds.
    #[serde(default)]
    pub token_expires_at: Option<i64>,
}

fn normalize_bearer(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.to_ascii_lowercase().starts_with("bearer ") {
        format!("Bearer {}", trimmed[7..].trim())
    } else {
        format!("Bearer {trimmed}")
    }
}

/// Reads the `exp` claim of a JWT without verifying it, in epoch milliseconds.
pub fn decode_jwt_exp(bearer: &str) -> Option<i64> {
    use base64_lite::decode_url;
    let token = bearer.trim().trim_start_matches("Bearer ").trim();
    let payload = token.split('.').nth(1)?;
    let bytes = decode_url(payload)?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    value.get("exp")?.as_i64().map(|s| s * 1000)
}

/// Auth values that changed because the platform rotated them.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AuthRotation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub csrf_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_expires_at: Option<i64>,
}

impl AuthRotation {
    pub fn is_empty(&self) -> bool {
        *self == AuthRotation::default()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RequestOptions {
    pub max_attempts: u32,
    pub timeout: Duration,
    pub retry_delay: Duration,
}

impl RequestOptions {
    /// Hot-path reads fail fast: the next scheduled scan is the retry.
    pub fn scan(timeout: Duration) -> Self {
        Self { max_attempts: 1, timeout, retry_delay: Duration::ZERO }
    }
    pub fn lookup(timeout: Duration) -> Self {
        Self { max_attempts: 2, timeout, retry_delay: Duration::from_millis(150) }
    }
    pub fn mutation(timeout: Duration) -> Self {
        Self { max_attempts: 1, timeout, retry_delay: Duration::ZERO }
    }
}

struct State {
    auth: Auth,
    cookies: BTreeMap<String, String>,
    rotation: AuthRotation,
}

pub struct VisaClient {
    http: reqwest::Client,
    base_url: String,
    state: Mutex<State>,
}

fn parse_cookie_header(raw: &str) -> BTreeMap<String, String> {
    raw.split(';')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            let name = name.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.trim().to_string()))
        })
        .collect()
}

impl VisaClient {
    pub fn new(base_url: Option<&str>, proxy_url: Option<&str>, auth: Auth) -> Result<Self, String> {
        let mut builder = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30));
        if let Some(proxy) = proxy_url.map(str::trim).filter(|p| !p.is_empty()) {
            let proxy = if proxy.contains("://") { proxy.to_string() } else { format!("http://{proxy}") };
            builder = builder.proxy(reqwest::Proxy::all(&proxy).map_err(|e| format!("invalid proxy: {e}"))?);
        }
        let http = builder.build().map_err(|e| format!("http client: {e}"))?;
        let cookies = auth.cookie.as_deref().map(parse_cookie_header).unwrap_or_default();
        let mut auth = auth;
        auth.authorization = normalize_bearer(&auth.authorization);
        if auth.token_expires_at.is_none() {
            auth.token_expires_at = decode_jwt_exp(&auth.authorization);
        }
        Ok(Self {
            http,
            base_url: base_url.unwrap_or(DEFAULT_BASE_URL).trim_end_matches('/').to_string(),
            state: Mutex::new(State { auth, cookies, rotation: AuthRotation::default() }),
        })
    }

    pub fn token_expires_at(&self) -> Option<i64> {
        self.state.lock().unwrap().auth.token_expires_at
    }

    /// Takes the auth values rotated since the last call, if any.
    pub fn take_rotation(&self) -> Option<AuthRotation> {
        let mut state = self.state.lock().unwrap();
        let rotation = std::mem::take(&mut state.rotation);
        (!rotation.is_empty()).then_some(rotation)
    }

    fn headers(&self, json_body: bool) -> HeaderMap {
        let state = self.state.lock().unwrap();
        let auth = &state.auth;
        let mut h = HeaderMap::new();
        let mut put = |name: &'static str, value: &str| {
            if let Ok(v) = HeaderValue::from_str(value) {
                h.insert(name, v);
            }
        };
        put("accept", "application/json, text/plain, */*");
        put("languageid", auth.language_id.as_deref().unwrap_or("1"));
        let referer = auth
            .referer
            .clone()
            .unwrap_or_else(|| format!("{}/visaapplicantui/", self.base_url));
        put("referer", &referer);
        if !auth.authorization.is_empty() {
            put("authorization", &auth.authorization);
        }
        if let Some(v) = &auth.refresh_token {
            put("refreshtoken", v);
        }
        if let Some(v) = &auth.csrf_token {
            put("csrftoken", v);
        }
        if let Some(v) = &auth.correlation_key {
            put("x-correlation-key", v);
        }
        if let Some(v) = &auth.user_agent {
            put("user-agent", v);
        }
        if json_body {
            put("content-type", "application/json");
        }
        if !state.cookies.is_empty() {
            let cookie = state
                .cookies
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            put("cookie", &cookie);
        }
        h
    }

    fn absorb_response_headers(&self, headers: &HeaderMap) {
        let get = |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let mut state = self.state.lock().unwrap();
        if let Some(raw) = get("authorization").filter(|s| !s.trim().is_empty()) {
            let bearer = normalize_bearer(&raw);
            if bearer != state.auth.authorization {
                let exp = decode_jwt_exp(&bearer);
                state.auth.authorization = bearer.clone();
                state.auth.token_expires_at = exp.or(state.auth.token_expires_at);
                state.rotation.authorization = Some(bearer);
                state.rotation.token_expires_at = state.auth.token_expires_at;
            }
        }
        if let Some(refresh) = get("refreshtoken").filter(|s| !s.is_empty()) {
            if state.auth.refresh_token.as_deref() != Some(refresh.as_str()) {
                state.auth.refresh_token = Some(refresh.clone());
                state.rotation.refresh_token = Some(refresh);
            }
        }
        if let Some(csrf) = get("csrftoken").filter(|s| !s.is_empty()) {
            if state.auth.csrf_token.as_deref() != Some(csrf.as_str()) {
                state.auth.csrf_token = Some(csrf.clone());
                state.rotation.csrf_token = Some(csrf);
            }
        }
        for set_cookie in headers.get_all("set-cookie") {
            if let Some((name, value)) = set_cookie
                .to_str()
                .ok()
                .and_then(|s| s.split(';').next())
                .and_then(|pair| pair.split_once('='))
            {
                state.cookies.insert(name.trim().to_string(), value.trim().to_string());
            }
        }
    }

    fn classify(op: &'static str, status: u16, retry_after_ms: Option<u64>, body: &str) -> VisaError {
        match status {
            401 => VisaError::Unauthorized { op },
            403 => VisaError::Forbidden { op },
            409 => VisaError::Conflict { op },
            429 => VisaError::RateLimited { op, retry_after_ms },
            500 | 502 | 503 | 504 => VisaError::Unavailable { op, detail: format!("HTTP {status}") },
            _ => VisaError::Rejected { op, status, body: body.chars().take(500).collect() },
        }
    }

    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        op: &'static str,
        read_only: bool,
        opts: RequestOptions,
    ) -> Result<Value, VisaError> {
        let url = format!("{}{}", self.base_url, path);
        let attempts = opts.max_attempts.max(1);
        let mut attempt = 1;
        loop {
            let mut req = self
                .http
                .request(method.clone(), &url)
                .headers(self.headers(body.is_some()))
                .timeout(opts.timeout);
            if let Some(b) = body {
                req = req.body(serde_json::to_vec(b).expect("json body"));
            }
            let result = match req.send().await {
                Ok(resp) => {
                    self.absorb_response_headers(resp.headers());
                    let status = resp.status().as_u16();
                    let retry_after_ms = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.trim().parse::<f64>().ok())
                        .map(|s| (s * 1000.0).max(0.0) as u64);
                    let text = resp.text().await.unwrap_or_default();
                    if (200..300).contains(&status) {
                        Ok(serde_json::from_str(&text).unwrap_or(Value::String(text)))
                    } else {
                        Err(Self::classify(op, status, retry_after_ms, &text))
                    }
                }
                Err(e) => Err(VisaError::Unavailable { op, detail: transport_detail(&e) }),
            };
            match result {
                Err(err) if read_only && attempt < attempts && err.retryable_read() => {
                    let delay = match &err {
                        VisaError::RateLimited { retry_after_ms: Some(ms), .. } => Duration::from_millis(*ms),
                        _ => opts.retry_delay,
                    };
                    tracing::warn!(op, attempt, error = %err, "visa read retry");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    fn expect_array(op: &'static str, value: Value) -> Result<Vec<Value>, VisaError> {
        match value {
            Value::Array(items) => Ok(items),
            other => Err(VisaError::Contract {
                op,
                detail: format!("expected array, got {}", type_name(&other)),
            }),
        }
    }

    /// `{present, date}` for the first month with any availability.
    pub async fn get_first_available_month(&self, availability: &Value, opts: RequestOptions) -> Result<Value, VisaError> {
        let body = json!({
            "applicantId": availability.get("applicantId"),
            "applicationId": availability.get("applicationId"),
            "locationType": availability.get("locationType"),
            "postUserId": availability.get("postUserId"),
            "visaClass": availability.get("visaClass"),
            "visaType": availability.get("visaType"),
        });
        self.request(
            reqwest::Method::POST,
            "/visaadministrationapi/v1/modifyslot/getFirstAvailableMonth",
            Some(&body),
            "getFirstAvailableMonth",
            true,
            opts,
        )
        .await
    }

    pub async fn get_slot_dates(&self, availability: &Value, range: MonthRange, opts: RequestOptions) -> Result<Vec<Value>, VisaError> {
        let body = json!({
            "fromDate": fmt_date(range.from),
            "toDate": fmt_date(range.to),
            "postUserId": availability.get("postUserId"),
            "applicantId": availability.get("applicantId"),
            "applicationId": availability.get("applicationId"),
            "locationType": availability.get("locationType"),
            "visaClass": availability.get("visaClass"),
            "visaType": availability.get("visaType"),
        });
        let value = self
            .request(
                reqwest::Method::POST,
                "/visaadministrationapi/v1/modifyslot/getSlotDates",
                Some(&body),
                "getAvailableDates",
                true,
                opts,
            )
            .await?;
        Self::expect_array("getAvailableDates", value)
    }

    pub async fn get_slot_time(
        &self,
        availability: &Value,
        slot_date: chrono::NaiveDate,
        range: MonthRange,
        opts: RequestOptions,
    ) -> Result<Vec<Value>, VisaError> {
        let body = json!({
            "fromDate": fmt_date(range.from),
            "toDate": fmt_date(range.to),
            "postUserId": availability.get("postUserId"),
            "applicantId": availability.get("applicantId"),
            "applicationId": availability.get("applicationId"),
            "slotDate": fmt_date(slot_date),
            "visaClass": availability.get("visaClass"),
            "visaType": availability.get("visaType"),
        });
        let value = self
            .request(
                reqwest::Method::POST,
                "/visaadministrationapi/v1/modifyslot/getSlotTime",
                Some(&body),
                "getAvailableTimeSlots",
                true,
                opts,
            )
            .await?;
        Self::expect_array("getAvailableTimeSlots", value)
    }

    pub async fn search_appointments(&self, application_id: &Value, opts: RequestOptions) -> Result<Vec<Value>, VisaError> {
        let id = match application_id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let body = json!({
            "operation": "AND",
            "searchObjects": [{"key": "applicationId", "value": id, "fieldType": "STRING", "operation": "EQUAL"}]
        });
        let value = self
            .request(
                reqwest::Method::POST,
                "/visaappointmentapi/appointments/search",
                Some(&body),
                "searchCurrentAppointments",
                true,
                opts,
            )
            .await?;
        Self::expect_array("searchCurrentAppointments", value)
    }

    /// The single final mutation. Never retried.
    pub async fn submit(&self, payload: &Value, reschedule: bool, opts: RequestOptions) -> Result<Value, VisaError> {
        let (path, op) = if reschedule {
            ("/visaappointmentapi/appointments/reschedule", "submitRescheduleAppointment")
        } else {
            ("/visaappointmentapi/appointments/schedule/group", "submitPendingAppointment")
        };
        let body = Value::Array(vec![payload.clone()]);
        self.request(reqwest::Method::PUT, path, Some(&body), op, false, RequestOptions { max_attempts: 1, ..opts })
            .await
    }
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn transport_detail(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".into()
    } else if e.is_connect() {
        "connect failed".into()
    } else {
        "network error".into()
    }
}

/// Minimal URL-safe base64 decoder for JWT payloads, so no extra crate is
/// needed for one claim.
mod base64_lite {
    pub fn decode_url(input: &str) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(input.len() * 3 / 4);
        let mut buf = 0u32;
        let mut bits = 0;
        for c in input.bytes() {
            let v = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'-' | b'+' => 62,
                b'_' | b'/' => 63,
                b'=' => break,
                _ => return None,
            } as u32;
            buf = (buf << 6) | v;
            bits += 6;
            if bits >= 8 {
                bits -= 8;
                out.push((buf >> bits) as u8);
                buf &= (1 << bits) - 1;
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_jwt_exp() {
        // {"alg":"none"}.{"exp":1800000000}.sig
        let token = "eyJhbGciOiJub25lIn0.eyJleHAiOjE4MDAwMDAwMDB9.c2ln";
        assert_eq!(decode_jwt_exp(&format!("Bearer {token}")), Some(1_800_000_000_000));
        assert_eq!(decode_jwt_exp("garbage"), None);
    }

    #[test]
    fn normalizes_bearer() {
        assert_eq!(normalize_bearer("abc"), "Bearer abc");
        assert_eq!(normalize_bearer("bearer  abc"), "Bearer abc");
        assert_eq!(normalize_bearer(""), "");
    }

    #[test]
    fn parses_cookie_header() {
        let c = parse_cookie_header("a=1; b = 2;;c");
        assert_eq!(c.get("a").unwrap(), "1");
        assert_eq!(c.get("b").unwrap(), "2");
        assert_eq!(c.len(), 2);
    }
}
