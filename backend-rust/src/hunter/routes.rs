//! Internal API used by the Node backend. Every request must carry the shared
//! secret in `X-Hunter-Secret`.

use std::sync::Arc;

use axum::{
    extract::{Path, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, put},
    Json, Router,
};
use serde_json::{json, Value};

use super::{Hunter, Registration};

#[derive(Clone)]
pub struct HunterState {
    pub hunter: Arc<Hunter>,
    pub secret: Option<String>,
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn require_secret(State(state): State<HunterState>, req: Request, next: Next) -> Response {
    let Some(secret) = state.secret.as_deref().filter(|s| !s.is_empty()) else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": "HUNTER_SHARED_SECRET is not configured"})))
            .into_response();
    };
    let provided = req.headers().get("x-hunter-secret").and_then(|v| v.to_str().ok()).unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), secret.as_bytes()) {
        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauthorized"}))).into_response();
    }
    next.run(req).await
}

async fn upsert_session(
    State(state): State<HunterState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let registration: Registration = match serde_json::from_value(body) {
        Ok(r) => r,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({"error": format!("invalid registration: {e}")}))).into_response(),
    };
    match state.hunter.register(&id, registration) {
        Ok(s) => Json(json!({"ok": true, "sessionId": id, "state": s})).into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
    }
}

async fn delete_session(State(state): State<HunterState>, Path(id): Path<String>) -> Json<Value> {
    Json(json!({"ok": true, "removed": state.hunter.unregister(&id)}))
}

async fn status(State(state): State<HunterState>) -> Json<Value> {
    Json(state.hunter.status())
}

pub fn router(state: HunterState) -> Router {
    Router::new()
        .route("/internal/hunt/sessions/:id", put(upsert_session).delete(delete_session))
        .route("/internal/hunt/status", get(status))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_secret))
        .with_state(state)
}
