//! The web interface.
//!
//! Anyone who can reach it may control the bot, so by default that's only this computer. Other websites can't use a
//! visitor's browser to do so, see `guard`.

mod api;
mod guard;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::middleware::from_fn_with_state;
use axum::routing::{get, post};
use tokio::net::TcpListener;

use crate::library::Library;
use crate::player::Player;
use crate::stations::Stations;
use crate::ytdlp::YtDlp;
use guard::Guard;

#[derive(Clone)]
pub struct Dependencies {
    pub player: Player,
    pub library: Library,
    pub lookup: Arc<YtDlp>,
    pub stations: Arc<Stations>,
}

pub struct Options {
    /// Such as 127.0.0.1:8080
    pub address: String,
    /// Any user name is accepted together with it
    pub password: Option<String>,
    /// Host name which may be used without a password, besides localhost
    pub host: Option<String>,
}

/// Runs until aborted. Problems are logged, as the bot is still useful without this.
pub async fn serve(options: Options, dependencies: Dependencies) {
    let listener = match TcpListener::bind(&options.address).await {
        Ok(listener) => listener,
        Err(error) => return tracing::error!("Can't listen on {} for the web interface: {error}", options.address),
    };
    let Ok(address) = listener.local_addr() else { return };
    tracing::info!("Web interface: http://{address}");
    if !address.ip().is_loopback() && options.password.is_none() {
        tracing::warn!("The web interface has no password, so anyone who can reach {address} may control the bot");
    }
    if let Err(error) = axum::serve(listener, router(dependencies, options.password, options.host)).await {
        tracing::error!("Web interface: {error}");
    }
}

fn router(dependencies: Dependencies, password: Option<String>, host: Option<String>) -> Router {
    Router::new()
        .route("/", get(|| file("text/html", include_str!("static/index.html"))))
        .route(
            "/app.js",
            get(|| file("text/javascript", include_str!("static/app.js"))),
        )
        .route("/style.css", get(|| file("text/css", include_str!("static/style.css"))))
        .route(
            "/icon.svg",
            get(|| file("image/svg+xml", include_str!("static/icon.svg"))),
        )
        .route("/api/events", get(api::events))
        .route("/api/cover", get(api::cover))
        .route("/api/folder", get(api::folder))
        .route("/api/albums", get(api::albums))
        .route("/api/album", get(api::album))
        .route("/api/artists", get(api::artists))
        .route("/api/tracks", get(api::tracks))
        .route("/api/lookup", post(api::lookup))
        .route("/api/play", post(api::play))
        .route("/api/stop", post(api::stop))
        .route("/api/skip", post(api::skip))
        .route("/api/volume", post(api::volume))
        .route("/api/shuffle", post(api::shuffle))
        .route("/api/queue/add", post(api::add))
        .route("/api/queue/remove", post(api::remove))
        .route("/api/queue/move", post(api::move_before))
        .route("/api/queue/play", post(api::jump_to))
        .route("/api/queue/clear", post(api::clear))
        .route("/api/stations", get(api::stations).post(api::add_station))
        .route("/api/stations/remove", post(api::remove_station))
        .route("/api/stations/play", post(api::play_station))
        .layer(from_fn_with_state(Arc::new(Guard::new(password, host)), guard::check))
        .with_state(dependencies)
}

async fn file(content_type: &'static str, content: &'static str) -> impl axum::response::IntoResponse {
    // An updated bot may come with an updated interface
    let content_type = format!("{content_type}; charset=utf-8");
    (
        [(CONTENT_TYPE, content_type), (CACHE_CONTROL, "no-cache".into())],
        content,
    )
}
