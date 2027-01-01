use std::sync::Arc;
use std::{fmt, ops::Deref};

use api_client::Secret;
use camino::{Utf8Path, Utf8PathBuf};
use echocache::Cached;
use serde::{Deserialize, Serialize};

use crate::{B2Client, B2RequestError, errors::B2ResponseExt, file::FileInfo};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub struct BucketID(Arc<str>);

impl BucketID {
    pub fn new<S>(id: S) -> Self
    where
        S: Into<String>,
    {
        BucketID(Arc::from(id.into()))
    }
}

impl From<String> for BucketID {
    fn from(value: String) -> Self {
        BucketID(value.into())
    }
}

impl From<BucketID> for String {
    fn from(value: BucketID) -> Self {
        value.0.deref().to_owned()
    }
}

impl fmt::Display for BucketID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<Bucket> for BucketID {
    fn from(value: Bucket) -> Self {
        value.bucket_id
    }
}

impl AsRef<BucketID> for BucketID {
    fn as_ref(&self) -> &BucketID {
        self
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bucket {
    bucket_name: String,
    bucket_id: BucketID,
    bucket_type: BucketType,
}

impl Bucket {
    #[allow(unused)]
    pub fn name(&self) -> &str {
        &self.bucket_name
    }

    pub fn id(&self) -> &BucketID {
        &self.bucket_id
    }

    pub fn kind(&self) -> &BucketType {
        &self.bucket_type
    }
}

impl AsRef<BucketID> for Bucket {
    fn as_ref(&self) -> &BucketID {
        &self.bucket_id
    }
}

pub(crate) enum SelectBucket {
    All,
    ByID(BucketID),
    ByName(String),
}

impl From<BucketID> for SelectBucket {
    fn from(value: BucketID) -> Self {
        SelectBucket::ByID(value)
    }
}

impl From<String> for SelectBucket {
    fn from(value: String) -> Self {
        SelectBucket::ByName(value)
    }
}

impl From<Bucket> for SelectBucket {
    fn from(value: Bucket) -> Self {
        SelectBucket::ByID(value.bucket_id)
    }
}

impl From<()> for SelectBucket {
    fn from(_: ()) -> Self {
        SelectBucket::All
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BucketType {
    AllPrivate,
    AllPublic,
    Snapshot,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BucketListBody {
    account_id: Secret,
    #[serde(skip_serializing_if = "Option::is_none")]
    bucket_id: Option<BucketID>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bucket_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bucket_types: Option<Vec<BucketType>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BucketListResponse {
    buckets: Vec<Bucket>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileListBody {
    bucket_id: BucketID,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_file_name: Option<Utf8PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_file_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    prefix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delimiter: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileListResponse {
    files: Vec<FileInfo>,
    next_file_name: Option<Utf8PathBuf>,
}

impl B2Client {
    /// Get a bucket by name.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn get_bucket(&self, name: &str) -> Result<Bucket, Arc<B2RequestError>> {
        let cache = if let Some(cache) = { self.buckets.get(name).map(|r| r.value().clone()) } {
            cache
        } else {
            let cache = self
                .buckets
                .entry(name.into())
                .or_insert(Cached::new(Some(std::time::Duration::from_secs(300))));
            cache.clone()
        };

        if cache.map_cached(Result::is_err).unwrap_or(false) {
            cache.clear();
        }

        let name = name.to_owned();
        let client = self.clone();
        cache
            .get(move || {
                Box::pin(async move {
                    client
                        .b2_list_buckets(SelectBucket::ByName(name.clone()), None)
                        .await
                        .and_then(|mut v| v.pop().ok_or(B2RequestError::BucketNotFound(name)))
                        .map_err(Arc::new)
                })
            })
            .await
    }

    /// List all buckets with the B2 API
    #[tracing::instrument(level = "trace", skip_all)]
    pub(crate) async fn b2_list_buckets<L: Into<SelectBucket>>(
        &self,
        select: L,
        filter: Option<&[BucketType]>,
    ) -> Result<Vec<Bucket>, B2RequestError> {
        tracing::trace!("request");

        let bucket_select: SelectBucket = select.into();

        let (bucket_id, bucket_name) = match bucket_select {
            SelectBucket::All => (None, None),
            SelectBucket::ByID(id) => (Some(id), None),
            SelectBucket::ByName(name) => (None, Some(name)),
        };

        let body = BucketListBody {
            account_id: self.authorization().account_id.clone(),
            bucket_id,
            bucket_name,
            bucket_types: filter.map(|f| f.to_vec()),
        };

        tracing::trace!("body: {body:?}");

        let buckets: BucketListResponse = self
            .execute(self.authorization().post("b2_list_buckets", &body))
            .await
            .map_err(B2RequestError::Client)?
            .deserialize()
            .await?;

        Ok(buckets.buckets)
    }

    /// List all file names with the B2 API
    #[tracing::instrument(level="trace", skip_all, fields(bucket=%bucket.as_ref()))]
    pub(crate) async fn b2_list_file_names<B: AsRef<BucketID>>(
        &self,
        bucket: B,
        prefix: Option<String>,
        delimiter: Option<String>,
    ) -> Result<Vec<FileInfo>, B2RequestError> {
        tracing::trace!("starting request");

        let mut body = FileListBody {
            bucket_id: bucket.as_ref().clone(),
            start_file_name: None,
            max_file_count: Some(1000),
            prefix,
            delimiter,
        };
        let mut infos = Vec::new();

        loop {
            let resp = self
                .execute(self.authorization().post("b2_list_file_names", &body))
                .await?;

            let file_list: FileListResponse = resp.deserialize().await?;

            infos.extend(file_list.files);

            match file_list.next_file_name {
                Some(name) => body.start_file_name = Some(name),
                None => break,
            };
        }

        Ok(infos)
    }

    /// Find the file with exactly this name, if it exists.
    ///
    /// Makes a single request. B2 returns names in sorted order starting at `name`,
    /// so a file called `name` is always the first result if it exists. Later pages
    /// are not requested, and a longer name that shares the prefix is not a match.
    #[tracing::instrument(level="trace", skip_all, fields(bucket=%bucket.as_ref()))]
    pub(crate) async fn b2_get_file_info_by_name<B: AsRef<BucketID>>(
        &self,
        bucket: B,
        name: &Utf8Path,
    ) -> Result<Option<FileInfo>, B2RequestError> {
        let body = FileListBody {
            bucket_id: bucket.as_ref().clone(),
            start_file_name: Some(name.to_owned()),
            max_file_count: Some(1),
            prefix: Some(name.to_string()),
            delimiter: None,
        };

        let resp = self
            .execute(self.authorization().post("b2_list_file_names", &body))
            .await?;

        let file_list: FileListResponse = resp.deserialize().await?;

        Ok(file_list
            .files
            .into_iter()
            .next()
            // Compared as strings: paths ignore a trailing slash, so `foo/` would equal `foo`.
            .filter(|info| info.path().as_str() == name.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use hyperdriver::service::SharedService;
    use serde_json::json;
    use storage_driver::{Driver as _, StorageErrorKind};
    use tower::ServiceExt as _;

    use crate::B2ApplicationKey;
    use crate::application::B2Authorization;

    use super::*;

    #[tokio::test]
    async fn cache_get_bucket() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_list_buckets",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json! {
                {
                    "buckets": [
                        {
                            "bucketId": "test",
                            "bucketName": "test",
                            "bucketType": "allPrivate"
                        }
                    ]
                }
            })
            .unwrap(),
        );

        let client = B2Client::from_client_and_authorization(
            SharedService::new(mock),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );

        let bucket = client.get_bucket("test").await.unwrap();
        assert_eq!(bucket.name(), "test");

        let bucket = client.get_bucket("test").await.unwrap();
        assert_eq!(bucket.name(), "test");
    }

    #[tokio::test]
    async fn driver_reuses_cached_bucket() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_list_buckets",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json! {
                {
                    "buckets": [
                        {
                            "bucketId": "test",
                            "bucketName": "test",
                            "bucketType": "allPrivate"
                        }
                    ]
                }
            })
            .unwrap(),
        );
        mock.add(
            "/b2api/v4/b2_list_file_names",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json!({ "files": [], "nextFileName": null })).unwrap(),
        );

        let lookups = Arc::new(AtomicUsize::new(0));
        let counter = lookups.clone();
        let service = mock.map_request(move |req: http::Request<hyperdriver::Body>| {
            if req.uri().path().ends_with("b2_list_buckets") {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            req
        });

        let client = B2Client::from_client_and_authorization(
            SharedService::new(service),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );

        client.list("test", None).await.unwrap();
        client.list("test", None).await.unwrap();
        client.metadata("test", "missing".into()).await.unwrap_err();

        assert_eq!(lookups.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn missing_bucket_is_bucket_not_found() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_list_buckets",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json!({ "buckets": [] })).unwrap(),
        );

        let client = B2Client::from_client_and_authorization(
            SharedService::new(mock),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );

        // Twice, so that the second call runs against a cached error.
        for _ in 0..2 {
            let error = client.get_bucket("missing").await.unwrap_err();
            assert!(
                matches!(error.as_ref(), B2RequestError::BucketNotFound(name) if name == "missing")
            );

            let error = client.list("missing", None).await.unwrap_err();
            assert_eq!(error.kind(), StorageErrorKind::BucketNotFound);
        }
    }

    #[tokio::test]
    async fn download_from_a_missing_bucket_is_bucket_not_found() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/file/missing/foo",
            http::StatusCode::NOT_FOUND,
            http::HeaderMap::new(),
            serde_json::to_vec(&json!({ "status": 404, "code": "not_found", "message": "" }))
                .unwrap(),
        );
        mock.add(
            "/b2api/v4/b2_list_buckets",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json!({ "buckets": [] })).unwrap(),
        );

        let client = B2Client::from_client_and_authorization(
            SharedService::new(mock),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );

        let error = client
            .download("missing", "foo".into(), &mut Vec::new())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::BucketNotFound);
    }

    /// A fake B2 bucket holding `files` (name, content length), sorted by name.
    ///
    /// It answers `b2_list_file_names` the way B2 does: files whose names start with
    /// `prefix` and sort at or after `startFileName`, at most `maxFileCount` of them,
    /// with `nextFileName` set when more remain. Every listing request body is recorded.
    #[derive(Clone)]
    struct FakeBucket {
        files: Vec<(&'static str, usize)>,
        requests: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    }

    impl FakeBucket {
        fn new(files: Vec<(&'static str, usize)>) -> Self {
            Self {
                files,
                requests: Default::default(),
            }
        }

        fn client(&self) -> B2Client {
            B2Client::from_client_and_authorization(
                SharedService::new(self.clone()),
                B2Authorization::test(),
                B2ApplicationKey::test(),
            )
        }

        fn requests(&self) -> Vec<serde_json::Value> {
            self.requests.lock().unwrap().clone()
        }

        fn list(&self, body: &serde_json::Value) -> serde_json::Value {
            let prefix = body["prefix"].as_str().unwrap_or("");
            let start = body["startFileName"].as_str().unwrap_or("");
            let max = body["maxFileCount"].as_u64().unwrap_or(100) as usize;

            let matching: Vec<_> = self
                .files
                .iter()
                .filter(|(name, _)| name.starts_with(prefix) && *name >= start)
                .collect();

            let files: Vec<_> = matching
                .iter()
                .take(max)
                .map(|(name, len)| {
                    json!({
                        "accountId": "a",
                        "action": "upload",
                        "bucketId": "test",
                        "contentLength": len,
                        "contentType": "b2/x-auto",
                        "fileId": name,
                        "fileName": name,
                        "uploadTimestamp": 1,
                    })
                })
                .collect();

            let next = matching.get(max).map(|(name, _)| *name);
            json!({ "files": files, "nextFileName": next })
        }
    }

    impl tower::Service<http::Request<hyperdriver::Body>> for FakeBucket {
        type Response = http::Response<hyperdriver::Body>;
        type Error = hyperdriver::client::Error;
        type Future = futures::future::BoxFuture<'static, Result<Self::Response, Self::Error>>;

        fn poll_ready(
            &mut self,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: http::Request<hyperdriver::Body>) -> Self::Future {
            let this = self.clone();
            Box::pin(async move {
                let response = if req.uri().path().ends_with("b2_list_file_names") {
                    let bytes = http_body_util::BodyExt::collect(req.into_body())
                        .await
                        .map(|collected| collected.to_bytes())
                        .unwrap_or_default();
                    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                    let response = this.list(&body);
                    this.requests.lock().unwrap().push(body);
                    response
                } else {
                    json!({
                        "buckets": [{
                            "bucketId": "test",
                            "bucketName": "test",
                            "bucketType": "allPrivate"
                        }]
                    })
                };

                let bytes = serde_json::to_vec(&response).unwrap();
                Ok(http::Response::new(hyperdriver::Body::from(
                    bytes::Bytes::from(bytes),
                )))
            })
        }
    }

    #[tokio::test]
    async fn list_prefix_matches_whole_path_components() {
        let fake = FakeBucket::new(vec![("foo", 3), ("foo-a", 2), ("foo/a", 1), ("foobar", 9)]);
        let client = fake.client();

        for prefix in ["foo", "foo/"] {
            let mut names = client
                .list("test", Some(Utf8Path::new(prefix)))
                .await
                .unwrap();
            names.sort();
            assert_eq!(names, ["foo", "foo/a"], "prefix {prefix:?}");
        }
    }

    #[tokio::test]
    async fn metadata_returns_exact_name_when_longer_name_shares_prefix() {
        let fake = FakeBucket::new(vec![("foo", 3), ("foobar", 9)]);
        let client = fake.client();

        let metadata = client.metadata("test", "foo".into()).await.unwrap();
        assert_eq!(metadata.size, 3);
    }

    #[tokio::test]
    async fn metadata_is_not_found_when_only_longer_name_exists() {
        let fake = FakeBucket::new(vec![("foobar", 9)]);
        let client = fake.client();

        let error = client.metadata("test", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }

    #[tokio::test]
    async fn metadata_is_not_found_when_only_a_folder_marker_exists() {
        let fake = FakeBucket::new(vec![("foo/", 0)]);
        let client = fake.client();

        let error = client.metadata("test", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }

    #[tokio::test]
    async fn metadata_is_not_found_when_nothing_matches() {
        let fake = FakeBucket::new(vec![]);
        let client = fake.client();

        let error = client.metadata("test", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }

    #[tokio::test]
    async fn metadata_sends_one_exact_listing_request() {
        // Both names exist, so B2 returns a `nextFileName` for the single-file page.
        let fake = FakeBucket::new(vec![("foo", 3), ("foobar", 9)]);
        let client = fake.client();

        client.metadata("test", "foo".into()).await.unwrap();

        assert_eq!(
            fake.requests(),
            vec![json!({
                "bucketId": "test",
                "startFileName": "foo",
                "maxFileCount": 1,
                "prefix": "foo",
            })]
        );
    }
}
