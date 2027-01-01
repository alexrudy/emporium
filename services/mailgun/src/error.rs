//! Mailgun API Error types

use std::fmt;

use serde::Deserialize;

/// Errors that can occur when interacting with the MailGun API.
#[derive(Debug, thiserror::Error)]
pub enum MailGunError {
    /// An error returned by the MailGun API.
    #[error("MailGun API Error: {0}")]
    ApiError(#[from] MailGunApiError),

    /// An error occured while sending the HTTP request.
    #[error("Request Error: {0}")]
    Request(#[from] api_client::error::Error),

    /// An error occured while serializing the request body as form data.
    #[error(transparent)]
    FormData(#[from] formdata::Error),

    /// An error occured while deserializing the response body.
    #[error(transparent)]
    Json(#[from] serde_json::Error),

    /// A resource was not found.
    #[error("{kind} not found: {value}")]
    NotFound {
        /// The reource kind
        kind: &'static str,
        /// The value that was not found
        value: String,
    },
}

/// A MailGun API error response.
#[derive(Debug, Clone, Deserialize)]
pub struct ErrorResponse {
    /// A list of errors returned by the MailGun API.
    pub message: String,
}

impl fmt::Display for ErrorResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("message: ")?;
        f.write_str(&self.message)
    }
}

/// Write a status code with its canonical reason, such as `502 Bad Gateway`.
fn write_status(f: &mut fmt::Formatter<'_>, status: http::StatusCode) -> fmt::Result {
    match status.canonical_reason() {
        Some(reason) => write!(f, "{} {}", status.as_u16(), reason),
        None => write!(f, "{}", status.as_u16()),
    }
}

/// Error response from the MailGun API, including HTTP status code and error messages.
#[derive(Debug, Clone)]
pub struct MailGunApiError {
    status: http::StatusCode,
    message: String,
}

impl MailGunApiError {
    /// Create a new MailGun API error.
    pub fn new(status: http::StatusCode, errors: ErrorResponse) -> Self {
        Self {
            status,
            message: errors.message,
        }
    }
}

impl fmt::Display for MailGunApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_status(f, self.status)?;
        f.write_str(" API Error: ")?;
        f.write_str(&self.message)
    }
}

impl std::error::Error for MailGunApiError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_error_prints_status_once_with_reason() {
        let err = MailGunApiError::new(
            http::StatusCode::UNAUTHORIZED,
            ErrorResponse {
                message: "Forbidden".into(),
            },
        );
        assert_eq!(err.to_string(), "401 Unauthorized API Error: Forbidden");
    }

    #[test]
    fn non_json_error_keeps_status_and_text() {
        let err = MailGunApiError::new(
            http::StatusCode::BAD_GATEWAY,
            ErrorResponse {
                message: "<html>upstream down</html>".into(),
            },
        );
        assert_eq!(
            err.to_string(),
            "502 Bad Gateway API Error: <html>upstream down</html>"
        );
    }
}
