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
