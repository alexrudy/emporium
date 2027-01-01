//! Access to B2 using separate credentials per bucket.
//!
//! This is for credentials which are separate for each bucket. A single key which
//! can access several buckets, or all of them, works with [`B2Client`] instead.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use api_client::timeout::{SharedDuration, SharedTimeoutLayer};
use camino::Utf8Path;
use tokio::sync::OnceCell;
use tower::Layer as _;

use hyperdriver::Body;
use serde::{Deserialize, Serialize};

use storage_driver::StorageError;
use storage_driver::{Driver, Metadata, Reader, Writer};

use crate::application::AuthenticationError;
use crate::application::AuthenticationErrorKind;
use crate::application::B2ApplicationKey;
use crate::client::{B2Client, UploadSettings};

use super::B2_DEFAULT_TIMEOUT;
use super::B2_STORAGE_NAME;
use super::B2_STORAGE_SCHEME;

/// A bucket's key, and the client it is authorized with, once that has happened.
///
/// The client is authorized the first time the bucket is used, then kept. The
/// `OnceCell` lets concurrent first uses wait for that one authorization without
/// blocking the thread, and tries again if it fails or its caller is dropped.
#[derive(Debug)]
struct BucketEntry {
    key: B2ApplicationKey,
    client: OnceCell<B2Client>,
}

/// Configuration for a multi-client which uses a separate key per bucket.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct B2MultiConfig {
    /// Map of bucket names to application keys.
    #[serde(flatten)]
    pub buckets: HashMap<Box<str>, B2ApplicationKey>,
}

impl B2MultiConfig {
    /// Create a new multi-client from a configuration.
    pub fn client(self) -> B2MultiClient {
        if self.buckets.is_empty() {
            tracing::warn!("No buckets configured for B2 client");
        }
        B2MultiClient::new(self.buckets)
    }
}

/// API Client for accessing B2 with a separate key per bucket
///
/// A single key which can access several buckets, or all of them, works with
/// [`B2Client`] instead. This client is really a meta-client which supports access
/// to many buckets, each with their own key. Clients are created on-demand, and then
/// used to access B2 APIs. The underlying transport is shared among all clients.
#[derive(Debug, Clone)]
pub struct B2MultiClient {
    client: hyperdriver::client::SharedClientService<Body, Body>,
    /// The set of buckets is fixed when the client is built, so the map never changes.
    buckets: Arc<HashMap<Box<str>, BucketEntry>>,
    timeout: SharedDuration,
    uploads: UploadSettings,
}

impl B2MultiClient {
    /// Create a new multiclient, by providing a configuration map.
    ///
    /// The map should map bucket names to application keys. This client will then implement
    /// the `Driver` trait, and can be used to access B2 across multiple keys. Authorization
    /// and re-authentication will be handled transparently.
    pub fn new(buckets: HashMap<Box<str>, B2ApplicationKey>) -> Self {
        B2MultiClient {
            // Requests are timed out by the timeout shared with `set_timeout`, so the
            // transport has none of its own.
            client: hyperdriver::Client::build_tcp_http()
                .without_timeout()
                .build_service(),
            buckets: Arc::new(
                buckets
                    .into_iter()
                    .map(|(bucket, key)| {
                        let entry = BucketEntry {
                            key,
                            client: OnceCell::new(),
                        };
                        (bucket, entry)
                    })
                    .collect(),
            ),
            timeout: SharedDuration::new(B2_DEFAULT_TIMEOUT),
            uploads: Default::default(),
        }
    }

    /// Set the most data which is uploaded in a single request, for every bucket.
    ///
    /// See [`B2Client::with_large_file_threshold`].
    pub fn with_large_file_threshold(mut self, bytes: usize) -> Self {
        self.uploads.large_file_threshold = bytes;
        self
    }

    /// Set the client timeout, for every bucket, including buckets which are already
    /// authorized.
    pub fn set_timeout(&self, timeout: Duration) {
        self.timeout.set(timeout);
    }

    /// Delete a file and its history. See [`B2Client::delete_all_versions`].
    pub async fn delete_all_versions(
        &self,
        bucket: &str,
        remote: &Utf8Path,
    ) -> Result<(), StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.delete_all_versions(bucket, remote).await
    }

    /// Hide a file in a bucket. See [`B2Client::hide_file`].
    pub async fn hide_file(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.hide_file(bucket, remote).await
    }

    /// Get a client for a given bucket.
    async fn get_bucket_client(&self, bucket: &str) -> Result<B2Client, AuthenticationError> {
        let mut client = self.cached_bucket_client(bucket).await?;
        client.uploads = self.uploads.clone();
        client.api_client().set_timeout(self.timeout.get());
        Ok(client)
    }

    /// A service for authorization requests, which have no client of their own yet.
    fn authorizing_client(
        &self,
    ) -> api_client::timeout::TimeoutService<hyperdriver::client::SharedClientService<Body, Body>>
    {
        SharedTimeoutLayer::from(self.timeout.clone()).layer(self.client.clone())
    }

    async fn cached_bucket_client(&self, bucket: &str) -> Result<B2Client, AuthenticationError> {
        let Some(entry) = self.buckets.get(bucket) else {
            return Err(AuthenticationErrorKind::UnauthorizedBucket(bucket.into()).into());
        };

        let client = entry
            .client
            .get_or_try_init(|| async {
                let authorization = entry
                    .key
                    .fetch_authorization(&mut self.authorizing_client())
                    .await?;
                Ok::<_, AuthenticationError>(B2Client::from_client_and_authorization(
                    self.client.clone(),
                    authorization,
                    entry.key.clone(),
                ))
            })
            .await?;

        Ok(client.clone())
    }
}

#[async_trait::async_trait]
impl Driver for B2MultiClient {
    fn name(&self) -> &'static str {
        B2_STORAGE_NAME
    }

    fn scheme(&self) -> &str {
        B2_STORAGE_SCHEME
    }

    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.metadata(bucket, remote).await
    }

    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.delete(bucket, remote).await
    }

    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Reader<'_>,
    ) -> Result<(), StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.upload(bucket, remote, local).await
    }

    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.download(bucket, remote, local).await
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError> {
        let client = self.get_bucket_client(bucket).await?;
        client.list(bucket, prefix).await
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::RecvTimeoutError;

    use storage_driver::StorageErrorKind;

    use crate::application::B2Authorization;

    use super::*;

    const AUTHORIZATION: &str = r#"{"accountId":"a","authorizationToken":"t","apiInfo":{"storageApi":{"apiUrl":"https://api.backblazeb2.test","downloadUrl":"https://f999.backblazeb2.test","recommendedPartSize":100000000}}}"#;

    /// How long a test may run before it is taken to be deadlocked.
    const DEADLOCK_TIMEOUT: Duration = Duration::from_secs(5);

    /// A transport which answers authorization requests, and counts them.
    ///
    /// Each request waits `delay` before it is answered, so that concurrent callers
    /// overlap. The first `failures` requests get a 400, which is not retried.
    fn authorizing_transport(
        delay: Duration,
        failures: usize,
    ) -> (
        hyperdriver::client::SharedClientService<Body, Body>,
        Arc<AtomicUsize>,
    ) {
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = requests.clone();
        let service = tower::service_fn(move |_req: http::Request<Body>| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::time::sleep(delay).await;
                let response = if n < failures {
                    http::Response::builder()
                        .status(400)
                        .body(Body::from(bytes::Bytes::from_static(b"bad")))
                        .unwrap()
                } else {
                    http::Response::new(Body::from(bytes::Bytes::from_static(
                        AUTHORIZATION.as_bytes(),
                    )))
                };
                Ok::<_, hyperdriver::client::Error>(response)
            }
        });
        (hyperdriver::service::SharedService::new(service), requests)
    }

    /// A multi-client for `buckets`, which sends its requests through `transport`.
    fn multi_client(
        buckets: &[&str],
        transport: hyperdriver::client::SharedClientService<Body, Body>,
    ) -> B2MultiClient {
        let keys: HashMap<Box<str>, B2ApplicationKey> = buckets
            .iter()
            .map(|bucket| ((*bucket).into(), B2ApplicationKey::test()))
            .collect();
        let mut multi = B2MultiClient::new(keys);
        multi.client = transport;
        multi
    }

    /// A multi-client whose only bucket is already authorized with `client`.
    fn authorized_multi(bucket: &str, client: B2Client) -> B2MultiClient {
        let bucket: Box<str> = bucket.into();
        let entry = BucketEntry {
            key: B2ApplicationKey::test(),
            client: OnceCell::new_with(Some(client)),
        };
        let mut multi = B2MultiClient::new(HashMap::new());
        multi.buckets = Arc::new(HashMap::from([(bucket, entry)]));
        multi
    }

    /// Run `test` on a current-thread runtime, on a thread of its own.
    ///
    /// A deadlock in `test` blocks the runtime's thread, which also stops tokio's
    /// timers, so the test would never return. Waiting from another thread turns that
    /// into a failure after `DEADLOCK_TIMEOUT`.
    fn run_on_current_thread<F, Fut>(test: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = ()>,
    {
        let (done, finished) = std::sync::mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(test());
            drop(done);
        });

        match finished.recv_timeout(DEADLOCK_TIMEOUT) {
            Err(RecvTimeoutError::Timeout) => panic!(
                "the test did not finish within {DEADLOCK_TIMEOUT:?}, so it is probably deadlocked"
            ),
            // Disconnected means the test finished, or panicked. Its panic is
            // resumed below.
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
        }
        if let Err(panic) = thread.join() {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn concurrent_first_uses_of_one_bucket_authorize_once() {
        run_on_current_thread(|| async {
            let (transport, requests) = authorizing_transport(Duration::from_millis(50), 0);
            let multi = multi_client(&["b"], transport);

            let (first, second) =
                tokio::join!(multi.get_bucket_client("b"), multi.get_bucket_client("b"),);

            first.unwrap();
            second.unwrap();
            assert_eq!(requests.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn concurrent_first_uses_of_several_buckets_authorize_each_once() {
        run_on_current_thread(|| async {
            let (transport, requests) = authorizing_transport(Duration::from_millis(50), 0);
            let multi = multi_client(&["a", "b", "c"], transport);

            let results = futures::future::join_all(
                ["a", "b", "c", "a", "b", "c"].map(|bucket| multi.get_bucket_client(bucket)),
            )
            .await;

            for result in results {
                result.unwrap();
            }
            assert_eq!(requests.load(Ordering::SeqCst), 3);
        });
    }

    #[tokio::test]
    async fn failed_authorization_is_returned_and_tried_again() {
        let (transport, requests) = authorizing_transport(Duration::ZERO, 1);
        let multi = multi_client(&["b"], transport);

        multi.get_bucket_client("b").await.unwrap_err();
        multi.get_bucket_client("b").await.unwrap();

        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_the_first_caller_does_not_break_the_second() {
        let (transport, requests) = authorizing_transport(Duration::from_millis(50), 0);
        let multi = multi_client(&["b"], transport);

        // Dropped part way through its authorization.
        let first =
            tokio::time::timeout(Duration::from_millis(10), multi.get_bucket_client("b")).await;
        assert!(first.is_err());

        multi.get_bucket_client("b").await.unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unknown_bucket_is_an_error() {
        let (transport, requests) = authorizing_transport(Duration::ZERO, 0);
        let multi = multi_client(&["b"], transport);

        let error = multi.get_bucket_client("other").await.unwrap_err();

        assert!(matches!(
            error.kind,
            AuthenticationErrorKind::UnauthorizedBucket(ref bucket) if &**bucket == "other"
        ));
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn clones_share_the_authorization() {
        let (transport, requests) = authorizing_transport(Duration::ZERO, 0);
        let multi = multi_client(&["b"], transport);
        let clone = multi.clone();

        multi.get_bucket_client("b").await.unwrap();
        clone.get_bucket_client("b").await.unwrap();

        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn upload_of_a_missing_file_is_not_found() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_list_buckets",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            br#"{"buckets":[{"bucketId":"b","bucketName":"b","bucketType":"allPrivate"}]}"#
                .to_vec(),
        );
        let client = B2Client::from_client_and_authorization(
            hyperdriver::service::SharedService::new(mock),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );
        let multi = authorized_multi("b", client);

        let error = multi
            .upload_file("b", "file".into(), "/does/not/exist".into())
            .await
            .unwrap_err();

        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }

    #[tokio::test(start_paused = true)]
    async fn set_timeout_applies_to_buckets_which_are_already_authorized() {
        let service = tower::service_fn(|_req: http::Request<Body>| async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<_, hyperdriver::client::Error>(http::Response::new(Body::empty()))
        });
        let client = B2Client::from_client_and_authorization(
            hyperdriver::service::SharedService::new(service),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );
        let multi = authorized_multi("b", client);

        // Longer than the five second response.
        multi.set_timeout(Duration::from_secs(10));
        let bucket = multi.get_bucket_client("b").await.unwrap();
        bucket.api_client().get("").send().await.unwrap();

        // Shorter than the response, for the same bucket client.
        multi.set_timeout(Duration::from_secs(1));
        let bucket = multi.get_bucket_client("b").await.unwrap();
        let start = tokio::time::Instant::now();
        let error = bucket.api_client().get("").send().await.unwrap_err();

        assert!(matches!(error, hyperdriver::client::Error::RequestTimeout));
        assert_eq!(start.elapsed(), Duration::from_secs(1));
    }
}
