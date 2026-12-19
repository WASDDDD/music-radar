//! Written by `rust-anything app lift`: every route is answered in Rust.

use std::collections::HashMap;

use axum::Router;
use axum::extract::Request;
use axum::response::Response;

mod playback;

pub fn router() -> Router {
    Router::new().fallback(fallback)
}

async fn fallback(req: Request) -> Response {
    playback::handle("*", HashMap::new(), req).await
}
