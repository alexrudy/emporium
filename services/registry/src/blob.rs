//! Blob operations for the registry

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderName, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::Deserialize;
use uuid::Uuid;

use crate::Repository;
use crate::api::RegistryState;
use crate::error::{RegistryError, RegistryResult};
use crate::storage::RegistryStorage;
use crate::upload::Uploads;

const DOCKER_CONTENT_DIGEST: HeaderName = HeaderName::from_static("docker-content-digest");
const DOCKER_UPLOAD_UUID: HeaderName = HeaderName::from_static("docker-upload-uuid");

/// Router for blob operations
pub fn router() -> Router<RegistryState> {
    Router::new()
        .route(
            "/v2/{name}/blobs/{digest}",
            get(get_blob).head(head_blob).delete(delete_blob),
        )
        .route(
            "/v2/{org}/{name}/blobs/{digest}",
            get(get_blob).head(head_blob).delete(delete_blob),
        )
        .route("/v2/{name}/blobs/uploads/", post(start_blob_upload))
        .route("/v2/{org}/{name}/blobs/uploads/", post(start_blob_upload))
        .route(
            "/v2/{name}/blobs/uploads/{uuid}",
            get(get_blob_upload)
                .patch(patch_blob_upload)
                .put(complete_blob_upload)
                .delete(cancel_blob_upload),
        )
        .route(
            "/v2/{org}/{name}/blobs/uploads/{uuid}",
            get(get_blob_upload)
                .patch(patch_blob_upload)
                .put(complete_blob_upload)
                .delete(cancel_blob_upload),
        )
}

#[derive(Debug, Deserialize)]
struct BlobPath {
    #[serde(flatten)]
    repo: Repository,
    digest: String,
}

/// Get a blob
async fn get_blob(
    State(storage): State<RegistryStorage>,
    Path(BlobPath { repo, digest }): Path<BlobPath>,
) -> RegistryResult<Response> {
    repo.validate()?;
    validate_digest(&digest)?;

    let data = storage.get_blob(&digest).await?;

    Ok((
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/octet-stream")],
        data,
    )
        .into_response())
}

/// Check if a blob exists
async fn head_blob(
    State(storage): State<RegistryStorage>,
    Path(BlobPath { repo, digest }): Path<BlobPath>,
) -> RegistryResult<Response> {
    repo.validate()?;
    validate_digest(&digest)?;

    let Some(size) = storage.blob_size(&digest).await? else {
        return Err(RegistryError::BlobNotFound(digest));
    };

    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_string()),
            // Docker fails a push if a blob which already exists has no length.
            (header::CONTENT_LENGTH, size.to_string()),
            (DOCKER_CONTENT_DIGEST, digest),
        ],
    )
        .into_response())
}

/// Delete a blob
async fn delete_blob(
    State(storage): State<RegistryStorage>,
    Path(BlobPath { repo, digest }): Path<BlobPath>,
) -> RegistryResult<StatusCode> {
    repo.validate()?;
    validate_digest(&digest)?;

    storage.delete_blob(&digest).await?;
    Ok(StatusCode::ACCEPTED)
}

/// Start a blob upload session
async fn start_blob_upload(
    State(uploads): State<Uploads>,
    Path(repo): Path<Repository>,
) -> RegistryResult<Response> {
    let fullname = repo.validate()?;
    let id = uploads.start(fullname.clone())?;
    Ok(upload_progress(StatusCode::ACCEPTED, &fullname, id, 0))
}

#[derive(Debug, Deserialize)]
struct BlobUploadPath {
    #[serde(flatten)]
    repo: Repository,
    uuid: Uuid,
}

/// Add a chunk to a blob upload
async fn patch_blob_upload(
    State(uploads): State<Uploads>,
    Path(BlobUploadPath { repo, uuid }): Path<BlobUploadPath>,
    headers: HeaderMap,
    body: Body,
) -> RegistryResult<Response> {
    let fullname = repo.validate()?;
    let upload = uploads.get(&fullname, uuid)?;
    let mut upload = upload.lock().await;

    check_chunk_start(&headers, upload.size())?;
    upload.append(body).await?;

    Ok(upload_progress(
        StatusCode::ACCEPTED,
        &fullname,
        uuid,
        upload.size(),
    ))
}

/// Report how much of a blob upload has been received
async fn get_blob_upload(
    State(uploads): State<Uploads>,
    Path(BlobUploadPath { repo, uuid }): Path<BlobUploadPath>,
) -> RegistryResult<Response> {
    let fullname = repo.validate()?;
    let upload = uploads.get(&fullname, uuid)?;
    let size = upload.lock().await.size();
    Ok(upload_progress(
        StatusCode::NO_CONTENT,
        &fullname,
        uuid,
        size,
    ))
}

#[derive(Debug, Deserialize)]
struct CompleteQuery {
    digest: Option<String>,
}

/// Complete a blob upload, with the last (or only) chunk in the body if there is one
async fn complete_blob_upload(
    State(storage): State<RegistryStorage>,
    State(uploads): State<Uploads>,
    Path(BlobUploadPath { repo, uuid }): Path<BlobUploadPath>,
    Query(CompleteQuery { digest }): Query<CompleteQuery>,
    headers: HeaderMap,
    body: Body,
) -> RegistryResult<Response> {
    let fullname = repo.validate()?;
    let digest =
        digest.ok_or_else(|| RegistryError::BlobUploadInvalid("missing digest".to_string()))?;
    validate_digest(&digest)?;

    let upload = uploads.remove(&fullname, uuid)?;
    let mut upload = upload.lock().await;

    check_chunk_start(&headers, upload.size())?;
    upload.append(body).await?;
    storage
        .put_blob(&digest, upload.finish(&digest).await?)
        .await?;

    let location = format!("/v2/{}/blobs/{}", fullname, digest);

    Ok((
        StatusCode::CREATED,
        [
            (header::LOCATION, location),
            (header::CONTENT_LENGTH, "0".to_string()),
            (DOCKER_CONTENT_DIGEST, digest),
        ],
    )
        .into_response())
}

/// Cancel a blob upload
async fn cancel_blob_upload(
    State(uploads): State<Uploads>,
    Path(BlobUploadPath { repo, uuid }): Path<BlobUploadPath>,
) -> RegistryResult<StatusCode> {
    uploads.remove(&repo.validate()?, uuid)?;
    Ok(StatusCode::NO_CONTENT)
}

/// The response which tells a client where to send the next chunk, and what has arrived
fn upload_progress(status: StatusCode, repository: &str, id: Uuid, size: u64) -> Response {
    (
        status,
        [
            (
                header::LOCATION,
                format!("/v2/{repository}/blobs/uploads/{id}"),
            ),
            // The end is inclusive, so an empty upload looks like one of a single byte.
            (header::RANGE, format!("0-{}", size.saturating_sub(1))),
            (DOCKER_UPLOAD_UUID, id.to_string()),
        ],
    )
        .into_response()
}

/// Check that a chunk which says where it starts follows on from what has arrived.
///
/// `Content-Range` is `<start>-<end>` here, without the unit HTTP normally requires.
fn check_chunk_start(headers: &HeaderMap, size: u64) -> RegistryResult<()> {
    let Some(range) = headers.get(header::CONTENT_RANGE) else {
        return Ok(());
    };
    let start = range
        .to_str()
        .ok()
        .and_then(|range| range.split_once('-'))
        .and_then(|(start, _)| start.parse::<u64>().ok());

    if start == Some(size) {
        Ok(())
    } else {
        Err(RegistryError::RangeNotSatisfiable)
    }
}

/// Validate digest format
fn validate_digest(digest: &str) -> RegistryResult<()> {
    if !digest.contains(':') {
        return Err(RegistryError::InvalidDigest(digest.to_string()));
    }

    let parts: Vec<&str> = digest.splitn(2, ':').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(RegistryError::InvalidDigest(digest.to_string()));
    }

    Ok(())
}
