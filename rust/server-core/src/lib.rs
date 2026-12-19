//! The HTTP routes of the music-radar backend, answered in Rust: the same contract as the
//! original `server.mjs` (and, for the iOS app, the routes of the Swift `HTTPServer`: the
//! embedded page and the `/img` cover proxy).
//!
//! Two hosts use this router:
//! - `rust/app` (the desktop binary, lifted by rust-anything): the repository's `index.html`,
//!   no `/img` route (the original `server.mjs` answers 404 there).
//! - `rust/musicradar-ios` (static library linked into the iOS app): the app's bundled
//!   `index.html` (with the native bridge) and the `/img` proxy it uses for cover colours.

mod glue;
pub mod playlist;

use axum::Router;

/// What the router serves besides the JSON API.
#[derive(Clone, Copy)]
pub struct Assets {
    /// The HTML page answered at `/` and `/index.html` (embedded at build time).
    pub index_html: &'static str,
    /// Answer `GET /img?url=…` with the cover image proxy of the iOS server (same-origin image
    /// reads for the colour extraction on the page).
    pub image_proxy: bool,
}

/// The router: every route falls through to [`glue::handle`], as the original server routes
/// every path itself.
pub fn router(assets: Assets) -> Router {
    Router::new()
        .fallback(move |req: axum::extract::Request| async move { glue::handle(assets, req).await })
}
