use std::fmt;
use std::ops::Deref;
use std::sync::Arc;

use api_client::Secret;
use camino::{Utf8Path, Utf8PathBuf};
use futures::TryStreamExt as _;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use storage_driver::{Metadata, StorageError, StorageErrorKind};

use crate::bucket::BucketID;
use crate::client::auth;
use crate::errors::{B2ErrorCode, B2ResponseExt};
use crate::{B2_STORAGE_NAME, B2Client, B2RequestError};

pub use self::mime::BzMime;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(from = "String", into = "String")]
pub struct FileID(Arc<str>);

impl fmt::Display for FileID {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl From<String> for FileID {
    fn from(value: String) -> Self {
        FileID(value.into())
    }
}

impl From<FileID> for String {
    fn from(value: FileID) -> Self {
        value.0.deref().to_owned()
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Start,
    Upload,
    Hide,
    Folder,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(unused)]
#[serde(rename_all = "camelCase")]
pub struct FileInfo {
    account_id: Secret,
    action: Action,
    bucket_id: BucketID,
    content_length: usize,
    // content_sha1: Option<Sha1>,
    content_type: BzMime,
    file_id: FileID,
    file_name: Utf8PathBuf,
    upload_timestamp: u64,
}

impl FileInfo {
    pub fn path(&self) -> &Utf8Path {
        &self.file_name
    }

    #[allow(unused)]
    pub fn id(&self) -> &FileID {
        &self.file_id
    }
}

impl From<FileInfo> for Metadata {
    fn from(value: FileInfo) -> Self {
        Metadata {
            size: value
                .content_length
                .try_into()
                .expect("File size larger than u64"),
            created: Timestamp::from_millisecond(
                value
                    .upload_timestamp
                    .try_into()
                    .expect("timestamp overflow"),
            )
            .expect("Invalid timestamp"),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[allow(unused)]
#[serde(rename_all = "camelCase")]
struct FileDeleteRequest<'f> {
    file_name: &'f Utf8Path,
    file_id: &'f FileID,
    #[serde(skip_serializing_if = "Option::is_none")]
    bypass_governance: Option<bool>,
}

/// The most versions of one file which are deleted at the same time.
const DELETE_CONCURRENCY: usize = 4;

/// The most entries which are requested from `b2_list_file_versions` at once.
const VERSION_PAGE_SIZE: usize = 1000;

/// The action of a version, from `b2_list_file_versions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum VersionAction {
    Start,
    Upload,
    Hide,
    Folder,
    /// An action which B2 has added since this library was written.
    #[serde(other)]
    Unknown,
}

/// An entry from `b2_list_file_versions`.
///
/// Only the fields which deleting and hiding need are read, so that a null in any
/// other field can't stop the listing. `fileId` is null for folders.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileVersion {
    file_name: Utf8PathBuf,
    file_id: Option<FileID>,
    action: VersionAction,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileVersionListBody<'f> {
    bucket_id: &'f BucketID,
    prefix: &'f Utf8Path,
    start_file_name: &'f Utf8Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_file_id: Option<&'f FileID>,
    max_file_count: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileVersionListResponse {
    files: Vec<FileVersion>,
    next_file_name: Option<Utf8PathBuf>,
    next_file_id: Option<FileID>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileHideRequest<'f> {
    bucket_id: &'f BucketID,
    file_name: &'f Utf8Path,
}

/// The versions which can be deleted or hidden, newest first, with their actions.
///
/// Unfinished large files (`start`) may still be uploading, and folders aren't files,
/// so neither is included. An action this library doesn't know is left out too, rather
/// than being deleted without knowing what it is.
fn live_versions(versions: Vec<FileVersion>) -> Vec<(VersionAction, FileID)> {
    versions
        .into_iter()
        .filter_map(|version| match (version.action, version.file_id) {
            (VersionAction::Upload | VersionAction::Hide, Some(id)) => Some((version.action, id)),
            (VersionAction::Upload | VersionAction::Hide, None) => {
                tracing::warn!(file = %version.file_name, "Skipping a version without an ID");
                None
            }
            (VersionAction::Unknown, _) => {
                tracing::warn!(file = %version.file_name, "Skipping a version with an unknown action");
                None
            }
            (VersionAction::Start | VersionAction::Folder, _) => None,
        })
        .collect()
}

impl B2Client {
    #[tracing::instrument(level="trace", skip_all, fields(%name))]
    pub(crate) async fn b2_delete_file_version(
        &self,
        name: &Utf8Path,
        id: &FileID,
    ) -> Result<(), B2RequestError> {
        let body = FileDeleteRequest {
            file_name: name,
            file_id: id,
            bypass_governance: None,
        };

        self.execute(self.authorization().post("b2_delete_file_version", &body))
            .await?
            .handle_errors()
            .await?;

        Ok(())
    }

    /// Send one page of `b2_list_file_versions`, for versions whose names start with
    /// `name`, from `start`.
    #[tracing::instrument(level = "trace", skip_all, fields(%name))]
    async fn b2_list_file_versions(
        &self,
        bucket: &BucketID,
        name: &Utf8Path,
        start: (&Utf8Path, Option<&FileID>),
    ) -> Result<FileVersionListResponse, B2RequestError> {
        let body = FileVersionListBody {
            bucket_id: bucket,
            prefix: name,
            start_file_name: start.0,
            start_file_id: start.1,
            max_file_count: VERSION_PAGE_SIZE,
        };

        self.execute(self.authorization().post("b2_list_file_versions", &body))
            .await?
            .deserialize()
            .await
    }

    /// Hide a file with the B2 API.
    #[tracing::instrument(level = "trace", skip(self, bucket), fields(%name))]
    async fn b2_hide_file(&self, bucket: &BucketID, name: &Utf8Path) -> Result<(), B2RequestError> {
        let body = FileHideRequest {
            bucket_id: bucket,
            file_name: name,
        };

        self.execute(self.authorization().post("b2_hide_file", &body))
            .await?
            .handle_errors()
            .await?;

        Ok(())
    }

    /// Every version of the file `name`, newest first.
    ///
    /// B2 lists entries sorted by name, and the versions of one name newest first. So
    /// the versions of `name` come before any other name which starts with it, and
    /// listing stops at the first entry with a different name. `foo` never reads past
    /// `foo/bar` or `foobar`.
    async fn list_versions(
        &self,
        bucket: &BucketID,
        name: &Utf8Path,
    ) -> Result<Vec<FileVersion>, B2RequestError> {
        let mut versions = Vec::new();
        let mut next: Option<(Utf8PathBuf, FileID)> = None;

        loop {
            let start = match &next {
                Some((next_name, next_id)) => (next_name.as_path(), Some(next_id)),
                None => (name, None),
            };
            let page = auth!(self.b2_list_file_versions(bucket, name, start)).await?;

            for version in page.files {
                // Compared as strings: paths ignore a trailing slash, so `foo/` would
                // equal `foo`.
                if version.file_name.as_str() != name.as_str() {
                    return Ok(versions);
                }
                versions.push(version);
            }

            match (page.next_file_name, page.next_file_id) {
                (Some(next_name), Some(next_id)) if next_name.as_str() == name.as_str() => {
                    next = Some((next_name, next_id));
                }
                _ => return Ok(versions),
            }
        }
    }

    /// Delete one version of `name`. A version which is already gone counts as deleted,
    /// so deletes which run at the same time don't fail one another.
    async fn delete_version(&self, name: &Utf8Path, id: &FileID) -> Result<(), B2RequestError> {
        match auth!(self.b2_delete_file_version(name, id)).await {
            Err(error)
                if error
                    .b2()
                    .is_some_and(|error| matches!(error.kind(), B2ErrorCode::FileNotPresent)) =>
            {
                tracing::debug!(%id, "Version was already deleted");
                Ok(())
            }
            result => result,
        }
    }

    /// Delete a file from a bucket, including every version of it.
    ///
    /// B2 keeps the old versions of a file when it is uploaded again, and hides a file
    /// with a hide marker, so this deletes the file's history as well as its current
    /// version. The history is gone for good. It works on hidden files too, unlike
    /// [`Driver::delete`](storage_driver::Driver::delete). Only the versions of exactly
    /// `name` are deleted, and unfinished large file uploads are left alone, because
    /// another writer may still be uploading them.
    ///
    /// A file with no versions to delete is [`B2RequestError::FileNotFound`].
    ///
    /// Each version is one request. The older versions are deleted first, a few at a
    /// time, and the newest only after all of them succeed. If a request fails part way,
    /// the newest version or hide marker is still in place, so an older version can't
    /// become the current one again.
    #[tracing::instrument(level="debug", skip(self, bucket), fields(bucket=%bucket.as_ref()))]
    pub async fn delete_file<B: AsRef<BucketID>>(
        &self,
        bucket: B,
        name: &Utf8Path,
    ) -> Result<(), B2RequestError> {
        let versions = live_versions(self.list_versions(bucket.as_ref(), name).await?);
        self.delete_versions(name, &versions).await
    }

    /// [`B2Client::delete_file`], for a file which isn't hidden. A hidden file is
    /// [`B2RequestError::FileNotFound`], and is left as it is.
    #[tracing::instrument(level = "debug", skip(self), fields(%bucket))]
    pub(crate) async fn delete_visible_file(
        &self,
        bucket: &BucketID,
        name: &Utf8Path,
    ) -> Result<(), B2RequestError> {
        let versions = live_versions(self.list_versions(bucket, name).await?);

        // A file is hidden when its newest version is a hide marker.
        if let Some((VersionAction::Hide, _)) = versions.first() {
            return Err(B2RequestError::FileNotFound(name.to_string()));
        }
        self.delete_versions(name, &versions).await
    }

    /// Delete `versions` of `name`, which are newest first.
    async fn delete_versions(
        &self,
        name: &Utf8Path,
        versions: &[(VersionAction, FileID)],
    ) -> Result<(), B2RequestError> {
        let Some(((_, current), older)) = versions.split_first() else {
            return Err(B2RequestError::FileNotFound(name.to_string()));
        };

        futures::stream::iter(older.iter().map(Ok::<_, B2RequestError>))
            .try_for_each_concurrent(DELETE_CONCURRENCY, move |(_, id)| async move {
                self.delete_version(name, id).await
            })
            .await?;

        self.delete_version(name, current).await
    }

    /// Delete a file and its whole history, whether or not it is hidden.
    ///
    /// This is [`B2Client::delete_file`] for a bucket given by name. A file with no
    /// versions is [`StorageErrorKind::NotFound`].
    pub async fn delete_all_versions(
        &self,
        bucket: &str,
        remote: &Utf8Path,
    ) -> Result<(), StorageError> {
        let bucket = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?;
        self.delete_file(bucket.id(), remote).await?;
        Ok(())
    }

    /// Hide a file, so that listings, metadata and downloads by name no longer find it.
    ///
    /// The old versions are kept, and still take up storage until a lifecycle rule or
    /// [`B2Client::delete_all_versions`] removes them. Hiding a file
    /// which is already hidden does nothing. A file with no versions is
    /// [`StorageErrorKind::NotFound`].
    pub async fn hide_file(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        let bucket = auth!(self.get_bucket(bucket))
            .await
            .map_err(B2RequestError::unwrap_arc)?;
        let bucket_id = bucket.id();

        // A file is hidden when its newest version is a hide marker.
        let versions = live_versions(self.list_versions(bucket_id, remote).await?);
        match versions.first() {
            None => Err(StorageError::new(
                B2_STORAGE_NAME,
                StorageErrorKind::NotFound,
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("no file named {remote}"),
                ),
            )),
            Some((VersionAction::Hide, _)) => Ok(()),
            Some(_) => {
                auth!(self.b2_hide_file(bucket_id, remote)).await?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use http::StatusCode;
    use http_body_util::BodyExt as _;
    use hyperdriver::Body;
    use hyperdriver::service::SharedService;
    use serde_json::{Value, json};
    use storage_driver::{Driver as _, StorageErrorKind};

    use crate::B2ApplicationKey;
    use crate::application::B2Authorization;

    use super::*;

    const AUTHORIZATION: &str = r#"{"accountId":"b2_account_id","authorizationToken":"b2_authorization_token","apiInfo":{"storageApi":{"apiUrl":"https://api.backblazeb2.test","downloadUrl":"https://f999.backblazeb2.test","recommendedPartSize":100000000}}}"#;

    /// A version in the mock bucket. Folders have no ID.
    #[derive(Debug, Clone)]
    struct Entry {
        name: String,
        id: Option<String>,
        action: &'static str,
        /// Later uploads have higher numbers, so the newest version has the highest.
        seq: u64,
    }

    /// A stateful mock of the B2 bucket `b`, which holds every version of every file.
    #[derive(Default)]
    struct Mock {
        entries: Vec<Entry>,
        seq: u64,
        requests: Vec<(String, Value)>,
        /// The token expires on the nth request (counted from 1) to this path.
        expire: Option<(&'static str, usize)>,
        expired: bool,
        /// Deleting these IDs fails with a bad request.
        fail: Vec<String>,
        /// These IDs are deleted after the next listing, as if by another client.
        vanish: Vec<String>,
        /// The number of versions returned by one listing.
        page_size: usize,
    }

    impl Mock {
        fn new() -> Arc<Mutex<Mock>> {
            Arc::new(Mutex::new(Mock {
                page_size: 2,
                ..Default::default()
            }))
        }

        fn add(&mut self, name: &str, action: &'static str) -> String {
            self.seq += 1;
            let id = format!("id-{}", self.seq);
            self.entries.push(Entry {
                name: name.into(),
                id: Some(id.clone()),
                action,
                seq: self.seq,
            });
            id
        }

        fn add_folder(&mut self, name: &str) {
            self.seq += 1;
            self.entries.push(Entry {
                name: name.into(),
                id: None,
                action: "folder",
                seq: self.seq,
            });
        }

        /// The entries in B2's order: by name, then newest first.
        fn sorted(&self) -> Vec<Entry> {
            let mut entries = self.entries.clone();
            entries.sort_by(|a, b| a.name.cmp(&b.name).then(b.seq.cmp(&a.seq)));
            entries
        }

        /// The newest upload or hide marker of `name`.
        fn current(&self, name: &str) -> Option<&Entry> {
            self.entries
                .iter()
                .filter(|e| e.name == name && matches!(e.action, "upload" | "hide"))
                .max_by_key(|e| e.seq)
        }

        /// The versions left, as `name action`, in B2's order.
        fn remaining(&self) -> Vec<String> {
            self.sorted()
                .iter()
                .map(|e| format!("{} {}", e.name, e.action))
                .collect()
        }

        fn requests_to(&self, path: &str) -> Vec<Value> {
            self.requests
                .iter()
                .filter(|(p, _)| p == path)
                .map(|(_, body)| body.clone())
                .collect()
        }

        fn respond(&mut self, path: &str, body: Value) -> (StatusCode, Value) {
            self.requests.push((path.to_owned(), body.clone()));

            if path == "b2_authorize_account" {
                self.expired = false;
                return (StatusCode::OK, serde_json::from_str(AUTHORIZATION).unwrap());
            }

            let count = self.requests_to(path).len();
            if self.expire == Some((path, count)) {
                self.expire = None;
                self.expired = true;
            }
            if self.expired {
                return error(StatusCode::UNAUTHORIZED, "expired_auth_token");
            }

            match path {
                "b2_list_buckets" => (
                    StatusCode::OK,
                    json!({"buckets": [{"bucketId": "b", "bucketName": "b", "bucketType": "allPrivate"}]}),
                ),
                "b2_list_file_versions" => self.list_versions(&body),
                "b2_list_file_names" => self.list_names(&body),
                "b2_delete_file_version" => self.delete_version(&body),
                "b2_hide_file" => self.hide(&body),
                _ => error(StatusCode::BAD_REQUEST, "bad_request"),
            }
        }

        fn list_versions(&mut self, body: &Value) -> (StatusCode, Value) {
            let prefix = body["prefix"].as_str().unwrap();
            let start_name = body["startFileName"].as_str().unwrap();
            let start_id = body["startFileId"].as_str();

            let sorted = self.sorted();
            let from = sorted
                .iter()
                .position(|e| match start_id {
                    Some(id) => e.name == start_name && e.id.as_deref() == Some(id),
                    None => e.name.as_str() >= start_name,
                })
                .unwrap_or(sorted.len());
            let matching: Vec<&Entry> = sorted[from..]
                .iter()
                .filter(|e| e.name.starts_with(prefix))
                .collect();

            let page = &matching[..matching.len().min(self.page_size)];
            let next = matching.get(self.page_size);
            let response = json!({
                "files": page.iter().map(|e| file_json(e)).collect::<Vec<_>>(),
                "nextFileName": next.map(|e| e.name.clone()),
                "nextFileId": next.and_then(|e| e.id.clone()),
            });

            let vanish = std::mem::take(&mut self.vanish);
            self.entries
                .retain(|e| !e.id.as_ref().is_some_and(|id| vanish.contains(id)));

            (StatusCode::OK, response)
        }

        fn list_names(&self, body: &Value) -> (StatusCode, Value) {
            let prefix = body["prefix"].as_str().unwrap_or("");
            let delimiter = body["delimiter"].as_str();

            let mut names: Vec<&str> = self.entries.iter().map(|e| e.name.as_str()).collect();
            names.sort_unstable();
            names.dedup();

            let mut files = Vec::new();
            let mut folders: Vec<String> = Vec::new();
            for name in names.into_iter().filter(|n| n.starts_with(prefix)) {
                let Some(current) = self.current(name) else {
                    continue;
                };
                if current.action == "hide" {
                    continue;
                }

                let rest = &name[prefix.len()..];
                match delimiter.and_then(|d| rest.find(d).map(|i| (i, d.len()))) {
                    Some((i, d)) => {
                        let folder = name[..prefix.len() + i + d].to_owned();
                        if !folders.contains(&folder) {
                            files.push(json!({
                                "accountId": "b2_account_id",
                                "action": "folder",
                                "bucketId": "b",
                                "contentLength": 0,
                                "contentType": null,
                                "fileId": null,
                                "fileName": folder,
                                "uploadTimestamp": 0,
                            }));
                            folders.push(folder);
                        }
                    }
                    None => files.push(file_json(current)),
                }
            }

            (
                StatusCode::OK,
                json!({"files": files, "nextFileName": null}),
            )
        }

        fn delete_version(&mut self, body: &Value) -> (StatusCode, Value) {
            let name = body["fileName"].as_str().unwrap();
            let id = body["fileId"].as_str().unwrap();

            if self.fail.iter().any(|f| f == id) {
                return error(StatusCode::BAD_REQUEST, "bad_request");
            }

            let before = self.entries.len();
            self.entries
                .retain(|e| !(e.name == name && e.id.as_deref() == Some(id)));
            if self.entries.len() == before {
                return error(StatusCode::BAD_REQUEST, "file_not_present");
            }

            (StatusCode::OK, json!({"fileId": id, "fileName": name}))
        }

        fn hide(&mut self, body: &Value) -> (StatusCode, Value) {
            let name = body["fileName"].as_str().unwrap();
            if self.current(name).is_none() {
                return error(StatusCode::NOT_FOUND, "not_found");
            }

            let id = self.add(name, "hide");
            let marker = self.entries.last().unwrap().clone();
            let mut response = file_json(&marker);
            response["fileId"] = json!(id);
            (StatusCode::OK, response)
        }
    }

    fn error(status: StatusCode, code: &str) -> (StatusCode, Value) {
        (
            status,
            json!({"status": status.as_u16(), "code": code, "message": code}),
        )
    }

    fn file_json(entry: &Entry) -> Value {
        let content_type = match entry.action {
            "hide" => json!("application/x-bz-hide-marker"),
            _ => json!("b2/x-auto"),
        };
        json!({
            "accountId": "b2_account_id",
            "action": entry.action,
            "bucketId": "b",
            "contentLength": 0,
            "contentType": content_type,
            "fileId": entry.id,
            "fileName": entry.name,
            "uploadTimestamp": entry.seq,
        })
    }

    async fn handle(
        mock: Arc<Mutex<Mock>>,
        req: http::Request<Body>,
    ) -> Result<http::Response<Body>, hyperdriver::client::Error> {
        let path = req.uri().path().rsplit('/').next().unwrap().to_owned();
        let bytes = req.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };

        let (status, response) = mock.lock().unwrap().respond(&path, body);
        Ok(http::Response::builder()
            .status(status)
            .body(Body::from(response.to_string()))
            .unwrap())
    }

    fn new_client(mock: &Arc<Mutex<Mock>>) -> B2Client {
        let mock = mock.clone();
        let service = tower::service_fn(move |req: http::Request<Body>| handle(mock.clone(), req));
        B2Client::from_client_and_authorization(
            SharedService::new(service),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        )
    }

    fn upload(mock: &Arc<Mutex<Mock>>, name: &str) -> String {
        mock.lock().unwrap().add(name, "upload")
    }

    #[tokio::test(start_paused = true)]
    async fn overwritten_file_is_deleted_completely() {
        let mock = Mock::new();
        upload(&mock, "foo");
        upload(&mock, "foo");

        new_client(&mock).delete("b", "foo".into()).await.unwrap();

        assert!(mock.lock().unwrap().remaining().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn delete_stops_at_the_end_of_the_name() {
        let mock = Mock::new();
        upload(&mock, "foo");
        {
            let mut mock = mock.lock().unwrap();
            mock.add_folder("foo/");
            mock.add("foo/bar", "upload");
            mock.add("foobar", "upload");
        }

        new_client(&mock).delete("b", "foo".into()).await.unwrap();

        let mock = mock.lock().unwrap();
        assert_eq!(
            mock.remaining(),
            ["foo/ folder", "foo/bar upload", "foobar upload"]
        );
        // The first page holds `foo` and the folder, and the listing stops there.
        assert_eq!(mock.requests_to("b2_list_file_versions").len(), 1);
    }

    /// Some tools upload an empty `foo/` to stand for a folder. It isn't a version of `foo`.
    #[tokio::test(start_paused = true)]
    async fn folder_marker_is_another_file() {
        let mock = Mock::new();
        upload(&mock, "foo/");

        let client = new_client(&mock);
        let error = client.delete("b", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
        let error = client.hide_file("b", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);

        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foo/ upload"]);
        assert!(mock.requests_to("b2_delete_file_version").is_empty());
        assert!(mock.requests_to("b2_hide_file").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn versions_across_pages_are_all_deleted() {
        let mock = Mock::new();
        for _ in 0..3 {
            upload(&mock, "foo");
        }
        mock.lock().unwrap().add("foo/bar", "upload");

        new_client(&mock).delete("b", "foo".into()).await.unwrap();

        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foo/bar upload"]);
        assert_eq!(mock.requests_to("b2_list_file_versions").len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn unfinished_upload_is_left_alone() {
        let mock = Mock::new();
        upload(&mock, "foo");
        mock.lock().unwrap().add("foo", "start");

        new_client(&mock).delete("b", "foo".into()).await.unwrap();

        assert_eq!(mock.lock().unwrap().remaining(), ["foo start"]);
    }

    #[tokio::test(start_paused = true)]
    async fn failed_delete_keeps_the_newest_version() {
        let mock = Mock::new();
        let oldest = upload(&mock, "foo");
        upload(&mock, "foo");
        let newest = upload(&mock, "foo");
        mock.lock().unwrap().fail.push(oldest.clone());

        new_client(&mock)
            .delete("b", "foo".into())
            .await
            .unwrap_err();

        let remaining: Vec<String> = mock
            .lock()
            .unwrap()
            .entries
            .iter()
            .filter_map(|e| e.id.clone())
            .collect();
        assert!(remaining.contains(&newest));
        assert!(remaining.contains(&oldest));
    }

    #[tokio::test(start_paused = true)]
    async fn version_deleted_by_another_client_counts_as_deleted() {
        let mock = Mock::new();
        let oldest = upload(&mock, "foo");
        upload(&mock, "foo");
        mock.lock().unwrap().vanish.push(oldest);

        new_client(&mock).delete("b", "foo".into()).await.unwrap();

        assert!(mock.lock().unwrap().remaining().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_a_missing_file_is_not_found() {
        let mock = Mock::new();
        upload(&mock, "foobar");

        let error = new_client(&mock)
            .delete("b", "foo".into())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);

        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foobar upload"]);
        assert!(mock.requests_to("b2_delete_file_version").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_token_is_refreshed_part_way() {
        // The second page of the listing, and then the second delete, each find the
        // token expired.
        for expire in [("b2_list_file_versions", 2), ("b2_delete_file_version", 2)] {
            let mock = Mock::new();
            for _ in 0..3 {
                upload(&mock, "foo");
            }
            mock.lock().unwrap().expire = Some(expire);

            new_client(&mock).delete("b", "foo".into()).await.unwrap();

            let mock = mock.lock().unwrap();
            assert!(mock.remaining().is_empty(), "expired at {expire:?}");
            assert!(!mock.requests_to("b2_authorize_account").is_empty());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn hide_keeps_old_versions_and_hides_the_file() {
        let mock = Mock::new();
        upload(&mock, "foo");
        upload(&mock, "foo");
        upload(&mock, "bar");

        let b2 = new_client(&mock);
        b2.hide_file("b", "foo".into()).await.unwrap();

        assert_eq!(b2.list("b", None).await.unwrap(), ["bar"],);
        assert_eq!(
            b2.metadata("b", "foo".into()).await.unwrap_err().kind(),
            StorageErrorKind::NotFound
        );

        let mock = mock.lock().unwrap();
        assert_eq!(
            mock.remaining(),
            ["bar upload", "foo hide", "foo upload", "foo upload"]
        );
        assert_eq!(
            mock.requests_to("b2_hide_file"),
            [json!({"bucketId": "b", "fileName": "foo"})]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn hiding_a_hidden_file_is_ok() {
        let mock = Mock::new();
        upload(&mock, "foo");

        let b2 = new_client(&mock);
        b2.hide_file("b", "foo".into()).await.unwrap();
        b2.hide_file("b", "foo".into()).await.unwrap();

        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foo hide", "foo upload"]);
        assert_eq!(mock.requests_to("b2_hide_file").len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn hiding_a_missing_file_is_not_found() {
        let mock = Mock::new();
        upload(&mock, "foobar");

        let error = new_client(&mock)
            .hide_file("b", "foo".into())
            .await
            .unwrap_err();

        assert_eq!(error.kind(), StorageErrorKind::NotFound);
        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foobar upload"]);
        assert!(mock.requests_to("b2_hide_file").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_a_hidden_file_is_not_found() {
        let mock = Mock::new();
        upload(&mock, "foo");
        upload(&mock, "foo");

        let b2 = new_client(&mock);
        b2.hide_file("b", "foo".into()).await.unwrap();

        let error = b2.delete("b", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);

        let mock = mock.lock().unwrap();
        assert_eq!(mock.remaining(), ["foo hide", "foo upload", "foo upload"]);
        assert!(mock.requests_to("b2_delete_file_version").is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn deleting_a_file_uploaded_again_after_hide_removes_its_history() {
        let mock = Mock::new();
        upload(&mock, "foo");
        let b2 = new_client(&mock);
        b2.hide_file("b", "foo".into()).await.unwrap();
        upload(&mock, "foo");

        b2.delete("b", "foo".into()).await.unwrap();

        assert!(mock.lock().unwrap().remaining().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn delete_all_versions_removes_a_hidden_file() {
        let mock = Mock::new();
        upload(&mock, "foo");
        upload(&mock, "bar");

        let b2 = new_client(&mock);
        b2.hide_file("b", "foo".into()).await.unwrap();
        b2.delete_all_versions("b", "foo".into()).await.unwrap();
        assert_eq!(mock.lock().unwrap().remaining(), ["bar upload"]);

        let error = b2.delete_all_versions("b", "foo".into()).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
    }
}

mod mime {

    use std::fmt;
    use std::str::FromStr;

    use serde::{de, ser};
    use thiserror::Error;

    #[derive(Debug, Clone, Error)]
    #[error("Invalid MIME type: {0}")]
    pub struct Invalid(String);

    #[derive(Debug, Clone)]
    pub enum BzMime {
        Auto,
        Hide,
        Mime(mime::Mime),
        Custom(String),
    }

    impl fmt::Display for BzMime {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                BzMime::Auto => write!(f, "b2/x-auto"),
                BzMime::Hide => write!(f, "application/x-bz-hide-marker"),
                BzMime::Mime(mime) => write!(f, "{mime}"),
                BzMime::Custom(s) => write!(f, "{s}"),
            }
        }
    }

    impl FromStr for BzMime {
        type Err = Invalid;

        fn from_str(s: &str) -> Result<Self, Self::Err> {
            if let Ok(mime) = mime::Mime::from_str(s) {
                return Ok(BzMime::Mime(mime));
            }

            match s {
                "application/x-bz-hide-marker" => return Ok(BzMime::Hide),
                "b2/x-auto" => return Ok(BzMime::Auto),
                _ => {
                    if s.contains('/') {
                        return Ok(BzMime::Custom(s.into()));
                    }
                }
            }

            Err(Invalid(s.into()))
        }
    }

    impl ser::Serialize for BzMime {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            serializer.serialize_str(&self.to_string())
        }
    }

    impl<'de> de::Deserialize<'de> for BzMime {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct Visitor;

            #[allow(clippy::needless_lifetimes)]
            impl<'de> de::Visitor<'de> for Visitor {
                type Value = BzMime;

                fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                    formatter.write_str("a sha1 hex digest")
                }

                fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
                where
                    E: de::Error,
                {
                    BzMime::from_str(v).map_err(|e| de::Error::custom(e))
                }
            }

            deserializer.deserialize_str(Visitor)
        }
    }
}
