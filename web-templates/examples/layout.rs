//! Serve a page using the shared layout, to look at it in a browser:
//! `cargo run -p web-templates --example layout`

use axum::{Router, routing::get};
use rust_embed::Embed;
use web_templates::{Renderer, assets};

#[derive(Embed)]
#[folder = "examples/pages"]
struct Pages;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let page = Renderer::new::<Pages>()?
        .running("example", env!("CARGO_PKG_VERSION"))?
        .render("home.html", minijinja::context! { name => "Ada" })?;
    let app = Router::new()
        .route("/", get(|| async { axum::response::Html(page) }))
        .merge(assets());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    println!("http://{}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}
