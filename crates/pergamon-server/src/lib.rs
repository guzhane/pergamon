//! HTTP server library for Pergamon.

use std::sync::Arc;

use pergamon_core::config::Config;
use pergamon_core::error::Result;
use pergamon_core::library::LibraryDb;
use tokio::net::TcpListener;

pub mod book_pager;
pub mod bookmarks_routes;
pub mod keeper;
pub mod maps_routes;
pub mod media_routes;
pub mod notes_routes;
pub mod place_view;
pub mod profiles_routes;
pub mod qa_thread;
pub mod registry;
pub mod routes;
pub mod search;
pub mod security;
pub mod sync_routes;
pub mod tech_doc;
pub mod theme;
pub mod upload_routes;
pub mod wiki_article;
pub mod wiki_routes;

/// Starts the Pergamon HTTP server with the given configuration and runs until `Ctrl+C`.
pub async fn serve(cfg: Config) -> Result<()> {
    let registry = registry::PackRegistry::new(&cfg)?;
    let library = Arc::new(LibraryDb::open(&cfg.storage.data_dir.join("library.db"))?);
    let keeper = Arc::new(keeper::client::KeeperClient::from_config(&cfg));
    let bind_addr = cfg.server.bind.clone();
    let bind_port = cfg.server.port;

    let state = Arc::new(routes::AppState {
        config: cfg,
        registry,
        library,
        keeper,
    });
    let router = routes::build_router(state);

    let listener = TcpListener::bind((bind_addr.as_str(), bind_port)).await?;
    let local_addr = listener.local_addr()?;
    tracing::info!(url = %format!("http://{local_addr}"), "Pergamon server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "failed to install Ctrl+C shutdown handler");
    }
    tracing::info!("shutdown signal received; stopping Pergamon server");
}
