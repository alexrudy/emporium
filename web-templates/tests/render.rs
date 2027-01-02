//! Templates are found, rendered and reported.

use minijinja::{Value, context};
use rust_embed::Embed;
use serde::Serialize;
use web_templates::{Error, Renderer, View};

#[derive(Embed)]
#[folder = "tests/pages"]
struct Pages;

#[derive(Embed)]
#[folder = "tests/broken"]
struct Broken;

#[derive(Serialize)]
struct Home {
    name: &'static str,
}

impl View for Home {
    const TEMPLATE: &'static str = "home.html";
}

#[derive(Serialize)]
struct Greeting {
    name: &'static str,
}

impl View for Greeting {
    const TEMPLATE: &'static str = "home.html";
    const BLOCK: Option<&'static str> = Some("greeting");
}

fn renderer() -> Renderer {
    Renderer::new::<Pages>()
        .unwrap()
        .configure(|env| {
            env.add_global("site", "Example");
            env.add_filter("shout", |text: String| text.to_uppercase());
        })
        .unwrap()
}

#[test]
fn a_view_is_a_page_in_the_shared_layout() {
    let page = renderer().view(&Home { name: "Ada" }).unwrap().0;

    for expected in [
        "<!DOCTYPE html>",
        "<title>Home</title>",
        "Example",
        "Hello Ada",
        "/_assets/bootstrap-5.3.3.min.css",
        "/_assets/htmx-2.0.4.min.js",
    ] {
        assert!(page.contains(expected), "{expected} not in {page}");
    }
}

#[test]
fn the_footer_says_which_version_is_running() {
    let home = Home { name: "Ada" };
    let page = renderer().view(&home).unwrap().0;
    assert!(!page.contains("<footer"), "{page}");

    let running = renderer().running("example", "1.2.3 (abc1234)").unwrap();
    let page = running.view(&home).unwrap().0;
    assert!(page.contains(">example 1.2.3 (abc1234)</footer>"), "{page}");
}

#[test]
fn a_view_with_a_block_is_only_that_block() {
    let fragment = renderer().view(&Greeting { name: "Ada" }).unwrap().0;

    assert_eq!(fragment, "<p>Hello Ada, from </p>");
}

#[test]
fn extra_values_do_not_replace_the_views() {
    let extra: Value = context! { name => "Eve", place => "London" };

    let fragment = renderer()
        .view_with(&Greeting { name: "Ada" }, extra)
        .unwrap()
        .0;

    assert_eq!(fragment, "<p>Hello Ada, from London</p>");
}

#[test]
fn html_is_escaped() {
    let fragment = renderer().view(&Greeting { name: "<b>" }).unwrap().0;

    assert!(fragment.contains("&lt;b&gt;"), "{fragment}");
}

#[test]
fn a_j2_suffix_is_not_part_of_the_name() {
    let text = renderer()
        .render("bye.txt", context! { name => "Ada" })
        .unwrap();

    assert_eq!(text, "Bye ADA");
}

#[test]
fn a_missing_template_is_named() {
    let error = renderer().render("nope.html", context! {}).unwrap_err();

    assert!(matches!(error, Error::NotFound(name) if name == "nope.html"));
}

#[test]
fn a_broken_template_is_reported_at_the_start() {
    let error = Renderer::new::<Broken>().unwrap_err();

    assert!(matches!(error, Error::Template { name, .. } if name == "oops.html"));
}
