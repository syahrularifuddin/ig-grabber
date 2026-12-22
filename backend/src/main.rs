mod config;
mod error;
mod exportdiff;
mod ig;
mod models;
mod routes;
mod unfollowers;

use axum::{routing::get, Router};
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "ig_backend=info,tower_http=info".into()),
        )
        .init();

    // Fail fast when persistence cannot work: a missing or root-owned volume
    // would otherwise silently drop every watch-history/save with only a log
    // warning (uid 65534 must own the mounted directory).
    for var in ["UNFOLLOWERS_FILE", "EXPORTS_FILE"] {
        if let Some(dir) = std::env::var(var)
            .ok()
            .as_deref()
            .and_then(|p| std::path::Path::new(p).parent().map(|d| d.to_path_buf()))
            .filter(|d| !d.as_os_str().is_empty())
        {
            if !dir.is_dir() {
                panic!(
                    "{var} directory {dir:?} does not exist — create it on the host and chown it to uid 65534 (see deploy/compose.yaml)"
                );
            }
            // Real writability probe: running as nobody, access() lies less than a mode check.
            let probe = dir.join(".write-probe");
            if std::fs::write(&probe, b"ok").is_err() {
                panic!(
                    "{var} directory {dir:?} is not writable by uid 65534 — on the host run: sudo chown -R 65534:65534 {dir:?}"
                );
            }
            let _ = std::fs::remove_file(&probe);
        }
    }

    let state = config::AppState::new();
    let port = state.port;

    // Anonymous unfollower watch — checks every watched username on a loop.
    {
        let watcher_state = state.clone();
        tokio::spawn(async move { unfollowers::run_watcher(watcher_state).await });
    }

    let app: Router<()> = Router::new()
        .route("/health", get(|| async { "ok" }))
        .merge(routes::router())
        .layer(TraceLayer::new_for_http())
        .layer(CorsLayer::permissive())
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("failed to bind port");
    tracing::info!("ig-backend listening on http://0.0.0.0:{port}");
    axum::serve(listener, app).await.expect("server error");
}
