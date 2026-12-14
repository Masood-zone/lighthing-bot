mod errors;
mod middleware;
mod models;
mod routes;
mod services;

use axum::Router;
use dotenvy::dotenv;
use lightning_bot_api::hunter::{
    config::HunterConfig,
    events::{EventSink, HttpCallback, LogSink, WorkerBooker},
    routes::{self as hunter_routes, HunterState},
    Hunter,
};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use tower_http::{
    cors::{Any, CorsLayer},
    timeout::TimeoutLayer,
    trace::TraceLayer,
};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

#[tokio::main]
async fn main() {
    // Load .env
    dotenv().ok();

    // Init tracing
    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new(
            std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into()),
        ))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let hunter = build_hunter();
    tokio::spawn(Arc::clone(&hunter).run());
    let secret = std::env::var("HUNTER_SHARED_SECRET").ok().filter(|s| !s.trim().is_empty());
    if secret.is_none() {
        tracing::warn!("HUNTER_SHARED_SECRET is not set; the internal hunter API will refuse requests");
    }
    let app = build_router().merge(hunter_routes::router(HunterState { hunter, secret }));

    let port: u16 = std::env::var("PORT")
        .unwrap_or_else(|_| "3101".to_string())
        .parse()
        .expect("PORT must be a number");
    // Localhost by default: the hunter API carries user credentials.
    let host: IpAddr = std::env::var("HOST")
        .unwrap_or_else(|_| "127.0.0.1".to_string())
        .parse()
        .expect("HOST must be an IP address");

    let addr = SocketAddr::new(host, port);
    tracing::info!("⚡ lightning-bot-api (Rust) listening on {addr}");

    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}

fn build_hunter() -> Arc<Hunter> {
    let cfg = HunterConfig::from_env();
    let callback = std::env::var("HUNTER_CALLBACK_URL").ok().filter(|s| !s.trim().is_empty());
    let (events, booker): (Arc<dyn EventSink>, Arc<dyn WorkerBooker>) = match callback {
        Some(url) => {
            let secret = std::env::var("HUNTER_SHARED_SECRET").unwrap_or_default();
            let cb = Arc::new(HttpCallback::new(url, secret));
            (cb.clone(), cb)
        }
        None => {
            tracing::warn!("HUNTER_CALLBACK_URL is not set; hunter events are only logged");
            (Arc::new(LogSink), Arc::new(LogSink))
        }
    };
    Hunter::new(cfg, events, booker)
}

pub fn build_router() -> Router {
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any);

    Router::new()
        .nest("/api", routes::all_routes())
        .layer(TraceLayer::new_for_http())
        .layer(TimeoutLayer::new(std::time::Duration::from_secs(30)))
        .layer(cors)
}
