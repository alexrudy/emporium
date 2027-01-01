//! The files the shared layout loads, served by the app itself.

use std::io::Read as _;

use axum::{
    Router,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use flate2::read::GzDecoder;

/// A file which the layout loads.
#[derive(Debug, Clone, Copy)]
struct Asset {
    path: &'static str,
    content_type: &'static str,
    contents: Contents,
}

#[derive(Debug, Clone, Copy)]
enum Contents {
    /// Sent compressed, and uncompressed only for a client which can't read that.
    Gzip(&'static [u8]),
    /// Sent as it is, for a format which is already compressed.
    Plain(&'static [u8]),
}

const CSS: &str = "text/css; charset=utf-8";
const JAVASCRIPT: &str = "text/javascript; charset=utf-8";

const ASSETS: &[Asset] = &[
    Asset {
        path: "/_assets/bootstrap-5.3.3.min.css",
        content_type: CSS,
        contents: Contents::Gzip(include_bytes!("../assets/bootstrap-5.3.3.min.css.gz")),
    },
    Asset {
        path: "/_assets/bootstrap-5.3.3.bundle.min.js",
        content_type: JAVASCRIPT,
        contents: Contents::Gzip(include_bytes!("../assets/bootstrap-5.3.3.bundle.min.js.gz")),
    },
    Asset {
        path: "/_assets/bootstrap-icons-1.13.2/bootstrap-icons.min.css",
        content_type: CSS,
        contents: Contents::Gzip(include_bytes!(
            "../assets/bootstrap-icons-1.13.2/bootstrap-icons.min.css.gz"
        )),
    },
    Asset {
        path: "/_assets/bootstrap-icons-1.13.2/fonts/bootstrap-icons.woff2",
        content_type: "font/woff2",
        contents: Contents::Plain(include_bytes!(
            "../assets/bootstrap-icons-1.13.2/fonts/bootstrap-icons.woff2"
        )),
    },
    Asset {
        path: "/_assets/htmx-2.0.4.min.js",
        content_type: JAVASCRIPT,
        contents: Contents::Gzip(include_bytes!("../assets/htmx-2.0.4.min.js.gz")),
    },
];

/// The routes for Bootstrap, its icons and htmx, which an app using the shared
/// layout has to [`merge`](Router::merge) into its own, at the root.
///
/// The files are part of the binary, and their names hold their versions, so
/// browsers are told to keep them. All but the icon font are stored with gzip
/// and sent that way. A client which doesn't accept gzip gets them
/// uncompressed, which is done again for each such request.
pub fn assets<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    ASSETS.iter().fold(Router::new(), |router, asset| {
        router.route(
            asset.path,
            get(move |headers: HeaderMap| async move { asset.respond(&headers) }),
        )
    })
}

impl Asset {
    fn respond(&self, request: &HeaderMap) -> Response {
        let mut response = match self.contents {
            Contents::Plain(body) => body.into_response(),
            Contents::Gzip(body) if accepts_gzip(request) => {
                ([(header::CONTENT_ENCODING, "gzip")], body).into_response()
            }
            Contents::Gzip(body) => gunzip(body).into_response(),
        };
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(self.content_type),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=31536000, immutable"),
        );
        if matches!(self.contents, Contents::Gzip(_)) {
            // So that a cache doesn't give one client's encoding to another.
            headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
        }
        response
    }
}

fn gunzip(compressed: &[u8]) -> Vec<u8> {
    let mut contents = Vec::new();
    GzDecoder::new(compressed)
        .read_to_end(&mut contents)
        .expect("an asset in this crate is valid gzip");
    contents
}

/// Whether `Accept-Encoding` allows gzip. What it says of gzip by name takes
/// precedence over `*`, and a weight of 0 refuses.
fn accepts_gzip(headers: &HeaderMap) -> bool {
    let mut any = false;
    let codings = headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','));
    for coding in codings {
        let mut parts = coding.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default();
        let accepted = parts
            .filter_map(|parameter| parameter.split_once('='))
            .find(|(key, _)| key.trim().eq_ignore_ascii_case("q"))
            .is_none_or(|(_, weight)| weight.trim().parse().is_ok_and(|q: f32| q > 0.0));
        if name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip") {
            return accepted;
        }
        if name == "*" {
            any = accepted;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_is_sent_only_to_a_client_which_accepts_it() {
        for (value, accepted) in [
            ("gzip", true),
            ("br, GZIP;q=0.5", true),
            ("deflate, *", true),
            ("gzip, *;q=0", true),
            ("", false),
            ("br, zstd", false),
            ("identity;q=1, gzip;q=0", false),
            ("*, gzip; q=0.0", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(accepts_gzip(&headers), accepted, "{value:?}");
        }
        assert!(!accepts_gzip(&HeaderMap::new()));
    }
}
