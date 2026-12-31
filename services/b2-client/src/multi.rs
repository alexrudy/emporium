//! Access to B2 using separate credentials per bucket.
//!
//! B2 doesn't allow keys to access multiple specific buckets, they either access
//! all buckets, or just a single bucket.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use api_client::timeout::{SharedDuration, SharedTimeoutLayer};
use camino::Utf8Path;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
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

/// Implements a client-per-bucket caching scheme.
#[derive(Debug, Clone)]
enum B2BucketStatus {
    Authorized(B2Client),
    Key(B2ApplicationKey),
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
/// B2 doesn't allow keys to access multiple specific buckets, they either access
/// all buckets, or just a single bucket. This client is really a meta-client
/// which supports access to many buckets, each with their own key. Clients
/// are created on-demand, and then used to access B2 APIs. The underlying transport
/// usese Reqwest, and is shared among all clients.
#[derive(Debug, Clone)]
pub struct B2MultiClient {
    client: hyperdriver::client::SharedClientService<Body, Body>,
    buckets: Arc<DashMap<Box<str>, B2BucketStatus>>,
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
                    .map(|(b, k)| (b, B2BucketStatus::Key(k)))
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
        let bucket: Box<str> = bucket.into();
        match &mut self.buckets.entry(bucket.clone()) {
            Entry::Occupied(entry) => match entry.get() {
                B2BucketStatus::Authorized(client) => Ok(client.clone()),
                B2BucketStatus::Key(key) => {
                    let client = B2Client::from_client_and_authorization(
                        self.client.clone(),
                        key.fetch_authorization(&mut self.authorizing_client())
                            .await?,
                        key.clone(),
                    );

                    *entry.get_mut() = B2BucketStatus::Authorized(client.clone());
                    Ok(client)
                }
            },
            Entry::Vacant(_) => {
                Err(AuthenticationErrorKind::UnauthorizedBucket(bucket.clone()).into())
            }
        }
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
    use storage_driver::StorageErrorKind;

    use crate::application::B2Authorization;

    use super::*;

    #[tokio::test]
    async fn upload_of_a_missing_file_is_not_found() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v2/b2_list_buckets",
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
        let multi = B2MultiClient::new(HashMap::new());
        multi
            .buckets
            .insert("b".into(), B2BucketStatus::Authorized(client));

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
        let multi = B2MultiClient::new(HashMap::new());
        multi
            .buckets
            .insert("b".into(), B2BucketStatus::Authorized(client));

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
