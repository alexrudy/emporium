//! The shared layout loads only what the app itself serves.

use std::io::Read as _;

use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode, header},
};
use flate2::read::GzDecoder;
use minijinja::context;
use rust_embed::Embed;
use tower::ServiceExt as _;
use web_templates::{Renderer, assets};

#[derive(Embed)]
#[folder = "tests/pages"]
struct Pages;

async fn get(url: &str, accept_encoding: &str) -> Response<Body> {
    let app: Router = Router::new().merge(assets());
    let request = Request::get(url)
        .header(header::ACCEPT_ENCODING, accept_encoding)
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

async fn body(response: Response<Body>) -> Vec<u8> {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX);
    body.await.unwrap().to_vec()
}

#[tokio::test]
async fn everything_the_layout_loads_is_served() {
    let page = Renderer::new::<Pages>()
        .unwrap()
        .render("home.html", context! { name => "Ada" })
        .unwrap();
    let loaded: Vec<&str> = ["href=\"", "src=\""]
        .iter()
        .flat_map(|attribute| page.split(attribute).skip(1))
        .filter_map(|rest| rest.split('"').next())
        .filter(|url| *url != "/")
        .collect();
    assert_eq!(loaded.len(), 4, "{loaded:?}");

    for url in loaded {
        let response = get(url, "gzip").await;

        assert_eq!(response.status(), StatusCode::OK, "{url}");
        let content_type = response.headers()[header::CONTENT_TYPE].to_str().unwrap();
        let expected = if url.ends_with(".css") {
            "text/css"
        } else {
            "text/javascript"
        };
        assert!(content_type.starts_with(expected), "{url}: {content_type}");
    }
}

const ICONS: &str = "/_assets/bootstrap-icons-1.13.2/bootstrap-icons.min.css";

#[tokio::test]
async fn a_client_without_gzip_gets_the_same_file_uncompressed() {
    let compressed = get(ICONS, "gzip, br").await;
    assert_eq!(compressed.headers()[header::CONTENT_ENCODING], "gzip");
    assert_eq!(compressed.headers()[header::VARY], "accept-encoding");
    let compressed = body(compressed).await;

    let plain = get(ICONS, "identity").await;
    assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
    assert_eq!(plain.headers()[header::VARY], "accept-encoding");
    let plain = body(plain).await;

    let mut unpacked = Vec::new();
    GzDecoder::new(&compressed[..])
        .read_to_end(&mut unpacked)
        .unwrap();
    assert!(unpacked == plain, "the two differ");
    assert!(compressed.len() < plain.len() / 4);
}

#[tokio::test]
async fn the_font_which_the_icons_name_is_served() {
    let css = String::from_utf8(body(get(ICONS, "").await).await).unwrap();
    let (_, rest) = css.split_once("url(\"").unwrap();
    let font = rest.split('"').next().unwrap();
    let directory = ICONS.rsplit_once('/').unwrap().0;

    let response = get(&format!("{directory}/{font}"), "gzip").await;

    assert_eq!(response.status(), StatusCode::OK, "{font}");
    assert_eq!(response.headers()[header::CONTENT_TYPE], "font/woff2");
    assert!(!response.headers().contains_key(header::CONTENT_ENCODING));
    assert!(body(response).await.starts_with(b"wOF2"));
}
