//! [`minijinja`] pages from templates embedded with [`rust_embed`].
//!
//! ```ignore
//! #[derive(Embed)]
//! #[folder = "templates/"]
//! struct Pages;
//!
//! #[derive(Serialize)]
//! struct Home { name: String }
//!
//! impl View for Home {
//!     const TEMPLATE: &'static str = "home.html";
//! }
//!
//! let renderer = Renderer::new::<Pages>()?;
//! let page = renderer.view(&Home { name: "Ada".into() })?;
//! ```
//!
//! A template `pages/x.html.j2` is named `pages/x.html`, and values in `.html`
//! templates are escaped.
//!
//! In release builds templates are compiled once. In debug builds `rust_embed`
//! reads them from disk, and they are read again for every page, so that an
//! edit shows on the next reload. Either way a template which doesn't compile
//! is reported by [`Renderer::new`].
//!
//! # The shared layout
//!
//! `{% extends "shared/base.html" %}` gives a page Bootstrap, its icons, htmx and a
//! theme which follows the system's light or dark setting. The files for these are
//! part of this crate, so the app has to serve them with [`assets`]:
//!
//! ```
//! let app: axum::Router = axum::Router::new().merge(web_templates::assets());
//! ```
//!
//! The layout's blocks are:
//!
//! | Block             | Holds                                       | Default   |
//! |-------------------|---------------------------------------------|-----------|
//! | `title`           | The page title                              | empty     |
//! | `head`            | More of `<head>`, such as a stylesheet      | empty     |
//! | `icons`           | The icons' stylesheet; empty it to leave them out | the icons |
//! | `htmx`            | The htmx script; empty it to leave htmx out | htmx      |
//! | `body_attributes` | Attributes of `<body>`, such as `hx-headers` | empty    |
//! | `navbar`          | The whole navigation bar                    | see below |
//! | `navbar_class`    | Classes colouring the bar                   | `bg-body border-bottom` |
//! | `brand`           | The name, linking to `/`                    | empty     |
//! | `nav`             | `<li class="nav-item">` links               | empty     |
//! | `nav_end`         | The right of the bar, such as sign out      | empty     |
//! | `content`         | The page                                    | empty     |
//! | `footer`          | Below the page                              | the version |
//! | `scripts`         | Scripts at the end of `<body>`              | empty     |
//!
//! The footer says which version is running, once the app has given it to
//! [`Renderer::running`], and is at the bottom of the window on a short page. An
//! app which anyone can reach may keep the version to those who have signed in:
//!
//! ```html
//! {% block footer %}{% if user %}{{ super() }}{% endif %}{% endblock %}
//! ```
//!
//! Any of the [Bootstrap Icons](https://icons.getbootstrap.com) is drawn by its
//! name, as in `<i class="bi bi-gear" aria-hidden="true"></i>`. Browsers fetch the
//! font the first time a page has one.
//!
//! An app may replace the layout with its own `shared/base.html`.
//!
//! The theme is set by an inline script, so a `Content-Security-Policy` has to
//! allow it. An element with `data-follow-theme` follows the theme too, inside
//! a part of the page which has its own.

mod assets;

pub use assets::assets;
use axum::response::Html;
use minijinja::{Environment, Value, context};
use rust_embed::Embed;
use serde::Serialize;
use std::{fmt, sync::Arc};

/// The templates this crate provides.
const SHARED: &[(&str, &str)] = &[("shared/base.html", include_str!("../templates/base.html"))];

/// A serializable page or fragment, bound to its template.
pub trait View: Serialize {
    /// The name of the template which renders this.
    const TEMPLATE: &'static str;

    /// Render only this block of the template, as for an htmx fragment.
    const BLOCK: Option<&'static str> = None;
}

/// Why a template could not be rendered.
///
/// The messages describe the templates and their data, so log them rather than
/// sending them to a client.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// There is no template of this name.
    #[error("no template named {0}")]
    NotFound(String),

    /// An embedded template is not UTF-8.
    #[error("template {0} is not UTF-8")]
    NotUtf8(String),

    /// A template did not compile or render.
    #[error("template {name}: {source}")]
    Template {
        /// The template's name.
        name: String,
        /// What `minijinja` found wrong.
        #[source]
        source: minijinja::Error,
    },
}

type Setup = Arc<dyn Fn(&mut Environment<'static>) + Send + Sync>;
type Load = fn() -> Result<Vec<(String, String)>, Error>;
type Lookup = fn(&str) -> Result<Option<String>, minijinja::Error>;

/// Renders an app's templates.
#[derive(Clone)]
pub struct Renderer {
    setup: Vec<Setup>,
    load: Load,
    lookup: Lookup,
    /// The compiled templates, kept only in release builds.
    compiled: Option<Arc<Environment<'static>>>,
}

impl fmt::Debug for Renderer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Renderer").finish_non_exhaustive()
    }
}

impl Renderer {
    /// A renderer for the templates embedded in `E`.
    ///
    /// # Errors
    ///
    /// If a template does not compile.
    pub fn new<E: Embed>() -> Result<Self, Error> {
        Self {
            setup: Vec::new(),
            load: load::<E>,
            lookup: lookup::<E>,
            compiled: None,
        }
        .build()
    }

    /// Add globals, filters, functions or settings.
    ///
    /// # Errors
    ///
    /// If a template does not compile with them.
    pub fn configure(
        mut self,
        setup: impl Fn(&mut Environment<'static>) + Send + Sync + 'static,
    ) -> Result<Self, Error> {
        self.setup.push(Arc::new(setup));
        self.build()
    }

    /// Say in the shared layout's footer that `version` of the app `name` is running.
    ///
    /// Templates see these as `running.name` and `running.version`.
    ///
    /// # Errors
    ///
    /// If a template does not compile.
    pub fn running(self, name: &str, version: &str) -> Result<Self, Error> {
        let running = context! { name, version };
        self.configure(move |env| env.add_global("running", running.clone()))
    }

    /// Render `view` as a page, or as its [`View::BLOCK`].
    pub fn view<V: View>(&self, view: &V) -> Result<Html<String>, Error> {
        self.render_view::<V>(Value::from_serialize(view))
    }

    /// As [`view`](Self::view), with `extra` values which every page needs, such
    /// as who is signed in. The view's own values take precedence.
    pub fn view_with<V: View>(&self, view: &V, extra: Value) -> Result<Html<String>, Error> {
        self.render_view::<V>(context! { ..Value::from_serialize(view), ..extra })
    }

    /// Render the template `name`, for one without a [`View`].
    pub fn render(&self, name: &str, context: Value) -> Result<String, Error> {
        let env = self.environment()?;
        template(&env, name)?
            .render(context)
            .map_err(|source| failed(name, source))
    }

    /// Render one block of the template `name`, without the page around it.
    pub fn render_block(&self, name: &str, block: &str, context: Value) -> Result<String, Error> {
        let env = self.environment()?;
        let named = |source| failed(&format!("{name}#{block}"), source);
        // Evaluate the template, discarding the page, so that its blocks,
        // including inherited ones, can be rendered.
        let mut captured = template(&env, name)?
            .render_captured_to(context, std::io::sink())
            .map_err(named)?;
        captured
            .with_state_mut(|state| state.render_block(block))
            .map_err(named)
    }

    fn render_view<V: View>(&self, context: Value) -> Result<Html<String>, Error> {
        match V::BLOCK {
            Some(block) => self.render_block(V::TEMPLATE, block, context),
            None => self.render(V::TEMPLATE, context),
        }
        .map(Html)
    }

    fn build(mut self) -> Result<Self, Error> {
        // Compiling every template finds mistakes now, not on the first request.
        let mut env = self.empty_environment();
        for (name, source) in (self.load)()? {
            env.add_template_owned(name.clone(), source)
                .map_err(|source| failed(&name, source))?;
        }
        self.compiled = (!cfg!(debug_assertions)).then(|| Arc::new(env));
        Ok(self)
    }

    fn empty_environment(&self) -> Environment<'static> {
        let mut env = Environment::new();
        for setup in &self.setup {
            setup(&mut env);
        }
        env
    }

    fn environment(&self) -> Result<Arc<Environment<'static>>, Error> {
        if let Some(env) = &self.compiled {
            return Ok(env.clone());
        }
        let mut env = self.empty_environment();
        env.set_loader(self.lookup);
        Ok(Arc::new(env))
    }
}

fn failed(name: &str, source: minijinja::Error) -> Error {
    Error::Template {
        name: name.into(),
        source,
    }
}

fn template<'e>(
    env: &'e Environment<'static>,
    name: &str,
) -> Result<minijinja::Template<'e, 'e>, Error> {
    env.get_template(name).map_err(|source| {
        if source.kind() == minijinja::ErrorKind::TemplateNotFound {
            Error::NotFound(name.into())
        } else {
            failed(name, source)
        }
    })
}

/// The source of the app's template `name`, or else the shared one.
fn source<E: Embed>(name: &str) -> Result<Option<String>, Error> {
    match E::get(name).or_else(|| E::get(&format!("{name}.j2"))) {
        Some(file) => String::from_utf8(file.data.into_owned())
            .map(Some)
            .map_err(|_| Error::NotUtf8(name.into())),
        None => Ok(SHARED
            .iter()
            .find(|(shared, _)| *shared == name)
            .map(|(_, source)| (*source).to_owned())),
    }
}

fn lookup<E: Embed>(name: &str) -> Result<Option<String>, minijinja::Error> {
    source::<E>(name).map_err(|error| {
        minijinja::Error::new(minijinja::ErrorKind::InvalidOperation, error.to_string())
    })
}

/// Every template and its source.
fn load<E: Embed>() -> Result<Vec<(String, String)>, Error> {
    let files = E::iter().map(|file| file.strip_suffix(".j2").unwrap_or(&file).to_owned());
    let shared = SHARED.iter().map(|(name, _)| (*name).to_owned());
    files
        .chain(shared)
        .map(|name| {
            let source = source::<E>(&name)?.ok_or_else(|| Error::NotFound(name.clone()))?;
            Ok((name, source))
        })
        .collect()
}
