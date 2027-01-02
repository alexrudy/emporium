//! Errors from talking to GitHub.

use std::path::PathBuf;
use std::process::ExitStatus;

use api_client::response::ResponseBodyExt as _;
use hyperdriver::Body;
use jaws::crypto::signature;
use jaws::token::{TokenFormattingError, TokenSigningError};
use thiserror::Error;

use crate::scope::ScopeError;

/// The most characters of a response body which an error keeps.
const BODY_LIMIT: usize = 1000;

/// Errors that can occur when using the Github client.
#[derive(Debug, Error)]
pub enum Error {
    /// An error that occurs when sending a request.
    #[error("Sending request: {0}")]
    Request(#[from] hyperdriver::client::Error),

    /// An error that occurs when signing or verifying a JWT token.
    #[error("Signature: {0}")]
    Signature(#[from] signature::Error),

    /// Any other error from building a JWT token.
    #[error("Token: {0}")]
    Token(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// An error that occurs when serializing or deserializing a model.
    #[error("Model: {0}")]
    Serde(#[from] serde_json::Error),

    /// A response not in the 200-299 range.
    #[error("Response: {0}")]
    Response(#[from] ResponseError),

    /// The App has no installation which can answer for this account.
    #[error("The App is not installed on {owner}")]
    NotInstalled {
        /// The account which was asked for.
        owner: String,
    },

    /// This can't be the login of a GitHub account.
    #[error("Not a GitHub account name: {0:?}")]
    InvalidOwner(String),

    /// The scope asked of a token was refused before it was sent.
    #[error("Token scope: {0}")]
    Scope(#[from] ScopeError),

    /// A [`TokenSource`](crate::TokenSource) failed in a way of its own.
    #[error("Token source: {0}")]
    Source(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// An error that occurs when receiving a response body.
    #[error("Receiving body: {0}")]
    Body(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// An error occured when interacting with the filesystem.
    #[error("IO: {0}")]
    IO(#[from] std::io::Error),

    /// An error occured when encoding or decoding data from the OS
    #[error("Encoding: {0}")]
    OsEncoding(#[from] std::string::FromUtf8Error),

    /// A git command exited unsuccessfully. The message never includes the token.
    #[error("Git failed while {action} ({status}): {stderr}")]
    GitCommand {
        /// What git was doing, such as "reading credential.helper".
        action: &'static str,
        /// The exit status of the failed command.
        status: ExitStatus,
        /// The trimmed stderr of the failed command.
        stderr: String,
    },

    /// The credentials path can't go into git's config because it isn't valid UTF-8.
    #[error("Credentials path is not valid UTF-8: {0:?}")]
    InvalidPath(PathBuf),
}

impl Error {
    /// The status GitHub answered with, if it refused a request.
    pub fn status(&self) -> Option<http::StatusCode> {
        match self {
            Error::Response(response) => Some(response.status()),
            _ => None,
        }
    }

    /// Whether the App is not installed on the account which was asked for.
    pub fn is_not_installed(&self) -> bool {
        matches!(self, Error::NotInstalled { .. })
    }

    /// Whether GitHub answered `404 Not Found`, which it also does for things
    /// a token may not see.
    pub fn is_not_found(&self) -> bool {
        self.status() == Some(http::StatusCode::NOT_FOUND)
    }
}

impl From<TokenSigningError> for Error {
    fn from(err: TokenSigningError) -> Self {
        match err {
            TokenSigningError::Signing(err) => err.into(),
            TokenSigningError::Serialization(err) => err.into(),
            err => Error::Token(err.into()),
        }
    }
}

impl From<TokenFormattingError> for Error {
    fn from(value: TokenFormattingError) -> Self {
        match value {
            TokenFormattingError::Serialization(error) => error.into(),
            TokenFormattingError::IO(_) => panic!("a formatting error occured"),
            err => Error::Token(err.into()),
        }
    }
}

/// An error that occurs when a response is not successful.
#[derive(Debug, Clone, Error)]
#[error("Response error: {status:?} {body}")]
pub struct ResponseError {
    status: http::StatusCode,
    body: String,
}

impl ResponseError {
    /// An unsuccessful response. Only the start of a long body is kept.
    pub fn new(status: http::StatusCode, body: impl Into<String>) -> Self {
        let mut body = body.into();
        if let Some((end, _)) = body.char_indices().nth(BODY_LIMIT) {
            body.truncate(end);
            body.push('…');
        }
        Self { status, body }
    }

    /// The status of the response.
    pub fn status(&self) -> http::StatusCode {
        self.status
    }

    /// The start of the body of the response.
    pub fn body(&self) -> &str {
        &self.body
    }

    pub(crate) async fn from_response(response: http::Response<Body>) -> Self {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Self::new(status, body)
    }
}
