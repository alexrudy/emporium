//! Request tracing for HTTP services, as a [`tower`] layer.

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
    task::{Context, Poll, ready},
    time::{Duration, Instant},
};

use axum::extract::MatchedPath;
use bytes::Buf;
use http::{Extensions, HeaderMap, Method, Request, Response, StatusCode, Version, header};
use http_body::{Body, Frame, SizeHint};
use opentelemetry::{
    propagation::{Extractor, TextMapPropagator},
    trace::{SpanContext, TraceContextExt, TraceFlags},
};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use pin_project::{pin_project, pinned_drop};
use tower::{Layer, Service};
use tower_http::request_id::{
    MakeRequestUuid, PropagateRequestId, PropagateRequestIdLayer, RequestId, SetRequestId,
    SetRequestIdLayer,
};
use tracing::{Span, debug, error, field::Empty, info, info_span};
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// The target of the request span and its events, for use in filters.
const TARGET: &str = "http::server";

/// Traces the requests of any HTTP [`Service`].
///
/// Each request gets an `X-Request-Id`, unless it arrives with one, and the
/// response carries the same id. It is handled inside an `INFO` span named
/// `request`, which joins the caller's trace if the request has a W3C
/// `traceparent` header. The caller's choice not to sample is ignored, so that
/// a client cannot keep its requests out of the exported traces.
///
/// One event records the outcome once the response body has been sent: at
/// `ERROR` for a server error or a failure of the service or body, and at
/// `INFO` otherwise, including when the body is dropped before all of its
/// bytes were sent. The latency is measured up to the same point.
///
/// The span and events have the target `http::server`, so a filter such as
/// `info,http::server=warn` keeps only the requests which failed.
///
/// Field names follow the OpenTelemetry HTTP conventions where there is one.
/// Code which identifies the user can add them with [`record_user_id`].
///
/// The route is the template the request matched, such as `/register/{token}`,
/// because the path and query can carry secrets. It is only known to a layer
/// added with [`axum::Router::layer`]; elsewhere it is `<unmatched>`.
#[derive(Debug, Clone, Copy, Default)]
pub struct HttpTraceLayer;

impl HttpTraceLayer {
    /// Create the layer.
    pub fn new() -> Self {
        Self
    }
}

/// Name the user a request was made by, for its span and outcome event.
///
/// `extensions` are those of the request. Only the first user named is kept.
/// This does nothing if the request did not pass through [`HttpTraceLayer`].
pub fn record_user_id(extensions: &Extensions, user_id: impl fmt::Display) {
    if let Some(user) = extensions.get::<User>() {
        let user_id = user_id.to_string();
        if user.id.set(user_id.clone()).is_ok() {
            user.span.record("user.id", user_id.as_str());
        }
    }
}

/// The request extension through which [`record_user_id`] reaches the trace.
#[derive(Debug, Clone)]
struct User {
    span: Span,
    id: Arc<OnceLock<String>>,
}

/// The service which [`HttpTraceLayer`] wraps around `S`.
pub type HttpTrace<S> = SetRequestId<TraceRequest<PropagateRequestId<S>>, MakeRequestUuid>;

impl<S> Layer<S> for HttpTraceLayer {
    type Service = HttpTrace<S>;

    fn layer(&self, inner: S) -> Self::Service {
        // The id is set before the request is traced, so that the trace can name it.
        SetRequestIdLayer::x_request_id(MakeRequestUuid).layer(TraceRequest {
            inner: PropagateRequestIdLayer::x_request_id().layer(inner),
        })
    }
}

/// The part of [`HttpTrace`] which emits the span and events.
#[derive(Debug, Clone)]
pub struct TraceRequest<S> {
    inner: S,
}

impl<S, B, R> Service<Request<B>> for TraceRequest<S>
where
    S: Service<Request<B>, Response = Response<R>>,
    S::Error: fmt::Display,
    R: Body,
    R::Error: fmt::Display,
{
    type Response = Response<TraceBody<R>>;
    type Error = S::Error;
    type Future = TraceFuture<S::Future>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut req: Request<B>) -> Self::Future {
        let report = Report::new(&req);
        req.extensions_mut().insert(User {
            span: report.span.clone(),
            id: report.user_id.clone(),
        });
        let inner = report.span.in_scope(|| {
            let user_agent = req.headers().get(header::USER_AGENT);
            debug!(
                target: TARGET,
                { user_agent.original = user_agent.and_then(|value| value.to_str().ok()) },
                "request started"
            );
            self.inner.call(req)
        });
        TraceFuture {
            inner,
            report: Some(report),
        }
    }
}

/// What is needed to describe the outcome of a request.
#[derive(Debug)]
struct Report {
    span: Span,
    start: Instant,
    method: Method,
    route: Option<MatchedPath>,
    request_id: Option<RequestId>,
    user_id: Arc<OnceLock<String>>,
    status: Option<StatusCode>,
}

/// How the handling of a request ended.
enum Outcome<'a> {
    Completed,
    Aborted,
    Failed(&'a dyn fmt::Display),
}

impl Report {
    fn new<B>(req: &Request<B>) -> Self {
        let method = req.method().clone();
        let route = req.extensions().get::<MatchedPath>().cloned();
        let request_id = req.extensions().get::<RequestId>().cloned();
        let name = match &route {
            Some(route) => format!("{method} {}", route.as_str()),
            None => method.to_string(),
        };
        let span = info_span!(
            target: TARGET,
            "request",
            otel.name = name.as_str(),
            otel.kind = "server",
            otel.status_code = Empty,
            http.request.method = %method,
            network.protocol.version = protocol_version(req.version()),
            http.route = route_name(route.as_ref()),
            htmx = req.headers().contains_key("hx-request"),
            json = req
                .headers()
                .get(header::ACCEPT)
                .is_some_and(|v| v.to_str().unwrap_or("").contains("json")),
            http.request_id = header_str(request_id.as_ref()),
            // Filled in later
            http.response.status_code = Empty,
            latency = Empty,
            user.id = Empty,
        );
        join_caller_trace(&span, req.headers());

        Self {
            span,
            start: Instant::now(),
            method,
            route,
            request_id,
            user_id: Arc::default(),
            status: None,
        }
    }

    fn set_status(&mut self, status: StatusCode) {
        self.status = Some(status);
        self.span
            .record("http.response.status_code", status.as_u16());
    }

    fn emit(self, outcome: Outcome<'_>) {
        let _entered = self.span.enter();
        let latency = format_latency(self.start.elapsed());
        self.span.record("latency", latency.as_str());

        let status = self.status.map(|status| status.as_u16());
        let server_error = self.status.is_some_and(|status| status.is_server_error());

        macro_rules! event {
            ($level:ident, $message:literal $(, $($field:tt)+)?) => {
                $level!(
                    target: TARGET,
                    {
                        http.request.method = %self.method,
                        http.route = route_name(self.route.as_ref()),
                        http.response.status_code = status,
                        latency = latency.as_str(),
                        http.request_id = header_str(self.request_id.as_ref()),
                        user.id = self.user_id.get().map(String::as_str),
                        $($($field)+,)?
                    },
                    $message
                )
            };
        }

        match outcome {
            Outcome::Failed(error) => {
                self.span.record("otel.status_code", "ERROR");
                event!(error, "request failed", error = %error);
            }
            _ if server_error => {
                self.span.record("otel.status_code", "ERROR");
                event!(error, "request failed");
            }
            Outcome::Completed => event!(info, "request completed"),
            Outcome::Aborted => event!(info, "request aborted"),
        }
    }
}

fn route_name(route: Option<&MatchedPath>) -> &str {
    route.map_or("<unmatched>", MatchedPath::as_str)
}

fn header_str(id: Option<&RequestId>) -> Option<&str> {
    id.and_then(|id| id.header_value().to_str().ok())
}

fn protocol_version(version: Version) -> Option<&'static str> {
    match version {
        Version::HTTP_09 => Some("0.9"),
        Version::HTTP_10 => Some("1.0"),
        Version::HTTP_11 => Some("1.1"),
        Version::HTTP_2 => Some("2"),
        Version::HTTP_3 => Some("3"),
        _ => None,
    }
}

struct Headers<'a>(&'a HeaderMap);

impl Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(|name| name.as_str()).collect()
    }
}

/// Make `span` a child of the span named by the request's `traceparent`, if any.
fn join_caller_trace(span: &Span, headers: &HeaderMap) {
    let context = TraceContextPropagator::new()
        .extract_with_context(&opentelemetry::Context::new(), &Headers(headers));
    let caller = context.span().span_context().clone();
    if !caller.is_valid() {
        return;
    }
    let sampled = SpanContext::new(
        caller.trace_id(),
        caller.span_id(),
        TraceFlags::SAMPLED,
        true,
        caller.trace_state().clone(),
    );
    // This fails when traces are not exported, and then there is nothing to join.
    let _ = span.set_parent(opentelemetry::Context::new().with_remote_span_context(sampled));
}

/// The response future of [`TraceRequest`].
#[pin_project]
#[derive(Debug)]
pub struct TraceFuture<F> {
    #[pin]
    inner: F,
    report: Option<Report>,
}

impl<F, R, E> Future for TraceFuture<F>
where
    F: Future<Output = Result<Response<R>, E>>,
    E: fmt::Display,
    R: Body,
{
    type Output = Result<Response<TraceBody<R>>, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let span = this
            .report
            .as_ref()
            .map_or_else(Span::none, |report| report.span.clone());
        let _entered = span.enter();
        let result = ready!(this.inner.poll(cx));
        let mut report = this.report.take().expect("polled after completion");

        Poll::Ready(match result {
            Ok(response) => {
                let status = response.status();
                report.set_status(status);
                // Some responses never have their body read, because they send none.
                let bodyless = report.method == Method::HEAD
                    || status.is_informational()
                    || status == StatusCode::NO_CONTENT
                    || status == StatusCode::NOT_MODIFIED;
                let remaining = content_length(response.headers());
                Ok(response.map(|inner| {
                    let report = if bodyless || inner.is_end_stream() {
                        report.emit(Outcome::Completed);
                        None
                    } else {
                        Some(report)
                    };
                    TraceBody {
                        inner,
                        report,
                        remaining,
                    }
                }))
            }
            Err(error) => {
                report.emit(Outcome::Failed(&error));
                Err(error)
            }
        })
    }
}

/// A response body which reports the outcome of its request when it ends.
#[pin_project(PinnedDrop)]
#[derive(Debug)]
pub struct TraceBody<B: Body> {
    #[pin]
    inner: B,
    /// Taken once the outcome has been reported.
    report: Option<Report>,
    /// Bytes of the `Content-Length` not yet passed on, if the response has one.
    remaining: Option<u64>,
}

impl<B> Body for TraceBody<B>
where
    B: Body,
    B::Error: fmt::Display,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let mut this = self.project();
        let span = this
            .report
            .as_ref()
            .map_or_else(Span::none, |report| report.span.clone());
        let _entered = span.enter();
        let frame = ready!(this.inner.as_mut().poll_frame(cx));

        if let Some(Ok(frame)) = &frame
            && let (Some(remaining), Some(data)) = (this.remaining.as_mut(), frame.data_ref())
        {
            *remaining = remaining.saturating_sub(data.remaining() as u64);
        }

        match &frame {
            Some(Err(error)) => {
                if let Some(report) = this.report.take() {
                    report.emit(Outcome::Failed(error));
                }
            }
            Some(Ok(_)) if !this.inner.is_end_stream() => {}
            _ => {
                if let Some(report) = this.report.take() {
                    report.emit(Outcome::Completed);
                }
            }
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

#[pinned_drop]
impl<B: Body> PinnedDrop for TraceBody<B> {
    fn drop(self: Pin<&mut Self>) {
        let this = self.project();
        if let Some(report) = this.report.take() {
            // A server may drop a body as soon as it has written all the bytes it was
            // promised, without polling it for the end. Those bytes count as sent.
            let sent = this.inner.is_end_stream()
                || this.inner.size_hint().exact() == Some(0)
                || *this.remaining == Some(0);
            report.emit(if sent {
                Outcome::Completed
            } else {
                Outcome::Aborted
            });
        }
    }
}

/// The length in the `Content-Length` header, if the response has a usable one.
///
/// A response with `Transfer-Encoding` has no length that counts, and repeated
/// headers are only usable when they all agree.
fn content_length(headers: &HeaderMap) -> Option<u64> {
    if headers.contains_key(header::TRANSFER_ENCODING) {
        return None;
    }
    let mut values = headers
        .get_all(header::CONTENT_LENGTH)
        .iter()
        .map(|value| value.to_str().ok()?.parse::<u64>().ok());
    let first = values.next()??;
    values.all(|value| value == Some(first)).then_some(first)
}

fn format_latency(latency: Duration) -> String {
    match latency.as_secs_f64().log10() {
        2.0.. => format!("{:.0}s", latency.as_secs_f64()),
        0.0..=2.0 => format!("{:.1}s", latency.as_secs_f64()),
        -3.0..=0.0 => format!("{:.1}ms", latency.as_secs_f64() * 1000.0),
        -6.0..=-3.0 => format!("{:.1}µs", latency.as_secs_f64() * 1_000_000.0),
        _ => format!("{}s", latency.as_secs_f64()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
    };

    use axum::{Router, body::Body, routing::get};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use hyper_util::service::TowerToHyperService;
    use opentelemetry::trace::{SpanKind, TracerProvider as _};
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tower::{ServiceExt, service_fn};
    use tracing_subscriber::layer::SubscriberExt;

    use super::*;

    #[derive(Clone, Default)]
    struct Logs(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Logs {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Logs {
        fn read(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }

        /// Record what is logged at `INFO` on this thread while the guard lives.
        fn capture(&self) -> tracing::subscriber::DefaultGuard {
            let writer = self.clone();
            tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::INFO)
                    .with_ansi(false)
                    .with_writer(move || writer.clone())
                    .finish(),
            )
        }
    }

    /// Send `req` to `service` and read the response, returning its headers and what
    /// was logged at `INFO`.
    async fn send<S, R>(service: S, req: Request<Body>) -> (HeaderMap, String)
    where
        S: Service<Request<Body>, Response = Response<R>>,
        S::Error: fmt::Debug,
        R: http_body::Body,
        R::Error: fmt::Debug,
    {
        let logs = Logs::default();
        let _guard = logs.capture();

        let response = service.oneshot(req).await.unwrap();
        let headers = response.headers().clone();
        response.into_body().collect().await.unwrap();
        (headers, logs.read())
    }

    fn request(path: &str) -> Request<Body> {
        Request::get(path).body(Body::empty()).unwrap()
    }

    #[tokio::test]
    async fn the_outcome_is_described_without_the_debug_span() {
        let router = Router::new()
            .route("/register/{token}", get(|| async { StatusCode::NOT_FOUND }))
            .layer(HttpTraceLayer::new());

        let (_, logs) = send(router, request("/register/secret")).await;

        for expected in [
            "INFO",
            "request completed",
            "http.request.method=GET",
            "http.route=\"/register/{token}\"",
            "http.response.status_code=404",
            "latency=",
            "http.request_id=",
        ] {
            assert!(logs.contains(expected), "{expected} not in {logs}");
        }
        assert!(!logs.contains("secret"), "{logs}");
    }

    #[tokio::test]
    async fn a_server_error_is_logged_as_an_error() {
        let service = HttpTraceLayer::new().layer(service_fn(|_: Request<Body>| async {
            let mut response = Response::new(Body::empty());
            *response.status_mut() = StatusCode::BAD_GATEWAY;
            Ok::<_, io::Error>(response)
        }));

        let (_, logs) = send(service, request("/")).await;

        assert!(logs.contains("ERROR"), "{logs}");
        assert!(logs.contains("http.response.status_code=502"), "{logs}");
        assert!(logs.contains("http.route=\"<unmatched>\""), "{logs}");
    }

    #[tokio::test]
    async fn the_request_id_is_kept_and_returned() {
        let router = Router::new()
            .route("/", get(|| async {}))
            .layer(HttpTraceLayer::new());
        let mut req = request("/");
        req.headers_mut()
            .insert("x-request-id", "abc-123".parse().unwrap());

        let (headers, logs) = send(router, req).await;

        assert_eq!(headers["x-request-id"], "abc-123");
        assert!(logs.contains("http.request_id=\"abc-123\""), "{logs}");
    }

    /// A body which yields one chunk, and then fails if `fails`.
    fn streaming(fails: bool) -> Body {
        let chunks = [
            Some(Ok("chunk")),
            fails.then(|| Err(io::Error::other("cut off"))),
        ];
        Body::from_stream(futures::stream::iter(chunks.into_iter().flatten()))
    }

    async fn streaming_response(fails: bool) -> Response<TraceBody<Body>> {
        HttpTraceLayer::new()
            .layer(service_fn(move |_: Request<Body>| async move {
                Ok::<_, io::Error>(Response::new(streaming(fails)))
            }))
            .oneshot(request("/"))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_outcome_waits_for_the_body() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let response = streaming_response(false).await;
        assert!(!logs.read().contains("request completed"));

        response.into_body().collect().await.unwrap();
        assert_eq!(logs.read().matches("request completed").count(), 1);
    }

    #[tokio::test]
    async fn a_failing_body_is_logged_as_an_error() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let response = streaming_response(true).await;
        assert!(response.into_body().collect().await.is_err());

        let logs = logs.read();
        assert!(logs.contains("request failed"), "{logs}");
        assert!(logs.contains("cut off"), "{logs}");
    }

    #[tokio::test]
    async fn a_body_dropped_early_is_logged_as_aborted() {
        let logs = Logs::default();
        let _guard = logs.capture();

        drop(streaming_response(false).await);

        let logs = logs.read();
        assert!(logs.contains("request aborted"), "{logs}");
    }

    #[tokio::test]
    async fn the_user_is_named() {
        let router = Router::new()
            .route(
                "/",
                get(|req: Request<Body>| async move {
                    record_user_id(req.extensions(), "someone");
                }),
            )
            .layer(HttpTraceLayer::new());

        let (_, logs) = send(router, request("/")).await;

        assert!(logs.contains("user.id=\"someone\""), "{logs}");
    }

    #[tokio::test]
    async fn the_span_joins_the_callers_trace_even_if_unsampled() {
        let exporter = InMemorySpanExporter::default();
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let subscriber = tracing_subscriber::registry()
            .with(tracing_opentelemetry::layer().with_tracer(provider.tracer("test")));
        let _guard = tracing::subscriber::set_default(subscriber);

        let router = Router::new()
            .route("/x/{id}", get(|| async {}))
            .layer(HttpTraceLayer::new());
        let mut req = request("/x/1");
        req.headers_mut().insert(
            "traceparent",
            "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00"
                .parse()
                .unwrap(),
        );
        router.oneshot(req).await.unwrap();

        let spans = exporter.get_finished_spans().unwrap();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].name, "GET /x/{id}");
        assert_eq!(spans[0].span_kind, SpanKind::Server);
        assert_eq!(
            spans[0].span_context.trace_id().to_string(),
            "0af7651916cd43dd8448eb211c80319c"
        );
        assert_eq!(spans[0].parent_span_id.to_string(), "b7ad6b7169203331");
    }

    /// A response whose body streams `chunks`, and which declares `content_length`.
    async fn sized_response(
        method: Method,
        chunks: &'static [Result<&'static str, &'static str>],
        content_length: usize,
    ) -> Response<TraceBody<Body>> {
        HttpTraceLayer::new()
            .layer(service_fn(move |_: Request<Body>| async move {
                let stream = futures::stream::iter(chunks.iter().map(|chunk| match chunk {
                    Ok(data) => Ok(Bytes::from_static(data.as_bytes())),
                    Err(message) => Err(io::Error::other(*message)),
                }));
                let response = Response::builder()
                    .header(header::CONTENT_LENGTH, content_length)
                    .body(Body::from_stream(stream))
                    .unwrap();
                Ok::<_, io::Error>(response)
            }))
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_body_dropped_after_its_content_length_is_completed() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let mut response = sized_response(Method::GET, &[Ok("hello "), Ok("world")], 11).await;
        let body = response.body_mut();
        assert!(body.frame().await.unwrap().is_ok());
        assert!(body.frame().await.unwrap().is_ok());
        // The last frame was taken, but the end of the stream was never polled.
        drop(response);

        let logs = logs.read();
        assert_eq!(logs.matches("request completed").count(), 1, "{logs}");
        assert!(!logs.contains("request aborted"), "{logs}");
    }

    #[tokio::test]
    async fn a_body_dropped_before_its_content_length_is_aborted() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let mut response = sized_response(Method::GET, &[Ok("hello "), Ok("world")], 20).await;
        let body = response.body_mut();
        assert!(body.frame().await.unwrap().is_ok());
        drop(response);

        let logs = logs.read();
        assert_eq!(logs.matches("request aborted").count(), 1, "{logs}");
        assert!(!logs.contains("request completed"), "{logs}");
    }

    #[tokio::test]
    async fn a_failing_body_with_a_content_length_is_logged_as_an_error() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let mut response = sized_response(Method::GET, &[Ok("hello "), Err("cut off")], 11).await;
        let body = response.body_mut();
        assert!(body.frame().await.unwrap().is_ok());
        assert!(body.frame().await.unwrap().is_err());
        drop(response);

        let logs = logs.read();
        assert_eq!(logs.matches("request failed").count(), 1, "{logs}");
        assert!(!logs.contains("request aborted"), "{logs}");
        assert!(!logs.contains("request completed"), "{logs}");
    }

    #[tokio::test]
    async fn a_head_response_with_a_content_length_is_logged_once() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let response = sized_response(Method::HEAD, &[Ok("hello world")], 11).await;
        assert_eq!(logs.read().matches("request completed").count(), 1);
        drop(response);

        let logs = logs.read();
        assert_eq!(logs.matches("request completed").count(), 1, "{logs}");
        assert!(!logs.contains("request aborted"), "{logs}");
    }

    #[tokio::test]
    async fn a_streamed_body_with_a_content_length_is_completed_over_http1() {
        let logs = Logs::default();
        let _guard = logs.capture();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service =
            HttpTraceLayer::new().layer(service_fn(|_: Request<hyper::body::Incoming>| async {
                let stream = futures::stream::iter([
                    Ok::<_, io::Error>(Bytes::from_static(b"hello ")),
                    Ok(Bytes::from_static(b"world")),
                ]);
                let response = Response::builder()
                    .header(header::CONTENT_LENGTH, 11)
                    .body(Body::from_stream(stream))
                    .unwrap();
                Ok::<_, io::Error>(response)
            }));
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            hyper::server::conn::http1::Builder::new()
                .serve_connection(
                    hyper_util::rt::TokioIo::new(stream),
                    TowerToHyperService::new(service),
                )
                .await
                .unwrap();
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        server.await.unwrap();

        let logs = logs.read();
        assert!(
            raw.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&raw)
        );
        assert!(
            raw.ends_with(b"hello world"),
            "{}",
            String::from_utf8_lossy(&raw)
        );
        assert_eq!(logs.matches("request completed").count(), 1, "{logs}");
        assert!(!logs.contains("request aborted"), "{logs}");
    }
}
