use std::sync::Arc;
use std::time::Duration;

use http::{HeaderMap, StatusCode};
use hyperdriver::Body;
use tower::retry::Policy;

/// The longest wait before a retry, unless changed with [`Backoff::max_delay`].
const DEFAULT_MAX_DELAY: Duration = Duration::from_secs(60);

/// The response statuses which are retried by default.
pub const DEFAULT_RETRY_STATUSES: &[StatusCode] = &[
    StatusCode::REQUEST_TIMEOUT,
    StatusCode::TOO_MANY_REQUESTS,
    StatusCode::INTERNAL_SERVER_ERROR,
    StatusCode::BAD_GATEWAY,
    StatusCode::SERVICE_UNAVAILABLE,
    StatusCode::GATEWAY_TIMEOUT,
];

/// A policy for retrying requests with exponential backoff.
///
/// Connection errors and [`DEFAULT_RETRY_STATUSES`] are retried. Use
/// [`Backoff::retry_status`] or [`Backoff::with_statuses`] to change which
/// statuses are retried.
///
/// A `Backoff` tracks the retries of a single request, so start each request
/// with one which hasn't been used. [`ApiClient::execute_with_retry`] does this
/// when given a new or cloned policy.
///
/// Only use this for requests which are safe to send more than once.
///
/// [`ApiClient::execute_with_retry`]: crate::ApiClient::execute_with_retry
#[derive(Debug, Clone)]
pub struct Backoff {
    /// The scheduled wait before the next retry.
    delay: Duration,
    exponent: u32,
    max_delay: Duration,
    retries_left: u32,
    statuses: Arc<[StatusCode]>,
}

impl Backoff {
    /// Create a new backoff policy which sends a request at most `max_attempts`
    /// times, including the first.
    ///
    /// The first retry waits for `delay`, and each later wait is `exponent`
    /// times longer, so an `exponent` of 1 gives a constant delay. No wait is
    /// longer than 60 seconds, unless changed with [`Backoff::max_delay`].
    pub fn with_max_attempts(delay: Duration, exponent: u32, max_attempts: u32) -> Self {
        Self {
            delay,
            exponent,
            max_delay: DEFAULT_MAX_DELAY,
            retries_left: max_attempts.saturating_sub(1),
            statuses: DEFAULT_RETRY_STATUSES.into(),
        }
    }

    /// Set the longest wait before a retry, including waits requested by the
    /// server with `Retry-After`.
    #[must_use]
    pub fn max_delay(mut self, max_delay: Duration) -> Self {
        self.max_delay = max_delay;
        self
    }

    /// Retry responses with this status, in addition to those already retried.
    #[must_use]
    pub fn retry_status(mut self, status: StatusCode) -> Self {
        self.statuses = self.statuses.iter().copied().chain([status]).collect();
        self
    }

    /// Replace the set of statuses which are retried.
    ///
    /// Connection errors are retried regardless of this set.
    #[must_use]
    pub fn with_statuses<I: IntoIterator<Item = StatusCode>>(mut self, statuses: I) -> Self {
        self.statuses = statuses.into_iter().collect();
        self
    }

    /// Whether responses with this status are retried.
    pub fn is_retryable(&self, status: StatusCode) -> bool {
        self.statuses.contains(&status)
    }

    /// How long to wait before the next retry, advancing the backoff.
    ///
    /// `headers` are those of the failed response, if there was one. A
    /// `Retry-After` header lengthens this wait, without changing later ones.
    /// Returns `None` when there are no retries left.
    pub fn next_delay(&mut self, headers: Option<&HeaderMap>) -> Option<Duration> {
        self.retries_left = self.retries_left.checked_sub(1)?;

        let requested = headers
            .and_then(|headers| headers.get(http::header::RETRY_AFTER))
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
            .map(Duration::from_secs)
            .unwrap_or_default();
        let wait = self.delay.max(requested).min(self.max_delay);

        self.delay = self.delay.saturating_mul(self.exponent);

        Some(wait)
    }
}

impl<E: std::fmt::Display> Policy<http::Request<Body>, http::Response<Body>, E> for Backoff {
    type Future = BackoffFuture;

    fn retry(
        &mut self,
        req: &mut http::Request<Body>,
        result: &mut Result<http::Response<Body>, E>,
    ) -> Option<Self::Future> {
        let headers = match result {
            Ok(res) if self.is_retryable(res.status()) => {
                tracing::debug!(status = %res.status(), "retrying request to {}", req.uri());
                Some(res.headers())
            }
            Ok(_) => return None,
            Err(error) => {
                tracing::debug!(%error, "retrying request to {}", req.uri());
                None
            }
        };

        self.next_delay(headers).map(BackoffFuture::new)
    }

    fn clone_request(&mut self, req: &http::Request<Body>) -> Option<http::Request<Body>> {
        try_clone_request(req)
    }
}

fn try_clone_request(req: &http::Request<Body>) -> Option<http::Request<Body>> {
    let body = req.body().try_clone()?;

    let mut next = http::Request::builder()
        .method(req.method().clone())
        .uri(req.uri().clone())
        .version(req.version())
        .body(body)
        .unwrap();

    *next.extensions_mut() = req.extensions().clone();
    *next.headers_mut() = req.headers().clone();

    Some(next)
}

#[derive(Debug)]
#[pin_project::pin_project]
pub struct BackoffFuture {
    #[pin]
    sleep: tokio::time::Sleep,
}

impl BackoffFuture {
    pub fn new(delay: Duration) -> Self {
        Self {
            sleep: tokio::time::sleep(delay),
        }
    }
}

impl std::future::Future for BackoffFuture {
    type Output = ();

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.project();
        this.sleep.poll(cx)
    }
}

/// A policy for retrying requests a fixed number of times
#[derive(Debug, Clone)]
pub struct Attempts(usize);

impl Attempts {
    /// Create a new attempts policy
    pub fn new(n: usize) -> Self {
        Self(n)
    }
}

impl Default for Attempts {
    fn default() -> Self {
        Self(3)
    }
}

impl From<usize> for Attempts {
    fn from(n: usize) -> Self {
        Self(n)
    }
}

impl<E> Policy<http::Request<Body>, http::Response<Body>, E> for Attempts {
    type Future = std::future::Ready<()>;

    fn retry(
        &mut self,
        req: &mut http::Request<Body>,
        result: &mut Result<http::Response<Body>, E>,
    ) -> Option<Self::Future> {
        match result {
            Ok(res) => {
                if res.status().is_server_error() && self.0 > 0 {
                    tracing::debug!("retrying request to {} due to server error", req.uri());
                    self.0 -= 1;
                    Some(std::future::ready(()))
                } else {
                    None
                }
            }
            Err(_) => {
                if self.0 > 0 {
                    tracing::debug!("retrying request to {} due to error", req.uri());
                    self.0 -= 1;
                    Some(std::future::ready(()))
                } else {
                    None
                }
            }
        }
    }

    fn clone_request(&mut self, req: &http::Request<Body>) -> Option<http::Request<Body>> {
        try_clone_request(req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backoff() -> Backoff {
        Backoff::with_max_attempts(Duration::from_millis(500), 2, 5)
    }

    fn retry_after(seconds: u64) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, seconds.into());
        headers
    }

    fn remaining(mut backoff: Backoff) -> Vec<Duration> {
        std::iter::from_fn(|| backoff.next_delay(None)).collect()
    }

    #[test]
    fn delays_grow_exponentially() {
        assert_eq!(
            remaining(backoff()),
            [500, 1000, 2000, 4000].map(Duration::from_millis)
        );
    }

    #[test]
    fn exponent_of_one_gives_a_constant_delay() {
        let second = Duration::from_secs(1);

        assert_eq!(
            remaining(Backoff::with_max_attempts(second, 1, 3)),
            [second, second]
        );
    }

    #[test]
    fn a_single_attempt_is_never_retried() {
        for max_attempts in [0, 1] {
            let backoff = Backoff::with_max_attempts(Duration::from_secs(1), 2, max_attempts);

            assert!(remaining(backoff).is_empty());
        }
    }

    #[test]
    fn retry_after_only_lengthens_one_wait() {
        let mut backoff = backoff();

        assert_eq!(
            backoff.next_delay(Some(&retry_after(10))),
            Some(Duration::from_secs(10))
        );
        assert_eq!(remaining(backoff), [1, 2, 4].map(Duration::from_secs));
    }

    #[test]
    fn max_delay_caps_every_wait() {
        let second = Duration::from_secs(1);
        let mut backoff = backoff().max_delay(second);

        assert_eq!(backoff.next_delay(Some(&retry_after(10))), Some(second));
        assert_eq!(remaining(backoff), [second; 3]);
    }

    fn retries(mut backoff: Backoff, status: StatusCode) -> bool {
        let mut request = http::Request::new(Body::empty());
        let mut response = http::Response::new(Body::empty());
        *response.status_mut() = status;

        backoff
            .retry(&mut request, &mut Ok::<_, std::io::Error>(response))
            .is_some()
    }

    #[tokio::test]
    async fn retried_statuses_are_configurable() {
        let conflict = StatusCode::CONFLICT;
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;

        assert!(!retries(backoff(), conflict));

        let extended = backoff().retry_status(conflict);
        assert!(retries(extended.clone(), conflict));
        assert!(retries(extended, unavailable));

        let replaced = backoff().with_statuses([conflict]);
        assert!(retries(replaced.clone(), conflict));
        assert!(!retries(replaced, unavailable));
    }
}
