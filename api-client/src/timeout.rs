//! Atomic-sync'd timeouts so that a client can share its timeout across threads.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use hyperdriver::Body;

#[derive(Debug)]
struct AtomicDuration {
    seconds: AtomicU64,
    nanos: AtomicU32,
}

impl AtomicDuration {
    fn new(duration: Duration) -> Self {
        let seconds = duration.as_secs();
        let nanos = duration.subsec_nanos();
        AtomicDuration {
            seconds: AtomicU64::new(seconds),
            nanos: AtomicU32::new(nanos),
        }
    }

    fn set(&self, duration: Duration) {
        let seconds = duration.as_secs();
        let nanos = duration.subsec_nanos();
        self.seconds.store(seconds, Ordering::Release);
        self.nanos.store(nanos, Ordering::Release);
    }

    fn get(&self) -> Duration {
        let seconds = self.seconds.load(Ordering::Acquire);
        let nanos = self.nanos.load(Ordering::Acquire);
        Duration::new(seconds, nanos)
    }
}

/// A shared duration that can be cloned, and set from differnet clones.
///
/// Effectively an `Arc<Duration>`.
#[derive(Debug, Clone)]
pub struct SharedDuration {
    duration: Arc<AtomicDuration>,
}

impl SharedDuration {
    /// Create a new shared duration
    pub fn new(timeout: Duration) -> Self {
        Self {
            duration: Arc::new(AtomicDuration::new(timeout)),
        }
    }

    /// Get the duration stored here.
    pub fn get(&self) -> Duration {
        self.duration.get()
    }

    /// Set the duration stored here.
    pub fn set(&self, timeout: Duration) {
        self.duration.set(timeout)
    }
}

/// A layer to apply a timeout using a [`SharedDuration`]
#[derive(Debug, Clone)]
pub struct SharedTimeoutLayer {
    timeout: SharedDuration,
}

impl SharedTimeoutLayer {
    /// Create a new shared timeout layer with the given timeout.
    pub fn new(timeout: Duration) -> Self {
        Self {
            timeout: SharedDuration::new(timeout),
        }
    }

    /// Get the shared duration used by this layer.
    pub fn timeout(&self) -> &SharedDuration {
        &self.timeout
    }
}

impl From<SharedDuration> for SharedTimeoutLayer {
    fn from(duration: SharedDuration) -> Self {
        SharedTimeoutLayer { timeout: duration }
    }
}

impl<S> tower::Layer<S> for SharedTimeoutLayer {
    type Service = TimeoutService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        TimeoutService {
            service: inner,
            timeout: self.timeout.clone(),
        }
    }
}

/// The timeout for one request, which replaces the shared timeout of a [`TimeoutService`].
///
/// Store it in a request's extensions. A [`TimeoutService`] then uses it instead of
/// its shared duration, so it can be longer or shorter than the client's timeout.
/// [`RequestBuilder::timeout`](crate::request::RequestBuilder::timeout) sets it.
/// Requests without one use the shared duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestTimeout(pub Duration);

/// A [tower::Service] that applies a timeout based on a shared duration.
///
/// A request with a [`RequestTimeout`] in its extensions uses that timeout instead.
#[derive(Debug, Clone)]
pub struct TimeoutService<S> {
    service: S,
    timeout: SharedDuration,
}

impl<S> TimeoutService<S> {
    /// Create a new timeout service with the given service and timeout
    pub fn new(service: S, timeout: Duration) -> Self {
        Self {
            service,
            timeout: SharedDuration::new(timeout),
        }
    }

    /// Access the timeout's duration.
    pub fn timeout(&self) -> &SharedDuration {
        &self.timeout
    }

    /// Access the inner service.
    pub fn service(&self) -> &S {
        &self.service
    }

    /// Unwrap into the inner service.
    pub fn into_service(self) -> S {
        self.service
    }
}

impl<S, B> tower::Service<http::Request<B>> for TimeoutService<S>
where
    S: tower::Service<http::Request<B>, Error = hyperdriver::client::Error>,
{
    type Response = S::Response;
    type Error = hyperdriver::client::Error;
    type Future = self::future::TimeoutFuture<S::Future, S::Response>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx).map_err(Into::into)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let timeout = request_timeout(&req, &self.timeout);
        self::future::TimeoutFuture::new(self.service.call(req), timeout)
    }
}

/// The timeout for a request: its [`RequestTimeout`] if it has one, otherwise the shared duration.
fn request_timeout<B>(req: &http::Request<B>, shared: &SharedDuration) -> Duration {
    match req.extensions().get::<RequestTimeout>() {
        Some(RequestTimeout(timeout)) => *timeout,
        None => shared.get(),
    }
}

/// A layer which limits how long a response body can go without producing any data.
///
/// The [`TimeoutService`] only covers the wait for response headers. This layer wraps
/// the body of each response, so that reading it fails if it stalls for longer than the
/// timeout which applies to the request. The timer restarts each time data arrives, so
/// a large download which keeps making progress is not affected.
///
/// Use it with a [`SharedDuration`] shared with the [`SharedTimeoutLayer`] in the same
/// stack, so both use the same timeout.
#[derive(Debug, Clone)]
pub struct IdleBodyTimeoutLayer {
    timeout: SharedDuration,
}

impl IdleBodyTimeoutLayer {
    /// Create a new layer which uses the given shared duration.
    pub fn new(timeout: SharedDuration) -> Self {
        Self { timeout }
    }
}

impl<S> tower::Layer<S> for IdleBodyTimeoutLayer {
    type Service = IdleBodyTimeoutService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        IdleBodyTimeoutService {
            service: inner,
            timeout: self.timeout.clone(),
        }
    }
}

/// A [tower::Service] which limits how long each response body can stall.
///
/// See [`IdleBodyTimeoutLayer`].
#[derive(Debug, Clone)]
pub struct IdleBodyTimeoutService<S> {
    service: S,
    timeout: SharedDuration,
}

impl<S, B> tower::Service<http::Request<B>> for IdleBodyTimeoutService<S>
where
    S: tower::Service<
            http::Request<B>,
            Response = http::Response<Body>,
            Error = hyperdriver::client::Error,
        >,
{
    type Response = http::Response<Body>;
    type Error = hyperdriver::client::Error;
    type Future = self::body::IdleBodyFuture<S::Future>;

    fn poll_ready(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        self.service.poll_ready(cx)
    }

    fn call(&mut self, req: http::Request<B>) -> Self::Future {
        let timeout = request_timeout(&req, &self.timeout);
        self::body::IdleBodyFuture::new(self.service.call(req), timeout)
    }
}

mod body {
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll, ready};
    use std::time::Duration;

    use bytes::Bytes;
    use http_body::Frame;
    use hyperdriver::Body;
    use pin_project::pin_project;
    use tokio::time::{Instant, Sleep};
    use tower::BoxError;

    /// Wait for a response, then wrap its body with an [`IdleBody`].
    #[pin_project]
    #[derive(Debug)]
    pub struct IdleBodyFuture<F> {
        #[pin]
        future: F,
        timeout: Duration,
    }

    impl<F> IdleBodyFuture<F> {
        pub(super) fn new(future: F, timeout: Duration) -> Self {
            Self { future, timeout }
        }
    }

    impl<F> Future for IdleBodyFuture<F>
    where
        F: Future<Output = Result<http::Response<Body>, hyperdriver::client::Error>>,
    {
        type Output = Result<http::Response<Body>, hyperdriver::client::Error>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let this = self.project();
            let timeout = *this.timeout;
            Poll::Ready(match ready!(this.future.poll(cx)) {
                Ok(response) => Ok(response.map(|body| Body::new(IdleBody::new(body, timeout)))),
                Err(error) => Err(error),
            })
        }
    }

    /// A body which fails if it waits longer than `timeout` for data.
    ///
    /// The wait is measured only while the body is being polled and has no data ready,
    /// so a reader which pauses between frames is not timed out.
    #[pin_project]
    pub struct IdleBody<B> {
        #[pin]
        body: B,
        timeout: Duration,
        #[pin]
        sleep: Sleep,
        waiting: bool,
    }

    impl<B> IdleBody<B> {
        fn new(body: B, timeout: Duration) -> Self {
            Self {
                body,
                timeout,
                sleep: tokio::time::sleep(timeout),
                waiting: false,
            }
        }
    }

    impl<B> http_body::Body for IdleBody<B>
    where
        B: http_body::Body<Data = Bytes>,
        B::Error: Into<BoxError>,
    {
        type Data = Bytes;
        type Error = BoxError;

        fn poll_frame(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            let mut this = self.project();
            if !*this.waiting {
                this.sleep.as_mut().reset(Instant::now() + *this.timeout);
            }

            match this.body.as_mut().poll_frame(cx) {
                Poll::Ready(frame) => {
                    *this.waiting = false;
                    Poll::Ready(frame.map(|frame| frame.map_err(Into::into)))
                }
                Poll::Pending => {
                    *this.waiting = true;
                    ready!(this.sleep.as_mut().poll(cx));
                    *this.waiting = false;
                    Poll::Ready(Some(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "response body stopped sending data",
                    )
                    .into())))
                }
            }
        }

        fn is_end_stream(&self) -> bool {
            self.body.is_end_stream()
        }

        fn size_hint(&self) -> http_body::SizeHint {
            self.body.size_hint()
        }
    }
}

mod future {
    use std::future::{Future, IntoFuture};
    use std::marker::PhantomData;
    use std::pin::Pin;
    use std::task::{Context, Poll, ready};
    use std::time::Duration;

    use pin_project::pin_project;
    use tokio::time::Timeout;

    #[pin_project]
    #[derive(Debug)]
    pub struct TimeoutFuture<F, R> {
        #[pin]
        future: Timeout<F>,
        response: PhantomData<fn() -> R>,
    }

    impl<F, R> TimeoutFuture<F, R> {
        pub(super) fn new<I>(future: I, timeout: Duration) -> Self
        where
            I: IntoFuture<IntoFuture = F>,
        {
            Self {
                future: tokio::time::timeout(timeout, future),
                response: PhantomData,
            }
        }
    }

    impl<F, R> Future for TimeoutFuture<F, R>
    where
        F: Future<Output = Result<R, hyperdriver::client::Error>>,
    {
        type Output = Result<R, hyperdriver::client::Error>;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            Poll::Ready(match ready!(self.project().future.poll(cx)) {
                Ok(Ok(response)) => Ok(response),
                Ok(Err(error)) => Err(error),
                Err(_) => Err(hyperdriver::client::Error::RequestTimeout),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tower::ServiceExt as _;

    use futures::StreamExt as _;
    use hyperdriver::Body;
    use tower::Layer as _;

    use super::*;

    type Request = http::Request<()>;

    /// A service which takes `delay` to answer every request.
    fn answers_after(
        delay: Duration,
    ) -> impl tower::Service<Request, Response = http::Response<()>, Error = hyperdriver::client::Error>
    {
        tower::service_fn(move |_req: Request| async move {
            tokio::time::sleep(delay).await;
            Ok::<_, hyperdriver::client::Error>(http::Response::new(()))
        })
    }

    fn request(timeout: Option<Duration>) -> Request {
        let mut builder = http::Request::builder();
        if let Some(timeout) = timeout {
            builder = builder.extension(RequestTimeout(timeout));
        }
        builder.body(()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_can_be_longer_than_the_shared_timeout() {
        let service = TimeoutService::new(
            answers_after(Duration::from_secs(5)),
            Duration::from_secs(1),
        );

        let result = service
            .oneshot(request(Some(Duration::from_secs(10))))
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_can_be_shorter_than_the_shared_timeout() {
        let service = TimeoutService::new(
            answers_after(Duration::from_secs(5)),
            Duration::from_secs(10),
        );

        let start = tokio::time::Instant::now();
        let result = service.oneshot(request(Some(Duration::from_secs(1)))).await;

        assert!(matches!(
            result,
            Err(hyperdriver::client::Error::RequestTimeout)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn requests_without_a_request_timeout_use_the_shared_timeout() {
        let service = TimeoutService::new(
            answers_after(Duration::from_secs(5)),
            Duration::from_secs(1),
        );

        let start = tokio::time::Instant::now();
        let result = service.oneshot(request(None)).await;

        assert!(matches!(
            result,
            Err(hyperdriver::client::Error::RequestTimeout)
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }

    type Frames = Result<http_body::Frame<bytes::Bytes>, std::io::Error>;

    /// A body which sends `count` frames, `interval` apart, and then never sends again.
    fn frames_then_stall(interval: Duration, count: usize) -> Body {
        let frames = futures::stream::iter(0..count)
            .then(move |_| async move {
                tokio::time::sleep(interval).await;
                Ok::<_, std::io::Error>(http_body::Frame::data(bytes::Bytes::from_static(b"data")))
            })
            .chain(futures::stream::pending::<Frames>());
        Body::new(http_body_util::StreamBody::new(frames))
    }

    /// A service which answers every request with `body`, which is only used once.
    fn answers_with(
        body: Body,
    ) -> impl tower::Service<Request, Response = http::Response<Body>, Error = hyperdriver::client::Error>
    {
        let mut body = Some(body);
        tower::service_fn(move |_req: Request| {
            let body = body.take().expect("the body is only used once");
            async move { Ok::<_, hyperdriver::client::Error>(http::Response::new(body)) }
        })
    }

    fn idle_body_service<S>(inner: S, timeout: Duration) -> IdleBodyTimeoutService<S> {
        IdleBodyTimeoutLayer::new(SharedDuration::new(timeout)).layer(inner)
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_fails_after_the_timeout() {
        let body = frames_then_stall(Duration::ZERO, 1);
        let service = idle_body_service(answers_with(body), Duration::from_secs(10));

        let start = tokio::time::Instant::now();
        let response = service.oneshot(request(None)).await.unwrap();
        let result = http_body_util::BodyExt::collect(response.into_body()).await;

        let error = result.unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::TimedOut)
        );
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn a_body_which_keeps_sending_is_not_timed_out() {
        // Each frame takes 6 seconds, longer than the timeout, but the wait restarts for
        // each one, so the whole body takes 30 seconds.
        let body = frames_then_stall(Duration::from_secs(6), 5);
        let service = idle_body_service(answers_with(body), Duration::from_secs(10));
        let response = service.oneshot(request(None)).await.unwrap();

        let start = tokio::time::Instant::now();
        let mut body = response.into_body();
        for _ in 0..5 {
            let frame = http_body_util::BodyExt::frame(&mut body).await;
            assert!(matches!(frame, Some(Ok(_))));
        }

        assert_eq!(start.elapsed(), Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn time_spent_between_reads_is_not_counted() {
        let body = frames_then_stall(Duration::ZERO, 2);
        let service = idle_body_service(answers_with(body), Duration::from_secs(10));
        let response = service.oneshot(request(None)).await.unwrap();
        let mut body = response.into_body();

        assert!(matches!(
            http_body_util::BodyExt::frame(&mut body).await,
            Some(Ok(_))
        ));
        // The reader is slow, but the body has data ready for it.
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert!(matches!(
            http_body_util::BodyExt::frame(&mut body).await,
            Some(Ok(_))
        ));

        let start = tokio::time::Instant::now();
        assert!(matches!(
            http_body_util::BodyExt::frame(&mut body).await,
            Some(Err(_))
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn the_body_uses_the_request_timeout() {
        // The first frame takes 20 seconds, so the shared timeout of 10 seconds would fail.
        let body = frames_then_stall(Duration::from_secs(20), 2);
        let service = idle_body_service(answers_with(body), Duration::from_secs(10));

        let start = tokio::time::Instant::now();
        let response = service
            .oneshot(request(Some(Duration::from_secs(30))))
            .await
            .unwrap();
        let result = http_body_util::BodyExt::collect(response.into_body()).await;

        assert!(result.is_err());
        // Frames arrive at 20 and 40 seconds, then nothing for 30 seconds.
        assert_eq!(start.elapsed(), Duration::from_secs(70));
    }

    #[tokio::test(start_paused = true)]
    async fn the_shared_timeout_can_change_after_the_service_is_built() {
        let service = TimeoutService::new(
            answers_after(Duration::from_secs(5)),
            Duration::from_secs(1),
        );
        service.timeout().set(Duration::from_secs(10));

        let result = service.oneshot(request(None)).await;

        assert!(result.is_ok());
    }
}
