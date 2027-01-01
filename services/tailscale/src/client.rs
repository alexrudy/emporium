use std::{borrow::Cow, net::IpAddr};

use api_client::{
    ApiClient, Authentication, Secret,
    response::{ResponseBodyExt as _, ResponseExt as _},
};
use camino::Utf8PathBuf;
use serde::Deserialize;
use thiserror::Error;

const TAILSCALE_API_BASE: &str = "https://api.tailscale.com/api/v2/";

/// Tailscale API configuration
#[derive(Debug, Clone, Deserialize)]
pub struct TailscaleConfiguration {
    /// Tailscale API token
    pub token: Option<Secret>,

    /// Tailscale network
    pub tailnet: Option<String>,
}

/// Authentication for the Tailscale API, using an API token.
#[derive(Debug, Clone)]
pub struct TailscaleApiAuth(Secret);

impl Authentication for TailscaleApiAuth {
    fn authenticate<B>(&self, mut req: http::Request<B>) -> http::Request<B> {
        let value = api_client::basic_auth(self.0.revealed(), None::<&str>);
        req.headers_mut().append(http::header::AUTHORIZATION, value);
        req
    }
}

/// Tailscale API client
#[derive(Debug, Clone)]
pub struct TailscaleClient {
    inner: ApiClient<TailscaleApiAuth>,
    tailnet: Option<String>,
}

impl TailscaleClient {
    /// Create a new tailscale client from the environment
    pub fn from_env() -> Self {
        let token = std::env::var("TAILSCALE_API_KEY").expect("Valid environment variable");
        TailscaleClient {
            inner: ApiClient::new(
                TAILSCALE_API_BASE.parse().unwrap(),
                TailscaleApiAuth(Secret::from(token)),
            ),
            tailnet: std::env::var("TAILSCALE_NET").ok(),
        }
    }

    /// Create a new tailscale client
    pub fn new<S: Into<Cow<'static, str>>>(token: S, tailnet: Option<String>) -> Self {
        TailscaleClient {
            inner: ApiClient::new(
                TAILSCALE_API_BASE.parse().unwrap(),
                TailscaleApiAuth(Secret::from(token.into())),
            ),
            tailnet,
        }
    }

    /// Access the inner API client.
    pub fn api_client(&self) -> &ApiClient<TailscaleApiAuth> {
        &self.inner
    }

    fn tailnet_endpoint(&self, endpoint: &str) -> Utf8PathBuf {
        let mut path = Utf8PathBuf::from("tailnet/");
        path.push(self.tailnet.as_deref().unwrap_or("-"));
        path.push(endpoint);
        path
    }

    /// Get the list of devices on the tailscale network
    pub async fn devices(&self) -> Result<Vec<Device>, TailscaleAPIError> {
        let resp = self
            .inner
            .get(self.tailnet_endpoint("devices").as_str())
            .send()
            .await
            .map_err(TailscaleAPIError::RequestError)?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp
                .text()
                .await
                .unwrap_or_else(|err| format!("failed to read response body: {err}"));
            return Err(TailscaleAPIError::Status {
                status,
                message: error_message(&body),
            });
        }

        let devices: DevicesResponse = resp.json().await.map_err(TailscaleAPIError::BodyError)?;

        Ok(devices.devices)
    }
}

/// The message from an error response body, or the raw body if it isn't JSON with a `message`.
fn error_message(body: &str) -> String {
    match serde_json::from_str::<ErrorResponse>(body) {
        Ok(err) => err.message,
        Err(_) => body.trim().to_owned(),
    }
}

/// A device on the tailnet, as returned by the devices endpoint.
#[derive(Debug, Clone, Deserialize)]
pub struct Device {
    // name: String,
    /// The device's Tailscale addresses, IPv4 and IPv6.
    pub addresses: Vec<IpAddr>,
}

/// The devices endpoint's response body, `{"devices": [...]}`.
#[derive(Debug, Deserialize)]
struct DevicesResponse {
    devices: Vec<Device>,
}

/// The body of an error response, `{"message": "..."}`.
#[derive(Debug, Deserialize)]
struct ErrorResponse {
    message: String,
}

/// An error from a request to the Tailscale API.
#[derive(Debug, Error)]
pub enum TailscaleAPIError {
    /// The request could not be sent or did not complete.
    #[error("Request error: {0}")]
    RequestError(#[source] hyperdriver::client::Error),

    /// The response body could not be read or did not have the expected shape.
    #[error("Response error: {0}")]
    BodyError(#[source] Box<dyn std::error::Error + Send + Sync>),

    /// The API responded with a non-success status code.
    #[error("API returned {status}: {message}")]
    Status {
        /// The HTTP status code of the response.
        status: http::StatusCode,
        /// The error message from the response body, or the raw body if it isn't JSON with a `message`.
        message: String,
    },
}

#[cfg(test)]
mod test {
    use std::net::IpAddr;

    use api_client::{ApiClient, mock::MockService};
    use serde_json::json;

    use super::*;

    const DEVICES_PATH: &str = "/api/v2/tailnet/example.net/devices";

    /// A client whose requests are answered by `mock`, for the `example.net` tailnet.
    fn client(mock: MockService) -> TailscaleClient {
        let inner = ApiClient::new_with_inner_service(
            TAILSCALE_API_BASE.parse().unwrap(),
            TailscaleApiAuth(Secret::from("tskey-test-secret")),
            mock,
        );
        TailscaleClient {
            inner,
            tailnet: Some("example.net".into()),
        }
    }

    /// A client whose devices endpoint responds with `status` and `body`.
    fn client_responding(status: http::StatusCode, body: &serde_json::Value) -> TailscaleClient {
        let mut mock = MockService::new();
        mock.add(
            DEVICES_PATH,
            status,
            http::HeaderMap::new(),
            serde_json::to_vec(body).unwrap(),
        );
        client(mock)
    }

    /// A client whose devices endpoint responds with `status` and a raw `body`.
    fn client_with_raw_body(status: http::StatusCode, body: &str) -> TailscaleClient {
        let mut mock = MockService::new();
        mock.add(
            DEVICES_PATH,
            status,
            http::HeaderMap::new(),
            body.as_bytes().to_vec(),
        );
        client(mock)
    }

    #[tokio::test]
    async fn devices_parses_the_wrapped_list() {
        let client = client_responding(
            http::StatusCode::OK,
            &json!({
                "devices": [
                    {
                        "id": "1001",
                        "name": "laptop.example.net",
                        "hostname": "laptop",
                        "os": "macOS",
                        "authorized": true,
                        "tags": ["tag:server"],
                        "addresses": ["100.68.243.73", "fd7a:115c:a1e0:ab12:4843:cd96:6244:f349"],
                    },
                    {
                        "id": "1002",
                        "name": "server.example.net",
                        "hostname": "server",
                        "addresses": ["100.101.102.103"],
                    },
                ],
            }),
        );

        let devices = client.devices().await.unwrap();

        assert_eq!(devices.len(), 2);
        assert_eq!(
            devices[0].addresses,
            vec![
                IpAddr::from([100, 68, 243, 73]),
                "fd7a:115c:a1e0:ab12:4843:cd96:6244:f349".parse().unwrap(),
            ]
        );
        assert_eq!(
            devices[1].addresses,
            vec![IpAddr::from([100, 101, 102, 103])]
        );
    }

    #[tokio::test]
    async fn devices_empty_list() {
        let client = client_responding(http::StatusCode::OK, &json!({ "devices": [] }));

        let devices = client.devices().await.unwrap();

        assert!(devices.is_empty());
    }

    #[tokio::test]
    async fn unauthorized_reports_status_and_message() {
        let client = client_responding(
            http::StatusCode::UNAUTHORIZED,
            &json!({ "message": "invalid key: API key does not exist" }),
        );

        match client.devices().await {
            Err(TailscaleAPIError::Status { status, message }) => {
                assert_eq!(status, http::StatusCode::UNAUTHORIZED);
                assert_eq!(message, "invalid key: API key does not exist");
            }
            other => panic!("expected a status error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn unauthorized_display_shows_status_and_message_but_not_token() {
        let client = client_responding(
            http::StatusCode::UNAUTHORIZED,
            &json!({ "message": "invalid key" }),
        );

        let err = client.devices().await.unwrap_err();
        let text = err.to_string();

        assert!(text.contains("401 Unauthorized"), "{text}");
        assert!(text.contains("invalid key"), "{text}");
        assert!(!text.contains("tskey-test-secret"), "{text}");
    }

    #[tokio::test]
    async fn server_error_with_non_json_body_reports_raw_text() {
        let client = client_with_raw_body(
            http::StatusCode::INTERNAL_SERVER_ERROR,
            "upstream unavailable\n",
        );

        match client.devices().await {
            Err(TailscaleAPIError::Status { status, message }) => {
                assert_eq!(status, http::StatusCode::INTERNAL_SERVER_ERROR);
                assert_eq!(message, "upstream unavailable");
            }
            other => panic!("expected a status error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn success_with_unexpected_body_is_a_body_error() {
        // The bare array the old code expected is not the documented shape.
        let client = client_responding(http::StatusCode::OK, &json!([{ "addresses": [] }]));

        match client.devices().await {
            Err(TailscaleAPIError::BodyError(_)) => {}
            other => panic!("expected a body error, got {other:?}"),
        }
    }
}
