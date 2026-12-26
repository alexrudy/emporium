//! The shared layout loads only what the app itself serves.

use axum::{Router, body::Body, http::Request, http::StatusCode, http::header};
use minijinja::context;
use rust_embed::Embed;
use tower::ServiceExt as _;
use web_templates::{Renderer, assets};

#[derive(Embed)]
#[folder = "tests/pages"]
struct Pages;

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
    assert_eq!(loaded.len(), 3, "{loaded:?}");

    for url in loaded {
        let app: Router = Router::new().merge(assets());
        let request = Request::get(url).body(Body::empty()).unwrap();

        let response = app.oneshot(request).await.unwrap();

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
