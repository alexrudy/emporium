//! Core client for access files on B2 using the storage driver API.

use std::sync::Arc;

use api_client::response::ResponseExt as _;
use api_client::{ApiClient, Authentication};
use camino::Utf8Path;
use dashmap::DashMap;
use http_body_util::BodyExt as _;

use futures::StreamExt;
use hyperdriver::Body;
use tokio::io;
use tokio::io::AsyncWriteExt;

use echocache::Cached;
use storage_driver::{Driver, Metadata, Reader, StorageError, StorageErrorKind, Writer};

use crate::application::B2ApplicationKey;
use crate::application::{AuthenticationError, B2Authorization};
use crate::errors::B2RequestError;
use crate::retry::backoff;

use super::B2_DEFAULT_CONCURRENCY;
use super::B2_STORAGE_NAME;
use super::B2_STORAGE_SCHEME;

/// Helper to convert io::Error to StorageError
fn io_error_to_storage(err: std::io::Error) -> StorageError {
    let kind = match err.kind() {
        std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
        _ => StorageErrorKind::Io,
    };
    StorageError::new(B2_STORAGE_NAME, kind, err)
}

type BucketResult = Result<crate::bucket::Bucket, Arc<B2RequestError>>;
type ArcLockMap<K, V> = Arc<DashMap<K, V>>;

#[derive(Debug, Clone)]
pub(crate) struct UploadSettings {
    pub(crate) concurrency: usize,
    /// Raised to the part size if it is smaller.
    pub(crate) large_file_threshold: usize,
}

impl Default for UploadSettings {
    fn default() -> Self {
        UploadSettings {
            concurrency: B2_DEFAULT_CONCURRENCY,
            large_file_threshold: 0,
        }
    }
}

/// API client for accessing B2 with a single application key.
///
/// Create a single client from a B2ApplicationKey.
#[derive(Debug, Clone)]
pub struct B2Client {
    pub(crate) client: api_client::ApiClient<B2Authorization>,
    keys: Arc<B2ApplicationKey>,
    pub(crate) buckets: ArcLockMap<String, Cached<BucketResult>>,

    /// Upload settings for this client.
    pub(crate) uploads: UploadSettings,
}

impl B2Client {
    #[cfg(test)]
    pub(crate) fn test() -> Self {
        let client = hyperdriver::Client::build_tcp_http()
            .without_timeout()
            .build_service();
        let authorization = B2Authorization::test();
        let keys = B2ApplicationKey::test();
        B2Client::from_client_and_authorization(client, authorization, keys)
    }

    /// Create a client which uses `client` for its requests.
    ///
    /// The transport should have no timeout of its own: the API client's timeout,
    /// which starts at [`crate::B2_DEFAULT_TIMEOUT`], applies to every request.
    pub(crate) fn from_client_and_authorization(
        client: hyperdriver::client::SharedClientService<Body, Body>,
        authorization: B2Authorization,
        keys: B2ApplicationKey,
    ) -> Self {
        let api_client = api_client::ApiClient::new_with_inner_service(
            authorization
                .api_url()
                .to_string()
                .parse()
                .expect("Invalid API URL"),
            authorization,
            client,
        );
        api_client.set_timeout(crate::B2_DEFAULT_TIMEOUT);

        B2Client {
            client: api_client,
            keys: Arc::new(keys),
            buckets: Default::default(),
            uploads: Default::default(),
        }
    }

    /// Set the most data which is uploaded in a single request. Anything longer
    /// is uploaded as a B2 large file.
    ///
    /// This defaults to the part size which B2 recommends, and can't be set below
    /// it, or above the 5 GB limit which B2 puts on a single upload.
    ///
    /// A higher threshold costs memory. An upload can hold one and a half times
    /// this much while its buffer grows, or this much plus a part for each
    /// concurrent part upload.
    pub fn with_large_file_threshold(mut self, bytes: usize) -> Self {
        self.uploads.large_file_threshold = bytes;
        self
    }

    pub(crate) fn authorization(&self) -> arc_swap::Guard<Arc<B2Authorization>> {
        self.client.auth()
    }

    pub(crate) async fn refresh_authorization(&self) -> Result<(), AuthenticationError> {
        tracing::debug!(
            key = self.keys.key_id().revealed(),
            "Refreshing B2 authorization"
        );

        let mut service = self.client.inner().clone();
        let auth = self.keys.fetch_authorization(&mut service).await?;
        {
            self.client.refresh_auth(auth);
        }
        Ok(())
    }

    /// Send an API request, retrying transient failures.
    ///
    /// Uploads don't use this, because each retry needs a new upload URL.
    pub(crate) async fn execute(
        &self,
        request: http::Request<Body>,
    ) -> Result<api_client::response::Response, api_client::Error> {
        self.client
            .execute_with_retry(request, crate::retry::backoff())
            .await
    }

    /// Access the inner API Client
    pub fn api_client(&self) -> &ApiClient<impl Authentication + use<>> {
        &self.client
    }
}

macro_rules! auth {
($driver:ident.$method:ident($($args:expr),+)) => {
    async {
        let mut result = $driver.$method($($args),+).await;
        if let Err(err) = &result {
            if let Some(err) = err.b2() {
                if err.kind().needs_new_authorization() {
                    if let Err(error) = $driver.refresh_authorization().await {
                        tracing::error!("Encountered an error refreshing credentials: {error}");
                    } else {
                        tracing::debug!("Refreshed B2 Authorization credentials");
                        result = $driver.$method($($args),+).await;
                    }
                }
            }
        }
        result
    }
};
}
pub(crate) use auth;

impl B2Client {
    async fn impl_download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        let response = match auth!(self.b2_download_file_by_name(bucket, remote)).await {
            Ok(response) => response,
            Err(error) => {
                let error = StorageError::from(error);
                // The download doesn't look up the bucket first, so check now whether it is
                // the file or the bucket which is missing.
                if error.kind() == StorageErrorKind::NotFound
                    && let Err(lookup) = auth!(self.get_bucket(bucket)).await
                    && matches!(lookup.as_ref(), B2RequestError::BucketNotFound(_))
                {
                    return Err(lookup.unwrap_arc());
                }
                return Err(error);
            }
        };

        // Scoped so that no borrow of the response lives across an await. The body
        // isn't `Sync` with all of hyperdriver's features, such as `axum`.
        let (file_id, length) = {
            let header = |name| response.headers().get(name)?.to_str().ok();
            let file_id = header("x-bz-file-id").map(str::to_owned);
            let length: Option<u64> = header("content-length").and_then(|value| value.parse().ok());
            (file_id, length)
        };

        let mut stream = response.into_response().into_body().into_data_stream();
        let mut written = 0;
        let mut progressed = false;
        let mut retries = backoff();

        while let Some(chunk) = stream.next().await {
            let error = match chunk {
                Ok(chunk) => {
                    local.write_all(&chunk).await.map_err(io_error_to_storage)?;
                    written += chunk.len() as u64;
                    progressed = true;
                    continue;
                }
                Err(error) => error,
            };

            if length == Some(written) {
                break;
            }

            // The limit is on consecutive failures, so that a large download can
            // survive more interruptions than a single request.
            if std::mem::take(&mut progressed) {
                retries = backoff();
            }

            let (Some(file_id), Some(wait)) = (&file_id, retries.next_delay(None)) else {
                return Err(io_error_to_storage(io::Error::other(error)));
            };

            tracing::debug!(%written, %error, "resuming download");
            tokio::time::sleep(wait).await;

            stream = auth!(self.b2_resume_download(file_id, written))
                .await?
                .into_response()
                .into_body()
                .into_data_stream();
        }

        local.flush().await.map_err(io_error_to_storage)?;

        Ok(())
    }
}

#[async_trait::async_trait]
impl Driver for B2Client {
    fn name(&self) -> &'static str {
        B2_STORAGE_NAME
    }

    fn scheme(&self) -> &str {
        B2_STORAGE_SCHEME
    }

    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError> {
        let bucket = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?;

        let info = auth!(self.b2_get_file_info_by_name(bucket.id(), remote))
            .await?
            .ok_or_else(|| {
                StorageError::new(
                    B2_STORAGE_NAME,
                    StorageErrorKind::NotFound,
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("no file named {remote}"),
                    ),
                )
            })?;
        Ok(info.into())
    }

    /// Delete a file, including every version of it.
    ///
    /// B2 keeps old versions, so this removes the file's history permanently, not only
    /// its current version. To hide a file and keep its history, use
    /// [`B2Client::hide_file`] instead.
    ///
    /// A hidden file is [`StorageErrorKind::NotFound`], as it is to the other
    /// operations here, and its history is kept. Use [`B2Client::delete_all_versions`]
    /// to remove it.
    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        let bucket_id = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?
            .id()
            .clone();

        self.delete_visible_file(&bucket_id, remote).await?;
        Ok(())
    }

    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Reader<'_>,
    ) -> Result<(), StorageError> {
        let bucket_id = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?
            .id()
            .clone();

        self.upload_reader(bucket_id, local, remote, None).await?;
        Ok(())
    }

    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        self.impl_download(bucket, remote, local).await?;
        Ok(())
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError> {
        let bucket = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?;

        // An empty prefix lists the whole bucket, the same as no prefix.
        let prefix = prefix
            .filter(|prefix| !prefix.as_str().is_empty())
            .map(|prefix| Utf8Path::new(prefix.as_str().trim_end_matches('/')));

        // B2 matches a prefix as a string, so asking for `foo` would also page through
        // `foobar`. The other drivers match whole path components: the file at the prefix,
        // and the files below it. Ask for each of those separately.
        let mut infos = Vec::new();
        if let Some(prefix) = prefix {
            infos.extend(auth!(self.b2_get_file_info_by_name(bucket.id(), prefix)).await?);
        }
        let below = prefix.map(|prefix| format!("{prefix}/"));
        infos.extend(auth!(self.b2_list_file_names(bucket.id(), below.clone(), None)).await?);

        Ok(infos.into_iter().map(|f| f.path().to_string()).collect())
    }
}
