use std::{fmt, sync::Arc};

use api_client::response::{Response, ResponseBodyExt as _, ResponseExt as _};
use http::StatusCode;
use serde::{Deserialize, de::DeserializeOwned};
use storage_driver::{StorageError, StorageErrorKind};
use thiserror::Error;

use crate::{
    B2_STORAGE_NAME,
    application::{AuthenticationError, AuthenticationErrorKind},
};

/// An error deserialized from a response from the B2 API.
#[derive(Debug, Clone, Error, Deserialize)]
#[serde(from = "RawErrorInfo")]
#[error("{status}: {message} ({code})")]
pub struct B2Error {
    status: StatusCode,
    code: B2ErrorCode,
    message: String,
}

impl B2Error {
    /// The HTTP status code of the response.
    pub fn status_code(&self) -> StatusCode {
        self.status
    }

    /// The error code returned by the B2 API.
    pub fn kind(&self) -> &B2ErrorCode {
        &self.code
    }

    /// The error message returned by the B2 API.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// An error code returned by the B2 API.
#[derive(Debug, Clone)]
pub enum B2ErrorCode {
    /// The authorization token has expired, and should be refreshed.
    ExpiredAuthToken,

    /// The authorization token is not valid for this request, and should be refreshed.
    BadAuthToken,

    /// The request was malformed or invalid.
    BadRequest,

    /// The file version to delete doesn't exist, so it was already deleted.
    FileNotPresent,

    /// An error code not recognized by this library.
    Other(String),
}

impl fmt::Display for B2ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            B2ErrorCode::ExpiredAuthToken => f.write_str("expired_auth_token"),
            B2ErrorCode::BadAuthToken => f.write_str("bad_auth_token"),
            B2ErrorCode::BadRequest => f.write_str("bad_request"),
            B2ErrorCode::FileNotPresent => f.write_str("file_not_present"),
            B2ErrorCode::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for B2ErrorCode {
    fn from(value: String) -> Self {
        match value.as_str() {
            "expired_auth_token" => B2ErrorCode::ExpiredAuthToken,
            "bad_auth_token" => B2ErrorCode::BadAuthToken,
            "bad_request" => B2ErrorCode::BadRequest,
            "file_not_present" => B2ErrorCode::FileNotPresent,
            _ => B2ErrorCode::Other(value),
        }
    }
}

impl B2ErrorCode {
    /// Whether getting a new authorization, or a new upload URL, may let a request succeed.
    ///
    /// B2 asks clients to do this for both an expired token and a bad one.
    pub(crate) fn needs_new_authorization(&self) -> bool {
        matches!(
            self,
            B2ErrorCode::ExpiredAuthToken | B2ErrorCode::BadAuthToken
        )
    }
}

#[derive(Debug, Clone, Deserialize)]
struct RawErrorInfo {
    status: u16,
    code: String,
    message: String,
}

impl From<RawErrorInfo> for B2Error {
    fn from(value: RawErrorInfo) -> Self {
        B2Error {
            status: StatusCode::from_u16(value.status).unwrap(),
            code: value.code.into(),
            message: value.message,
        }
    }
}

/// An error that occurred while making a request to the B2 API.
///
/// This can include errors from the B2 API itself, as well as errors from the client
/// or the network.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum B2RequestError {
    /// An error returned by the B2 API.
    #[error(transparent)]
    B2(#[from] B2Error),

    /// An error deserializing a response from the B2 API.
    #[error("deserializing: {0} {1}")]
    Serde(#[source] serde_json::Error, String),

    /// An io error occurred, probably from the client.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),

    /// No credentials are available for the given bucket.
    #[error("no credentials for bucket {0}")]
    NoCredentials(String),

    /// No bucket with the given name was found.
    #[error("bucket {0} not found")]
    BucketNotFound(String),

    /// No file with the given name was found.
    #[error("no file named {0}")]
    FileNotFound(String),

    /// An error occurred while reading the response body.
    #[error("body: {0}")]
    Body(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// An error occurred while making a request to the B2 API.
    #[error("client: {0}")]
    Client(#[from] api_client::Error),

    /// The request encountered too many errors during retries.
    #[error("Retries exhausted")]
    RetriesExhausted,
}

impl From<AuthenticationError> for B2RequestError {
    fn from(value: AuthenticationError) -> Self {
        match value.kind {
            AuthenticationErrorKind::Body(error) => B2RequestError::Body(error),
            AuthenticationErrorKind::Client(error) => B2RequestError::Client(error),
            AuthenticationErrorKind::Deserialization(error, text) => {
                B2RequestError::Serde(error, text)
            }
            AuthenticationErrorKind::BadRequest(error) => B2RequestError::B2(error),
            AuthenticationErrorKind::Unauthorized(error) => B2RequestError::B2(error),
            AuthenticationErrorKind::Api(error) => B2RequestError::B2(error),
            AuthenticationErrorKind::UnauthorizedBucket(bucket) => {
                B2RequestError::NoCredentials(bucket.into())
            }
        }
    }
}

impl B2RequestError {
    /// Unwrap the error, panicking if it is not a B2 error.
    pub fn unwrap_b2(self) -> B2Error {
        match self {
            B2RequestError::B2(err) => err,
            err => panic!("{err}"),
        }
    }

    /// Get a reference to the B2 error, if there is one.
    pub fn b2(&self) -> Option<&B2Error> {
        match self {
            B2RequestError::B2(err) => Some(err),
            _ => None,
        }
    }

    /// Unwrap the error, and turn it into a generic Storage Error
    pub(crate) fn unwrap_arc(self: Arc<Self>) -> StorageError {
        match Arc::try_unwrap(self) {
            Ok(inner) => inner.into(),
            Err(arc) => {
                let kind = match arc.as_ref() {
                    B2RequestError::B2(b2_err) => match b2_err.kind() {
                        B2ErrorCode::ExpiredAuthToken => StorageErrorKind::AuthExpired,
                        B2ErrorCode::BadAuthToken => StorageErrorKind::PermissionDenied,
                        B2ErrorCode::BadRequest => StorageErrorKind::InvalidRequest,
                        B2ErrorCode::FileNotPresent => StorageErrorKind::NotFound,
                        B2ErrorCode::Other(_) => match b2_err.status_code() {
                            StatusCode::NOT_FOUND => StorageErrorKind::NotFound,
                            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                                StorageErrorKind::PermissionDenied
                            }
                            StatusCode::SERVICE_UNAVAILABLE => StorageErrorKind::ServiceUnavailable,
                            _ => StorageErrorKind::Other,
                        },
                    },
                    B2RequestError::Io(_) => StorageErrorKind::Io,
                    B2RequestError::NoCredentials(_) => StorageErrorKind::PermissionDenied,
                    B2RequestError::BucketNotFound(_) => StorageErrorKind::BucketNotFound,
                    B2RequestError::FileNotFound(_) => StorageErrorKind::NotFound,
                    B2RequestError::Serde(_, _) => StorageErrorKind::SerializationError,
                    B2RequestError::RetriesExhausted => StorageErrorKind::RetriesExhausted,
                    B2RequestError::Body(_) | B2RequestError::Client(_) => StorageErrorKind::Other,
                };
                StorageError::new(
                    B2_STORAGE_NAME,
                    kind,
                    std::io::Error::other(arc.to_string()),
                )
            }
        }
    }
}

impl From<B2RequestError> for StorageError {
    fn from(err: B2RequestError) -> Self {
        let kind = match &err {
            B2RequestError::B2(b2_err) => {
                match b2_err.kind() {
                    B2ErrorCode::ExpiredAuthToken => StorageErrorKind::AuthExpired,
                    B2ErrorCode::BadAuthToken => StorageErrorKind::PermissionDenied,
                    B2ErrorCode::BadRequest => StorageErrorKind::InvalidRequest,
                    B2ErrorCode::FileNotPresent => StorageErrorKind::NotFound,
                    B2ErrorCode::Other(_) => {
                        // Check status code for more specific errors
                        match b2_err.status_code() {
                            StatusCode::NOT_FOUND => StorageErrorKind::NotFound,
                            StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
                                StorageErrorKind::PermissionDenied
                            }
                            StatusCode::SERVICE_UNAVAILABLE => StorageErrorKind::ServiceUnavailable,
                            _ => StorageErrorKind::Other,
                        }
                    }
                }
            }
            B2RequestError::Io(error) => match error.kind() {
                std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
                std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
                _ => StorageErrorKind::Io,
            },
            B2RequestError::NoCredentials(_) => StorageErrorKind::PermissionDenied,
            B2RequestError::BucketNotFound(_) => StorageErrorKind::BucketNotFound,
            B2RequestError::FileNotFound(_) => StorageErrorKind::NotFound,
            B2RequestError::Serde(_, _) => StorageErrorKind::SerializationError,
            B2RequestError::RetriesExhausted => StorageErrorKind::RetriesExhausted,
            B2RequestError::Body(_) | B2RequestError::Client(_) => StorageErrorKind::Other,
        };

        StorageError::new(B2_STORAGE_NAME, kind, err)
    }
}

#[async_trait::async_trait]
pub(crate) trait B2ResponseExt {
    async fn deserialize<D: DeserializeOwned>(self) -> Result<D, B2RequestError>;
    async fn handle_errors(self) -> Result<Self, B2RequestError>
    where
        Self: Sized;
}

#[async_trait::async_trait]
impl B2ResponseExt for Response {
    async fn handle_errors(self) -> Result<Self, B2RequestError> {
        if self.status().is_success() {
            Ok(self)
        } else {
            let url = self.uri().clone();
            let status = self.status();
            let text = self.text().await.map_err(B2RequestError::Body)?;

            // Proxies and load balancers can answer with a body which isn't a B2
            // error. Keep the status, so that callers can still act on it.
            let err: B2Error = serde_json::from_str(&text).unwrap_or_else(|_| B2Error {
                status,
                code: B2ErrorCode::Other("unknown".into()),
                message: text,
            });
            b2_response_breadcrumb(&err, &url);
            Err(err.into())
        }
    }

    async fn deserialize<D: DeserializeOwned>(self) -> Result<D, B2RequestError> {
        let resp = self.handle_errors().await?;

        let text = resp.text().await.map_err(B2RequestError::Body)?;

        let resp =
            serde_json::from_str(&text).map_err(|err| B2RequestError::Serde(err, text.clone()))?;
        Ok(resp)
    }
}

fn b2_response_breadcrumb(error: &B2Error, url: &http::Uri) {
    use sentry::protocol::{Breadcrumb, Map};

    let breadcrumb = Breadcrumb {
        ty: "http".into(),
        category: Some("request".into()),
        data: {
            let mut map = Map::new();

            map.insert("url".into(), url.to_string().into());
            map.insert("status_code".into(), error.status_code().to_string().into());
            map.insert("code".into(), error.kind().to_string().into());
            map.insert("message".into(), error.message().to_string().into());
            map.insert("service".into(), "b2".into());
            map
        },
        ..Default::default()
    };

    sentry::add_breadcrumb(breadcrumb);
}
