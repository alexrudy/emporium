//! A library for building HTTP clients for APIs

#![allow(clippy::arc_with_non_send_sync)]

use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use arc_swap::Guard;
use http::Method;
use http::Uri;
use hyperdriver::Body;
use hyperdriver::service::SharedService;
pub use secret::Secret;
use tower::ServiceExt;
use tower::retry::{Policy, Retry};
use tower::util::BoxCloneService;

mod adapt;
mod authentication;
pub mod error;
mod paginate;
pub mod request;
pub mod response;
mod retry;
pub mod timeout;
pub mod uri;

pub use self::adapt::AdaptClientIncomingLayer;
pub use self::authentication::{
    Authentication, AuthenticationLayer, AuthenticationService, BasicAuth, BearerAuth, basic_auth,
};
pub use self::error::Error;
pub use self::paginate::{Paginated, PaginatedData, PaginationInfo, Paginator};
pub use self::request::RequestBuilder;
pub use self::request::RequestExt;
use self::response::Response;
pub use self::retry::{Attempts, Backoff, DEFAULT_RETRY_STATUSES};
use self::timeout::IdleBodyTimeoutLayer;
use self::timeout::SharedDuration;
use self::timeout::SharedTimeoutLayer;
use self::uri::UriExtension as _;

/// A boxed service used for API requests in the Client
pub type ApiService =
    BoxCloneService<http::Request<Body>, http::Response<Body>, hyperdriver::client::Error>;

/// A boxed future used for API requests in the Client
pub type BoxFuture<'a, T> = std::pin::Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The default API client timeout
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct InnerClient<A> {
    base: ArcSwap<Uri>,
    inner: hyperdriver::client::SharedClientService<Body, Body>,
    authentication: Arc<ArcSwap<A>>,
    timeout: SharedDuration,
}

/// A client for accessing APIs over HTTP / HTTPS
///
/// Useful inner object to wrap for individual API clients.
#[derive(Debug, Clone)]
pub struct ApiClient<A> {
    inner: Arc<InnerClient<A>>,
}

impl<A> ApiClient<A>
where
    A: Authentication + Send + Sync + 'static,
{
    /// Create a new API Client from a base URL and an authentication method
    ///
    /// The timeout is [`DEFAULT_TIMEOUT`], and [`ApiClient::set_timeout`] can change it
    /// in either direction. The transport has no timeout of its own, so this
    /// client's timeout is the only one.
    pub fn new(base: Uri, authentication: A) -> Self {
        let authentication = Arc::new(ArcSwap::new(Arc::new(authentication)));
        let timeout_layer = SharedTimeoutLayer::new(DEFAULT_TIMEOUT);
        let timeout = timeout_layer.timeout().clone();

        let inner = hyperdriver::Client::build_tcp_http()
            .with_default_tls()
            .without_timeout()
            .layer(timeout_layer)
            .layer(IdleBodyTimeoutLayer::new(timeout.clone()))
            .layer(AuthenticationLayer::new(authentication.clone()))
            .build_service();

        ApiClient {
            inner: Arc::new(InnerClient {
                base: ArcSwap::new(Arc::new(base)),
                inner: SharedService::new(inner),
                authentication,
                timeout,
            }),
        }
    }

    /// Create a new API Client from a base URL and an authentication method, as well as an inner service
    /// which will be used to make the HTTP requests.
    pub fn new_with_inner_service<S>(base: Uri, authentication: A, inner: S) -> Self
    where
        S: tower::Service<
                http::Request<Body>,
                Response = http::Response<Body>,
                Error = hyperdriver::client::Error,
            > + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        let authentication = Arc::new(ArcSwap::new(Arc::new(authentication)));
        let timeout_layer = SharedTimeoutLayer::new(DEFAULT_TIMEOUT);
        let timeout = timeout_layer.timeout().clone();
        let service = tower::ServiceBuilder::new()
            .layer(SharedService::layer())
            .layer(timeout_layer)
            .layer(IdleBodyTimeoutLayer::new(timeout.clone()))
            .layer(AuthenticationLayer::new(authentication.clone()))
            .service(inner);

        ApiClient {
            inner: Arc::new(InnerClient {
                base: ArcSwap::new(Arc::new(base)),
                inner: service,
                authentication,
                timeout,
            }),
        }
    }

    /// Set the base URL for the client
    pub fn set_base(&self, base: Uri) {
        self.inner.base.store(Arc::new(base));
    }

    /// Get a reference to the current base URI
    pub fn get_base(&self) -> impl Deref<Target = Arc<Uri>> + use<A> {
        self.inner.base.load()
    }

    /// Get the current client timeout
    pub fn get_timeout(&self) -> Duration {
        self.inner.timeout.get()
    }

    /// Set the client timeout, which applies to every request which doesn't
    /// set its own with [`RequestBuilder::timeout`].
    pub fn set_timeout(&self, timeout: Duration) {
        self.inner.timeout.set(timeout)
    }

    /// Replace the authentication method for the client
    pub fn refresh_auth(&self, authentication: A) {
        self.inner.authentication.store(Arc::new(authentication));
    }

    /// Get the current authentication method
    pub fn auth(&self) -> Guard<Arc<A>> {
        self.inner.authentication.as_ref().load()
    }

    /// Get the inner service used to make HTTP requests
    pub fn inner(&self) -> &hyperdriver::client::SharedClientService<Body, Body> {
        &self.inner.inner
    }
}

impl ApiClient<BearerAuth> {
    /// Create a new API Client with a Bearer token authentication method
    pub fn new_bearer_auth<K: Into<Secret>>(base: Uri, token: K) -> Self {
        Self::new(base, BearerAuth::new(token.into()))
    }
}

impl<A> ApiClient<A>
where
    A: Authentication,
{
    fn join_endpoint(&self, endpoint: &str) -> Uri {
        (*self.inner.base.load_full()).clone().join(endpoint)
    }

    /// Create a GET request builder for the client
    pub fn get(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::GET)
    }

    /// Create a PUT request builder for the client
    pub fn put(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::PUT)
    }

    /// Create a POST request builder for the client
    pub fn post(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::POST)
    }

    /// Create a DELETE request builder for the client
    pub fn delete(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::DELETE)
    }

    /// Create a HEAD request builder for the client
    pub fn head(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::HEAD)
    }

    /// Create a PATCH request builder for the client
    pub fn patch(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::PATCH)
    }

    /// Create an OPTIONS request builder for the client
    pub fn options(&self, endpoint: &str) -> RequestBuilder {
        let url = self.join_endpoint(endpoint);
        RequestBuilder::new(self.clone(), url, Method::OPTIONS)
    }

    /// Create a custom request builder for the client
    pub fn builder(&self, uri: Uri, method: http::Method) -> RequestBuilder {
        RequestBuilder::new(self.clone(), uri, method)
    }

    /// Execute a request and return the response
    pub async fn execute(&self, req: http::Request<Body>) -> Result<Response, Error> {
        let parts = req.parts();

        let response = self
            .inner
            .inner
            .clone()
            .oneshot(req)
            .await
            .map_err(Error::Request)?;
        Ok(Response::new(parts, response))
    }

    /// Execute a request, retrying according to `policy`, and return the response
    /// from the final attempt.
    ///
    /// Requests whose body can't be cloned are only sent once. See [`Backoff`] for
    /// a policy which handles transient failures.
    pub async fn execute_with_retry<P>(
        &self,
        req: http::Request<Body>,
        policy: P,
    ) -> Result<Response, Error>
    where
        P: Policy<http::Request<Body>, http::Response<Body>, hyperdriver::client::Error> + Clone,
    {
        let parts = req.parts();

        let response = Retry::new(policy, self.inner.inner.clone())
            .oneshot(req)
            .await
            .map_err(Error::Request)?;
        Ok(Response::new(parts, response))
    }
}

/// A set of tools to help with testing API clients
pub mod mock {
    use bytes::Bytes;
    use http::response;
    use hyperdriver::Body;
    use std::collections::HashMap;

    /// A mock response for testing API clients
    #[derive(Debug, Clone)]
    pub struct MockResponse {
        status: http::StatusCode,
        headers: http::HeaderMap,
        body: Vec<u8>,
    }

    impl MockResponse {
        /// Create a new mock response
        pub fn new(status: http::StatusCode, headers: http::HeaderMap, body: Vec<u8>) -> Self {
            Self {
                status,
                headers,
                body,
            }
        }
    }

    /// A mock service for testing API clients which returns pre-configured responses
    /// based on the requested path.
    #[derive(Debug, Default, Clone)]
    pub struct MockService {
        responses: HashMap<String, MockResponse>,
    }

    impl MockService {
        /// Create a new mock service
        pub fn new() -> Self {
            Self {
                responses: Default::default(),
            }
        }

        /// Add a new response to the mock service
        pub fn add(
            &mut self,
            path: &str,
            status: http::StatusCode,
            headers: http::HeaderMap,
            body: Vec<u8>,
        ) {
            let response = MockResponse::new(status, headers, body);
            self.responses.insert(path.to_owned(), response);
        }
    }

    impl tower::Service<http::Request<Body>> for MockService {
        type Response = http::Response<Body>;
        type Error = hyperdriver::client::Error;
        type Future = std::future::Ready<Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: http::Request<Body>) -> Self::Future {
            let path = req.uri().path().to_owned();
            let response = self.responses.get(&path).unwrap_or_else(|| {
                panic!(
                    "No response configured for path: {path}",
                    path = req.uri().path()
                )
            });

            let mut builder = response::Builder::new()
                .status(response.status)
                .version(http::Version::HTTP_11);

            for (key, value) in response.headers.iter() {
                builder = builder.header(key, value);
            }

            let response = builder
                .body(hyperdriver::Body::from(Bytes::from(response.body.clone())))
                .unwrap();

            std::future::ready(Ok(response))
        }
    }
}

#[cfg(test)]
mod test {

    use std::sync::atomic::{AtomicUsize, Ordering};

    use self::response::{ResponseBodyExt as _, ResponseExt as _};
    use self::timeout::RequestTimeout;
    use futures::StreamExt as _;

    use super::*;

    #[test]
    fn extensions_produce_send_futures() {
        let client = ApiClient::new_bearer_auth(
            "http://httpbin.org/get/".parse().unwrap(),
            Secret::from("secret garden"),
        );
        let builder = client.get("frobulator");

        fn assert_send<T: Send>(_t: T) {}

        let fut = builder.send();
        assert_send(fut);
    }

    #[tokio::test]
    async fn mock_client_works() {
        let mut mock = crate::mock::MockService::new();
        mock.add(
            "/get/",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            b"frobulator".to_vec(),
        );

        let client = ApiClient::new_with_inner_service(
            "http://httpbin.org/get/".parse().unwrap(),
            BearerAuth::new(Secret::from("secret garden")),
            mock,
        );

        let response = client.get("").send().await.unwrap();
        assert_eq!(response.status(), http::StatusCode::OK);
    }

    /// A service which answers every request after `delay`.
    fn answers_after(
        delay: Duration,
    ) -> impl tower::Service<
        http::Request<Body>,
        Response = http::Response<Body>,
        Error = hyperdriver::client::Error,
        Future = impl Future<Output = Result<http::Response<Body>, hyperdriver::client::Error>> + Send,
    > + Clone
    + Send
    + Sync
    + 'static {
        tower::service_fn(move |_req: http::Request<Body>| async move {
            tokio::time::sleep(delay).await;
            Ok::<_, hyperdriver::client::Error>(http::Response::new(Body::empty()))
        })
    }

    fn test_client<S>(inner: S) -> ApiClient<BearerAuth>
    where
        S: tower::Service<
                http::Request<Body>,
                Response = http::Response<Body>,
                Error = hyperdriver::client::Error,
            > + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        ApiClient::new_with_inner_service(
            "http://example.test/".parse().unwrap(),
            BearerAuth::new(Secret::from("secret garden")),
            inner,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_can_outlast_the_client_timeout() {
        let client = test_client(answers_after(Duration::from_secs(45)));

        let response = client
            .get("")
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn client_timeout_applies_to_requests_without_their_own() {
        let client = test_client(answers_after(Duration::from_secs(45)));

        let start = tokio::time::Instant::now();
        let error = client.get("").send().await.unwrap_err();

        assert!(matches!(error, hyperdriver::client::Error::RequestTimeout));
        assert_eq!(start.elapsed(), DEFAULT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn build_carries_the_request_timeout() {
        let client = test_client(answers_after(Duration::ZERO));

        let request = client
            .get("")
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let plain = client.get("").build().unwrap();

        assert_eq!(
            request.extensions().get::<RequestTimeout>(),
            Some(&RequestTimeout(Duration::from_secs(60)))
        );
        assert_eq!(plain.extensions().get::<RequestTimeout>(), None);
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_survives_a_retry() {
        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let inner = tower::service_fn(move |_req: http::Request<Body>| {
            let attempt = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                if attempt == 0 {
                    // Fail at once, so that the request is retried.
                    let mut response = http::Response::new(Body::empty());
                    *response.status_mut() = http::StatusCode::SERVICE_UNAVAILABLE;
                    return Ok(response);
                }
                tokio::time::sleep(Duration::from_secs(45)).await;
                Ok::<_, hyperdriver::client::Error>(http::Response::new(Body::empty()))
            }
        });
        let client = test_client(inner);

        let request = client
            .get("")
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap();
        let response = client
            .execute_with_retry(
                request,
                Backoff::with_max_attempts(Duration::from_secs(1), 1, 3),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), http::StatusCode::OK);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_response_body_which_stalls_fails_after_the_client_timeout() {
        let inner = tower::service_fn(|_req: http::Request<Body>| async {
            // Send one frame, and then stop sending.
            let frames = futures::stream::once(async {
                Ok::<_, std::io::Error>(http_body::Frame::data(bytes::Bytes::from_static(b"{")))
            })
            .chain(futures::stream::pending());
            let body = Body::new(http_body_util::StreamBody::new(frames));
            Ok::<_, hyperdriver::client::Error>(http::Response::new(body))
        });
        let client = test_client(inner);

        let response = client.get("").send().await.unwrap();

        let start = tokio::time::Instant::now();
        let error = response.text().await.unwrap_err();

        assert!(error.is::<std::io::Error>());
        assert_eq!(start.elapsed(), DEFAULT_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn new_client_timeout_is_not_capped_by_the_transport() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        // Accept connections, but never answer them.
        tokio::spawn(async move {
            let mut connections = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                connections.push(connection);
            }
        });

        let client = ApiClient::new_bearer_auth(
            format!("http://{address}/").parse().unwrap(),
            Secret::from("secret garden"),
        );
        client.set_timeout(Duration::from_secs(40));

        let start = tokio::time::Instant::now();
        let error = client.get("").send().await.unwrap_err();

        assert!(matches!(error, hyperdriver::client::Error::RequestTimeout));
        assert_eq!(start.elapsed(), Duration::from_secs(40));
    }
}
