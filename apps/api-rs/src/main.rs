mod accessories;
mod api;
mod assets;
mod auth;
mod backups;
mod db;
mod employees;
mod locations;
mod maintenance;
mod network;
mod portal;
mod racks;
mod rel;
mod reports;
mod scanner;
mod state;
mod system;
mod tickets;

use axum::{routing::get, Router};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::str::FromStr;
use state::AppState;
use tower_http::cors::{Any, CorsLayer};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let db_path = std::env::var("DUFFLE_DB_PATH").unwrap_or_else(|_| {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../api/db.sqlite3")
            .to_string_lossy()
            .into_owned()
    });
    let url = format!("sqlite://{db_path}?mode=rwc");
    let options = SqliteConnectOptions::from_str(&url)
        .expect("invalid sqlite url")
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(options)
        .await
        .expect("failed to connect to sqlite");

    let state = AppState {
        pool,
        sessions: Default::default(),
        op_jobs: Default::default(),
        scan_jobs: Default::default(),
    };

    let app = Router::new()
        .nest("/api", api::router())
        .route("/", get(|| async { "Duffle API (rust) — see /api/health" }))
        .layer(
            CorsLayer::new()
                .allow_origin(Any)
                .allow_methods(Any)
                .allow_headers(Any),
        )
        .with_state(state);

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3001);
    let addr = format!("0.0.0.0:{port}");
    tracing::info!("Duffle Rust API listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
