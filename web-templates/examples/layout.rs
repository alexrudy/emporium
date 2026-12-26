//! Print a page using the shared layout, to look at it in a browser:
//! `cargo run -p web-templates --example layout > page.html`

use rust_embed::Embed;
use web_templates::Renderer;

#[derive(Embed)]
#[folder = "examples/pages"]
struct Pages;

fn main() -> Result<(), web_templates::Error> {
    let page =
        Renderer::new::<Pages>()?.render("home.html", minijinja::context! { name => "Ada" })?;
    println!("{page}");
    Ok(())
}
