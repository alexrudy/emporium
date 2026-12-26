//! Requests resolve to embedded files.

use http::{Method, Request, Response, StatusCode, header};
use rust_embed::Embed;
use tower_embed::EmbedServer;

#[derive(Embed)]
#[folder = "tests/assets"]
struct Assets;

fn send(server: &EmbedServer<Assets>, method: Method, path: &str) -> Response<axum::body::Body> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(())
        .unwrap();
    server.serve(request)
}

fn get(path: &str) -> Response<axum::body::Body> {
    send(&EmbedServer::new(), Method::GET, path)
}

#[test]
fn serves_a_file_with_its_headers() {
    let response = get("/style.css");

    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers[header::CONTENT_TYPE], "text/css");
    assert_eq!(headers[header::CONTENT_LENGTH], "8");
    assert_eq!(headers[header::CACHE_CONTROL], "max-age=0, must-revalidate");
    assert!(headers.contains_key(header::ETAG));
    assert!(headers.contains_key(header::LAST_MODIFIED));
}

#[test]
fn a_path_without_an_extension_is_an_html_file() {
    let response = get("/about");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/html");
}

#[test]
fn the_root_is_the_index() {
    assert_eq!(get("/").status(), StatusCode::OK);
}

#[test]
fn a_directory_is_its_index() {
    let response = get("/docs/");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_LENGTH], "14");
}

#[test]
fn a_missing_file_is_not_found() {
    assert_eq!(get("/missing.css").status(), StatusCode::NOT_FOUND);
}

#[test]
fn a_prefix_is_removed() {
    let server = EmbedServer::with_prefix("static/");

    let inside = send(&server, Method::GET, "/static/style.css");
    assert_eq!(inside.status(), StatusCode::OK);

    let outside = send(&server, Method::GET, "/style.css");
    assert_eq!(outside.status(), StatusCode::NOT_FOUND);
}

/// The status of a request for the stylesheet with this `If-None-Match`.
fn revalidate(if_none_match: &str) -> StatusCode {
    let request = Request::builder()
        .uri("/style.css")
        .header(header::IF_NONE_MATCH, if_none_match)
        .body(())
        .unwrap();
    EmbedServer::<Assets>::new().serve(request).status()
}

#[test]
fn a_matching_etag_is_not_modified() {
    let response = get("/style.css");
    let etag = response.headers()[header::ETAG].to_str().unwrap();
    assert!(etag.starts_with('"') && etag.ends_with('"'), "{etag}");

    for matching in [
        etag.to_owned(),
        format!("W/{etag}"),
        format!("\"other\", {etag}"),
        "*".to_owned(),
    ] {
        assert_eq!(
            revalidate(&matching),
            StatusCode::NOT_MODIFIED,
            "{matching}"
        );
    }
    for stale in ["\"other\"", etag.trim_matches('"')] {
        assert_eq!(revalidate(stale), StatusCode::OK, "{stale}");
    }
}

#[test]
fn other_methods_are_refused() {
    let response = send(&EmbedServer::new(), Method::POST, "/style.css");

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "GET, HEAD, OPTIONS");
}
