use axum::Router;
use http::{HeaderName, HeaderValue, header};
use telemetry::HttpTraceLayer;
use tower_http::{
    catch_panic::CatchPanicLayer, sensitive_headers::SetSensitiveHeadersLayer,
    set_header::SetResponseHeaderLayer,
};

/// The middleware every app puts around its router.
///
/// From the outside in:
///
/// - response headers, each added only if the response does not have it:
///   `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY` and
///   `Referrer-Policy: same-origin`,
/// - `Authorization`, `Cookie` and the like marked sensitive,
/// - [`HttpTraceLayer`], which traces requests and gives each an `X-Request-Id`,
/// - turning a panic into a 500 response, which is traced like any other.
#[derive(Debug, Clone)]
pub struct StandardLayers {
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl Default for StandardLayers {
    fn default() -> Self {
        let fixed = |name, value| (name, HeaderValue::from_static(value));
        Self {
            headers: vec![
                fixed(header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                fixed(header::X_FRAME_OPTIONS, "DENY"),
                fixed(header::REFERRER_POLICY, "same-origin"),
            ],
        }
    }
}

impl StandardLayers {
    /// The layers with their default headers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `value` as the `name` header of responses which lack it, in place
    /// of any default. `None` adds no such header.
    pub fn header(mut self, name: HeaderName, value: Option<HeaderValue>) -> Self {
        self.headers.retain(|(existing, _)| *existing != name);
        if let Some(value) = value {
            self.headers.push((name, value));
        }
        self
    }

    /// Wrap the routes and fallback of `router`. Call this after adding them.
    pub fn apply<S>(&self, router: Router<S>) -> Router<S>
    where
        S: Clone + Send + Sync + 'static,
    {
        // Each layer wraps those before it.
        let mut router = router
            .layer(CatchPanicLayer::new())
            .layer(HttpTraceLayer::new())
            .layer(SetSensitiveHeadersLayer::new([
                header::AUTHORIZATION,
                header::COOKIE,
                header::SET_COOKIE,
                header::PROXY_AUTHORIZATION,
                header::WWW_AUTHENTICATE,
                header::PROXY_AUTHENTICATE,
            ]));
        for (name, value) in &self.headers {
            router = router.layer(SetResponseHeaderLayer::if_not_present(
                name.clone(),
                value.clone(),
            ));
        }
        router
    }
}
