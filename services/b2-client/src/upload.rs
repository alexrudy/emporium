use std::io;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use camino::Utf8PathBuf;
use storage_driver::Reader;
use tokio::io::AsyncBufReadExt;
use tokio::task::{JoinError, JoinSet};

use api_client::Secret;
use api_client::timeout::RequestTimeout;
use camino::Utf8Path;
use http::Uri;
use hyperdriver::Body;
use percent_encoding::utf8_percent_encode;
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use tracing::Instrument;

use crate::application::B2Authorization;
use crate::client::auth;
use crate::file::FileID;
use crate::file::{BzMime, FileInfo};
use crate::retry::{backoff, is_retryable_upload};
use crate::{B2Client, B2RequestError, bucket::BucketID, errors::B2ResponseExt};

/// The part number and digest of each uploaded part.
type PartUploads = JoinSet<Result<(usize, [u8; 20]), B2RequestError>>;

fn part_result(
    result: Result<Result<(usize, [u8; 20]), B2RequestError>, JoinError>,
) -> Result<(usize, [u8; 20]), B2RequestError> {
    // Part uploads are only aborted once their results are no longer wanted.
    result.unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GetUploadUrlBody {
    bucket_id: BucketID,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StartLargeFileBody {
    bucket_id: BucketID,
    file_name: Utf8PathBuf,
    content_type: BzMime,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GetUploadPartUrlBody {
    file_id: FileID,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BucketUploadInfo {
    #[serde(with = "api_client::uri::serde")]
    upload_url: Uri,
    authorization_token: Secret,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Action {
    Start,
    Upload,
    Hide,
    Folder,
}

#[derive(Debug, Clone, Deserialize)]
struct UploadFileResponse {
    action: Action,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FinishLargeFileBody {
    file_id: FileID,
    /// Lowercase hex SHA1 digests, in part order.
    part_sha1_array: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CancelLargeFileBody {
    file_id: FileID,
}

/// Read up to `limit` bytes, fewer only at the end of the data.
///
/// The data is appended to `part`, which grows as data arrives, so that reading
/// a small file doesn't allocate a whole part.
async fn read_part(reader: &mut Reader<'_>, limit: usize, mut part: Vec<u8>) -> io::Result<Bytes> {
    while part.len() < limit {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }

        let length = chunk.len().min(limit - part.len());
        if part.capacity() - part.len() < length {
            let grown = (part.capacity() * 2).clamp(part.len() + length, limit);
            part.reserve_exact(grown - part.len());
        }
        part.extend_from_slice(&chunk[..length]);
        reader.consume(length);
    }

    Ok(part.into())
}

/// The SHA1 digest of `data`, computed on a blocking thread.
async fn sha1_digest(data: Bytes) -> [u8; 20] {
    tokio::task::spawn_blocking(move || sha1::Sha1::digest(&data).into())
        .in_current_span()
        .await
        .expect("blocking thread")
}

/// The slowest rate, in bytes per second, at which an upload body is expected to
/// be sent: 128 KiB per second, about 1 Mbit/s.
///
/// An upload's timeout is the client's timeout plus the time its body takes at
/// this rate. A slow connection which keeps sending still finishes, and a stalled
/// one still fails.
const UPLOAD_MIN_RATE: u64 = 128 * 1024;

/// The timeout for an upload of `content_length` bytes, from the client's timeout.
fn upload_timeout(client_timeout: Duration, content_length: usize) -> RequestTimeout {
    let bytes = u64::try_from(content_length).unwrap_or(u64::MAX);
    let transfer = Duration::from_secs(bytes.div_ceil(UPLOAD_MIN_RATE));
    RequestTimeout(client_timeout.saturating_add(transfer))
}

/// Upload state for a single upload request.
///
/// B2 uploads are a multi-step process, this struct tracks the URL and authorization
/// token which should be used for a single upload.
#[derive(Debug)]
pub struct B2Uploader {
    client: api_client::ApiClient<B2Authorization>,
    info: BucketUploadInfo,
}

impl B2Uploader {
    pub(crate) async fn b2_upload_file(
        &self,
        file: Body,
        filename: &Utf8Path,
        content_type: Option<mime::Mime>,
        content_length: usize,
        content_sha: &[u8],
    ) -> Result<(), B2RequestError> {
        let encoded_name =
            utf8_percent_encode(filename.as_str(), percent_encoding::NON_ALPHANUMERIC);

        tracing::trace!("sending upload post request");
        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri(self.info.upload_url.clone())
            .header(
                http::header::AUTHORIZATION,
                self.info.authorization_token.to_header().unwrap(),
            )
            .header("X-Bz-File-Name", encoded_name.to_string())
            .header(
                http::header::CONTENT_TYPE,
                content_type
                    .as_ref()
                    .map(|m| m.as_ref())
                    .unwrap_or_else(|| "b2/x-auto"),
            )
            .header(http::header::CONTENT_LENGTH, content_length)
            .header("X-Bz-Content-Sha1", hex::encode(content_sha))
            .extension(upload_timeout(self.client.get_timeout(), content_length))
            .body(file)
            .expect("Failed to build upload request");

        let response = self.client.execute(request).await?;

        let info: UploadFileResponse = response.deserialize().await?;

        assert!(
            matches!(info.action, Action::Upload),
            "Unexpected action returned: {info:?}"
        );

        Ok(())
    }

    pub(crate) async fn b2_upload_part<P>(
        &self,
        part: P,
        part_number: usize,
        content_length: usize,
        content_sha: &[u8],
    ) -> Result<(), B2RequestError>
    where
        P: Into<Body>,
    {
        tracing::trace!("sending upload_part post request");

        let request = http::Request::builder()
            .method(http::Method::POST)
            .uri(self.info.upload_url.clone())
            .header(
                http::header::AUTHORIZATION,
                self.info.authorization_token.to_header().unwrap(),
            )
            .header(http::header::CONTENT_LENGTH, content_length)
            .header("X-Bz-Part-Number", part_number)
            .header("X-Bz-Content-Sha1", hex::encode(content_sha))
            .extension(upload_timeout(self.client.get_timeout(), content_length))
            .body(part.into())
            .expect("Failed to build upload request");

        self.client.execute(request).await?.handle_errors().await?;

        Ok(())
    }
}

impl B2Client {
    #[tracing::instrument(level = "trace", skip(self))]
    async fn b2_get_upload_url(&self, bucket: BucketID) -> Result<B2Uploader, B2RequestError> {
        tracing::trace!("requesting uploader");

        let body = GetUploadUrlBody { bucket_id: bucket };

        let resp = self
            .execute(self.authorization().post("b2_get_upload_url", &body))
            .await?;

        let info: BucketUploadInfo = resp.deserialize().await?;
        Ok(B2Uploader {
            client: self.client.clone(),
            info,
        })
    }

    #[tracing::instrument(level = "trace", skip_all, fields(file=%file))]
    pub(crate) async fn b2_get_upload_part_url(
        &self,
        file: FileID,
    ) -> Result<B2Uploader, B2RequestError> {
        tracing::trace!("requesting part uploader");

        let body = GetUploadPartUrlBody { file_id: file };

        let resp = self
            .execute(self.authorization().post("b2_get_upload_part_url", &body))
            .await?;

        let info: BucketUploadInfo = resp.deserialize().await?;
        Ok(B2Uploader {
            client: self.client.clone(),
            info,
        })
    }

    #[tracing::instrument(level = "trace", skip(self))]
    async fn b2_start_large_file(
        &self,
        bucket: BucketID,
        filename: &Utf8Path,
        mime: Option<mime::Mime>,
    ) -> Result<FileInfo, B2RequestError> {
        let body = StartLargeFileBody {
            bucket_id: bucket,
            file_name: filename.to_owned(),
            content_type: mime.map_or(BzMime::Auto, BzMime::Mime),
        };

        let resp = self
            .execute(self.authorization().post("b2_start_large_file", &body))
            .await?;

        let info: FileInfo = resp.deserialize().await?;

        Ok(info)
    }

    #[tracing::instrument(level = "trace", skip_all, fields(file=%info.id()))]
    async fn b2_finish_large_file(
        &self,
        info: &FileInfo,
        shas: &[[u8; 20]],
    ) -> Result<(), B2RequestError> {
        let body = FinishLargeFileBody {
            file_id: info.id().clone(),
            part_sha1_array: shas.iter().map(hex::encode).collect(),
        };

        let resp = self
            .execute(self.authorization().post("b2_finish_large_file", &body))
            .await?;

        let info: FileInfo = resp.deserialize().await?;
        tracing::debug!(file=?info.id(), "finished large file upload");

        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, fields(file=%info.id()))]
    async fn b2_cancel_large_file(&self, info: &FileInfo) -> Result<(), B2RequestError> {
        let body = CancelLargeFileBody {
            file_id: info.id().clone(),
        };

        // The response only identifies the file. It isn't a whole `FileInfo`.
        self.execute(self.authorization().post("b2_cancel_large_file", &body))
            .await?
            .handle_errors()
            .await?;
        tracing::debug!(file=?info.id(), "cancelled large file upload");

        Ok(())
    }

    #[tracing::instrument(level = "debug", "part", skip_all, fields(part=%number))]
    async fn upload_part_inner(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        part: Bytes,
        number: usize,
        info: &FileInfo,
        uploads: &mut PartUploads,
    ) -> Result<(), B2RequestError> {
        tracing::trace!("Preparing upload");
        let file_id = info.id().clone();
        let mut uploader = auth!(self.b2_get_upload_part_url(file_id.clone())).await?;
        let client = self.clone();
        tracing::trace!("Spawning upload");
        uploads.spawn(
            async move {
                // Hold the permit until this part is finished. Locals are dropped
                // in reverse order, so the data is freed before the permit.
                let _permit = permit;
                let part = part;

                tracing::trace!("digesting");
                let digest = sha1_digest(part.clone()).await;

                let mut backoff = backoff();
                loop {
                    tracing::trace!("uploading part");
                    let body = hyperdriver::Body::from(part.clone());
                    match uploader
                        .b2_upload_part(body, number, part.len(), &digest)
                        .await
                    {
                        Ok(()) => return Ok::<_, B2RequestError>((number, digest)),
                        Err(error) => {
                            let wait = is_retryable_upload(&backoff, &error)
                                .then(|| backoff.next_delay(None))
                                .flatten();
                            let Some(wait) = wait else {
                                return Err(error);
                            };
                            tracing::debug!(%error, "retrying part upload");
                            tokio::time::sleep(wait).await;
                            uploader =
                                auth!(client.b2_get_upload_part_url(file_id.clone())).await?;
                        }
                    };
                }
            }
            .in_current_span(),
        );
        Ok(())
    }

    async fn upload_multipart_inner(
        &self,
        mut buffered: Bytes,
        file: &mut Reader<'_>,
        part_size: usize,
        info: &FileInfo,
        uploads: &mut PartUploads,
    ) -> Result<(), B2RequestError> {
        // A part is only read once it has a permit, which bounds the memory used
        // to one part for each concurrent upload.
        let semaphore = Arc::new(tokio::sync::Semaphore::new(self.uploads.concurrency));
        let mut permit = semaphore.clone().acquire_owned().await.unwrap();
        let mut part = buffered.split_to(part_size);
        let mut number = 1;
        let mut digests = Vec::new();

        loop {
            self.upload_part_inner(permit, part, number, info, uploads)
                .await?;
            permit = semaphore.clone().acquire_owned().await.unwrap();

            // Stop reading the file as soon as any part has failed.
            while let Some(result) = uploads.try_join_next() {
                digests.push(part_result(result)?);
            }

            // Send what has already been read before reading any more.
            part = if buffered.len() >= part_size {
                buffered.split_to(part_size)
            } else {
                let mut start = Vec::with_capacity(part_size);
                start.extend_from_slice(&std::mem::take(&mut buffered));
                read_part(file, part_size, start).await?
            };
            if part.is_empty() {
                break;
            }
            number += 1;
        }

        tracing::trace!("Waiting for uploads to complete");
        while let Some(result) = uploads.join_next().await {
            digests.push(part_result(result)?);
        }
        tracing::debug!("Uploaded {} parts", digests.len());

        // Parts finish in any order, but B2 wants their digests in part order.
        digests.sort_unstable_by_key(|(number, _)| *number);
        let shas: Vec<[u8; 20]> = digests.iter().map(|(_, digest)| *digest).collect();

        auth!(self.b2_finish_large_file(info, &shas)).await?;

        Ok(())
    }

    /// Upload everything left in `file`, holding only a few parts of it in memory.
    ///
    /// Data up to the large file threshold is uploaded directly, and anything
    /// longer as a B2 large file. The reader can only be consumed once, so each request
    /// refreshes an expired or bad authorization itself, and callers must not repeat
    /// the whole upload.
    #[tracing::instrument(level = "debug", skip_all, fields(%bucket, remote=%filename.file_name().unwrap()))]
    pub(crate) async fn upload_reader(
        &self,
        bucket: BucketID,
        file: &mut Reader<'_>,
        filename: &Utf8Path,
        content_type: Option<mime::Mime>,
    ) -> Result<(), B2RequestError> {
        let part_size = self.authorization().recommended_part_size();
        // B2 rejects a large file with only one part, so the threshold can't be
        // smaller than a part.
        let threshold = self
            .uploads
            .large_file_threshold
            .min(crate::B2_MAX_SINGLE_UPLOAD)
            .max(part_size);
        let first = read_part(file, threshold, Vec::new()).await?;

        if first.len() < threshold || file.fill_buf().await?.is_empty() {
            self.upload_bytes(bucket, first, filename, content_type)
                .await
        } else {
            self.upload_large_file(bucket, first, file, filename, content_type, part_size)
                .await
        }
    }

    /// Upload a file which is already in memory, as a single part.
    #[tracing::instrument(level = "debug", skip_all, fields(%bucket, remote=%filename.file_name().unwrap()))]
    pub(crate) async fn upload_bytes(
        &self,
        bucket: BucketID,
        data: Bytes,
        filename: &Utf8Path,
        content_type: Option<mime::Mime>,
    ) -> Result<(), B2RequestError> {
        let digest = sha1_digest(data.clone()).await;
        let mut uploader = auth!(self.b2_get_upload_url(bucket.clone())).await?;

        let mut backoff = backoff();
        loop {
            tracing::trace!("uploading");

            match uploader
                .b2_upload_file(
                    data.clone().into(),
                    filename,
                    content_type.clone(),
                    data.len(),
                    &digest,
                )
                .await
            {
                Ok(()) => return Ok(()),
                Err(error) => {
                    let wait = is_retryable_upload(&backoff, &error)
                        .then(|| backoff.next_delay(None))
                        .flatten();
                    let Some(wait) = wait else {
                        return Err(error);
                    };
                    tracing::debug!(%error, "retrying upload");
                    tokio::time::sleep(wait).await;
                    uploader = auth!(self.b2_get_upload_url(bucket.clone())).await?;
                }
            }
        }
    }

    /// Upload a large file using the B2 API
    async fn upload_large_file(
        &self,
        bucket: BucketID,
        first: Bytes,
        file: &mut Reader<'_>,
        filename: &Utf8Path,
        content_type: Option<mime::Mime>,
        part_size: usize,
    ) -> Result<(), B2RequestError> {
        tracing::trace!("Multi-part upload");

        let info =
            auth!(self.b2_start_large_file(bucket.clone(), filename, content_type.clone())).await?;

        tracing::debug!(file=?info.id(), "Starting Multi-part upload");

        // Dropping the set, including when this future is dropped, aborts the
        // uploads which are still running.
        let mut uploads = PartUploads::new();

        match self
            .upload_multipart_inner(first, file, part_size, &info, &mut uploads)
            .await
        {
            Ok(_) => {
                tracing::debug!(file=?info.id(), "Finished multi-part upload");
                Ok(())
            }
            Err(error) => {
                tracing::error!(file=?info.id(), "Error during multi-part upload: {error}");

                // Wait for the parts to stop before cancelling the file.
                uploads.shutdown().await;
                let _ = auth!(self.b2_cancel_large_file(&info)).await;

                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod timeout_tests;

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use hyperdriver::service::SharedService;

    use crate::B2ApplicationKey;
    use crate::application::B2Authorization;

    use super::*;

    /// Records when it is dropped, along with the upload which owned it.
    struct OnDrop(Arc<Mutex<Vec<String>>>);

    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.lock().unwrap().push("part 1 stopped".into());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn failed_part_stops_the_others_before_cancelling() {
        const FILE: &str = r#"{"accountId":"a","action":"start","bucketId":"b","contentLength":0,"contentType":"b2/x-auto","fileId":"f","fileName":"file","uploadTimestamp":1}"#;
        const UPLOAD_URL: &str =
            r#"{"uploadUrl":"https://upload.backblaze.test/upload","authorizationToken":"t"}"#;

        let events = Arc::new(Mutex::new(Vec::new()));
        let seen = events.clone();
        let service = tower::service_fn(move |req: http::Request<Body>| {
            let seen = seen.clone();
            async move {
                let path = req.uri().path().to_owned();
                let (status, body) = match path.as_str() {
                    "/upload" if req.headers()["X-Bz-Part-Number"] == "1" => {
                        // This upload never finishes by itself.
                        let _guard = OnDrop(seen);
                        std::future::pending::<()>().await;
                        unreachable!()
                    }
                    "/upload" => {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        (
                            400,
                            r#"{"status":400,"code":"bad_request","message":"bad part"}"#,
                        )
                    }
                    "/b2api/v4/b2_get_upload_part_url" => (200, UPLOAD_URL),
                    "/b2api/v4/b2_cancel_large_file" => {
                        seen.lock().unwrap().push("cancelled".into());
                        (200, FILE)
                    }
                    _ => (200, FILE),
                };
                Ok::<_, hyperdriver::client::Error>(
                    http::Response::builder()
                        .status(status)
                        .body(Body::from(body.to_owned()))
                        .unwrap(),
                )
            }
        });

        let mut authorization = B2Authorization::test();
        authorization.api_info.storage_api.recommended_part_size = 4;
        let client = B2Client::from_client_and_authorization(
            SharedService::new(service),
            authorization,
            B2ApplicationKey::test(),
        );

        let mut data: &[u8] = b"12345678";
        client
            .upload_reader("b".to_owned().into(), &mut data, "file".into(), None)
            .await
            .unwrap_err();

        assert_eq!(*events.lock().unwrap(), ["part 1 stopped", "cancelled"]);
    }

    #[tokio::test]
    async fn cancelling_accepts_the_documented_response() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_cancel_large_file",
            http::StatusCode::OK,
            http::HeaderMap::new(),
            br#"{"accountId":"a","bucketId":"b","fileId":"f","fileName":"file"}"#.to_vec(),
        );
        let client = B2Client::from_client_and_authorization(
            SharedService::new(mock),
            B2Authorization::test(),
            B2ApplicationKey::test(),
        );
        let info: FileInfo = serde_json::from_str(
            r#"{"accountId":"a","action":"start","bucketId":"b","contentLength":0,"contentType":"b2/x-auto","fileId":"f","fileName":"file","uploadTimestamp":1}"#,
        )
        .unwrap();

        client.b2_cancel_large_file(&info).await.unwrap();
    }

    /// Upload `data` with 4 byte parts and the given threshold, expiring the authorization token on the
    /// first request to each of the `expire` paths.
    ///
    /// Returns the requests made, and the JSON body of `b2_finish_large_file`.
    /// Part 1 is slow to finish, so the parts finish out of order.
    async fn upload(
        data: &[u8],
        threshold: usize,
        expire: &[&'static str],
    ) -> (Vec<String>, Option<serde_json::Value>) {
        const AUTHORIZATION: &str = r#"{"accountId":"a","authorizationToken":"t","apiInfo":{"storageApi":{"apiUrl":"https://api.backblazeb2.test","downloadUrl":"https://f999.backblazeb2.test","recommendedPartSize":4}}}"#;
        const FILE: &str = r#"{"accountId":"a","action":"start","bucketId":"b","contentLength":0,"contentType":"b2/x-auto","fileId":"f","fileName":"file","uploadTimestamp":1}"#;

        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let finish = Arc::new(Mutex::new(None));
        let finished = finish.clone();
        let expire = Arc::new(Mutex::new(expire.to_vec()));
        let service = tower::service_fn(move |req: http::Request<Body>| {
            let seen = seen.clone();
            let finished = finished.clone();
            let expire = expire.clone();
            async move {
                use http_body_util::BodyExt as _;

                let name = req.uri().path().rsplit('/').next().unwrap().to_owned();
                let part = req.headers().get("X-Bz-Part-Number").cloned();
                let body = req.into_body().collect().await.unwrap().to_bytes();
                let slow = part.as_ref().is_some_and(|part| part == "1");
                seen.lock().unwrap().push(match (name.as_str(), part) {
                    ("upload", Some(part)) => format!(
                        "part {}: {}",
                        part.to_str().unwrap(),
                        String::from_utf8_lossy(&body)
                    ),
                    ("upload", None) => format!("file: {}", String::from_utf8_lossy(&body)),
                    _ => name.clone(),
                });
                if name == "b2_finish_large_file" {
                    *finished.lock().unwrap() = Some(serde_json::from_slice(&body).unwrap());
                }
                if slow {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }

                let mut expire = expire.lock().unwrap();
                let (status, body) = if let Some(i) = expire.iter().position(|e| *e == name) {
                    expire.remove(i);
                    (
                        401,
                        r#"{"status":401,"code":"expired_auth_token","message":"expired"}"#,
                    )
                } else {
                    let body = match name.as_str() {
                        "b2_authorize_account" => AUTHORIZATION,
                        "b2_get_upload_url" | "b2_get_upload_part_url" => {
                            r#"{"uploadUrl":"https://upload.backblaze.test/upload","authorizationToken":"t"}"#
                        }
                        "upload" => r#"{"action":"upload"}"#,
                        _ => FILE,
                    };
                    (200, body)
                };

                Ok::<_, hyperdriver::client::Error>(
                    http::Response::builder()
                        .status(status)
                        .body(Body::from(body.to_owned()))
                        .unwrap(),
                )
            }
        });

        let mut authorization = B2Authorization::test();
        authorization.api_info.storage_api.recommended_part_size = 4;
        let client = B2Client::from_client_and_authorization(
            SharedService::new(service),
            authorization,
            B2ApplicationKey::test(),
        )
        .with_large_file_threshold(threshold);

        let mut data = data;
        client
            .upload_reader("b".to_owned().into(), &mut data, "file".into(), None)
            .await
            .unwrap();

        let mut requests = requests.lock().unwrap().clone();
        // Parts are uploaded concurrently, so only compare them in part order.
        let mut parts: Vec<_> = requests
            .iter()
            .filter(|r| r.starts_with("part "))
            .cloned()
            .collect();
        parts.sort();
        requests.retain(|r| !r.starts_with("part "));
        requests.extend(parts);
        let finish = finish.lock().unwrap().clone();
        (requests, finish)
    }

    #[tokio::test(start_paused = true)]
    async fn data_which_fits_in_one_part_is_uploaded_directly() {
        assert_eq!(upload(b"", 0, &[]).await.0, ["b2_get_upload_url", "file: "]);
        assert_eq!(
            upload(b"1234", 0, &[]).await.0,
            ["b2_get_upload_url", "file: 1234"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn longer_data_is_uploaded_in_parts() {
        let (requests, finish) = upload(b"123456789", 0, &[]).await;
        assert_eq!(
            requests,
            [
                "b2_start_large_file",
                "b2_get_upload_part_url",
                "b2_get_upload_part_url",
                "b2_get_upload_part_url",
                "b2_finish_large_file",
                "part 1: 1234",
                "part 2: 5678",
                "part 3: 9",
            ]
        );

        // Part 1 finished last, but its digest is still first. The expected digests
        // were computed with `printf 1234 | shasum -a 1`, and likewise for 5678 and 9.
        assert_eq!(
            finish,
            Some(serde_json::json!({
                "fileId": "f",
                "partSha1Array": [
                    "7110eda4d09e062aa5e4a390b0a572ac0d2c0220",
                    "2abd55e001c524cb2cf6300a89ca6366848a77d5",
                    "0ade7c2cf97f75d009975f4d720d1fa6c19f4897",
                ],
            }))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn threshold_delays_the_switch_to_parts() {
        assert_eq!(
            upload(b"123456", 6, &[]).await.0,
            ["b2_get_upload_url", "file: 123456"]
        );

        // Both a threshold within a part, and one covering several of them.
        for threshold in [6, 9] {
            let (requests, _) = upload(b"1234567890", threshold, &[]).await;
            let parts: Vec<_> = requests.iter().filter(|r| r.starts_with("part ")).collect();
            assert_eq!(parts, ["part 1: 1234", "part 2: 5678", "part 3: 90"]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn expired_authorization_is_refreshed_during_a_large_upload() {
        let (requests, _) = upload(
            b"12345",
            0,
            &[
                "b2_start_large_file",
                "b2_get_upload_part_url",
                "b2_finish_large_file",
            ],
        )
        .await;

        assert_eq!(
            requests,
            [
                "b2_start_large_file",
                "b2_authorize_account",
                "b2_start_large_file",
                "b2_get_upload_part_url",
                "b2_authorize_account",
                "b2_get_upload_part_url",
                "b2_get_upload_part_url",
                "b2_finish_large_file",
                "b2_authorize_account",
                "b2_finish_large_file",
                "part 1: 1234",
                "part 2: 5",
            ]
        );
    }
}
