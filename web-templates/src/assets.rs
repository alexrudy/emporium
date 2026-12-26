//! The files the shared layout loads, served by the app itself.

use axum::{Router, http::header, routing::get};

/// Each file's path, content type and contents.
const ASSETS: &[(&str, &str, &[u8])] = &[
    (
        "/_assets/bootstrap-5.3.3.min.css",
        "text/css; charset=utf-8",
        include_bytes!("../assets/bootstrap-5.3.3.min.css"),
    ),
    (
        "/_assets/bootstrap-5.3.3.bundle.min.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/bootstrap-5.3.3.bundle.min.js"),
    ),
    (
        "/_assets/htmx-2.0.4.min.js",
        "text/javascript; charset=utf-8",
        include_bytes!("../assets/htmx-2.0.4.min.js"),
    ),
];

/// The routes for Bootstrap and htmx, which an app using the shared layout has
/// to [`merge`](Router::merge) into its own, at the root.
///
/// The files are part of the binary, and their names hold their versions, so
/// browsers are told to keep them.
pub fn assets<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    ASSETS
        .iter()
        .fold(Router::new(), |router, &(path, content_type, body)| {
            let headers = [
                (header::CONTENT_TYPE, content_type),
                (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ];
            router.route(path, get(move || async move { (headers, body) }))
        })
}
