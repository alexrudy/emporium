use std::env::VarError;
use std::fmt;

use api_client::response::{Response, ResponseBodyExt as _};
use api_client::uri::UriExtension as _;
use api_client::{RequestExt as _, Secret};
use http::{HeaderValue, Method};
use http::{Request, StatusCode, Uri};
use hyperdriver::Body;
use hyperdriver::service::ServiceExt;
use serde::{Deserialize, Serialize};
use storage_driver::StorageError;
use thiserror::Error;
use tower::retry::Retry;

use crate::errors::{B2Error, B2ResponseExt as _};
use crate::{B2Client, B2RequestError};

/// The host used to authorize. The response says which hosts to use after that.
const B2_AUTHORIZATION_HOST: &str = "https://api.backblazeb2.com";

/// The version of the B2 native API used for every call.
const B2_API_VERSION: &str = "v4";

const B2_KEY_ID_ENV: &str = "B2_KEY_ID";
const B2_KEY_ENV: &str = "B2_KEY";

#[derive(Debug, Error)]
pub enum AuthenticationErrorKind {
    #[error(transparent)]
    Client(#[from] api_client::Error),

    #[error("deserialization error: {0}")]
    Deserialization(#[source] serde_json::Error, String),

    #[error("body error: {0}")]
    Body(#[source] Box<dyn std::error::Error + Send + Sync>),

    #[error(transparent)]
    BadRequest(B2Error),

    #[error(transparent)]
    Unauthorized(B2Error),

    #[error("Unauthorized for bucket {0}")]
    UnauthorizedBucket(Box<str>),

    /// Any other error response from the B2 API.
    #[error(transparent)]
    Api(B2Error),
}

#[derive(Debug, Error)]
#[error("{kind}")]
pub struct AuthenticationError {
    #[from]
    pub(crate) kind: AuthenticationErrorKind,
}

impl AuthenticationError {
    pub fn kind(&self) -> &AuthenticationErrorKind {
        &self.kind
    }
}

impl From<B2RequestError> for AuthenticationErrorKind {
    fn from(value: B2RequestError) -> Self {
        match value {
            B2RequestError::Serde(_, _) => panic!("{value}"),
            B2RequestError::B2(error) => error.into(),
            B2RequestError::Body(error) => AuthenticationErrorKind::Body(error),
            B2RequestError::NoCredentials(bucket) => {
                AuthenticationErrorKind::UnauthorizedBucket(bucket.into())
            }
            _ => panic!("{value}"),
        }
    }
}

impl From<B2Error> for AuthenticationErrorKind {
    fn from(value: B2Error) -> Self {
        match value.status_code() {
            StatusCode::BAD_REQUEST => AuthenticationErrorKind::BadRequest(value),
            StatusCode::UNAUTHORIZED => AuthenticationErrorKind::Unauthorized(value),
            _ => AuthenticationErrorKind::Api(value),
        }
    }
}

impl From<AuthenticationError> for StorageError {
    fn from(error: AuthenticationError) -> Self {
        use storage_driver::StorageErrorKind;

        let kind = match error.kind() {
            AuthenticationErrorKind::Client(_) => StorageErrorKind::Other,
            AuthenticationErrorKind::Deserialization(_, _) => StorageErrorKind::SerializationError,
            AuthenticationErrorKind::Body(_) => StorageErrorKind::Other,
            AuthenticationErrorKind::BadRequest(_) => StorageErrorKind::InvalidRequest,
            AuthenticationErrorKind::Unauthorized(_) => StorageErrorKind::PermissionDenied,
            AuthenticationErrorKind::UnauthorizedBucket(_) => StorageErrorKind::PermissionDenied,
            AuthenticationErrorKind::Api(error) => match error.status_code() {
                StatusCode::FORBIDDEN => StorageErrorKind::PermissionDenied,
                StatusCode::SERVICE_UNAVAILABLE => StorageErrorKind::ServiceUnavailable,
                _ => StorageErrorKind::Other,
            },
        };

        StorageError::new("b2", kind, error)
    }
}

/// B2 Application Key, which consists of an ID and a secret key.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct B2ApplicationKey {
    key_id: Secret,
    key: Secret,
}

impl B2ApplicationKey {
    /// Create a new B2 Application Key.
    pub fn new(key_id: Secret, key: Secret) -> Self {
        if !key_id.revealed().starts_with('0') {
            tracing::warn!("B2 key id does not start with 0");
        }

        if !key.revealed().starts_with('K') {
            tracing::warn!("B2 key does not start with K");
        }

        Self { key_id, key }
    }

    /// Load the B2 Application Key from the environment.
    pub fn from_env() -> Result<Self, VarError> {
        let key_id = Secret::from_env(B2_KEY_ID_ENV)?;
        let key = Secret::from_env(B2_KEY_ENV)?;

        Ok(B2ApplicationKey::new(key_id, key))
    }

    #[cfg(test)]
    pub(crate) fn test() -> Self {
        B2ApplicationKey::new(
            Secret::from("001B2-key-id-test"),
            Secret::from("K001B2-key-test"),
        )
    }

    /// Get the Key, this is the secret part of the authentication pair.
    pub fn key(&self) -> &Secret {
        &self.key
    }

    /// Get the key ID, this is the less secret part of the authentication pair.
    pub fn key_id(&self) -> &Secret {
        &self.key_id
    }
}

/// Build the URL of a B2 API call on a host.
pub(crate) fn b2_api_url(host: &Uri, name: &str) -> Uri {
    host.clone().join(format!("b2api/{B2_API_VERSION}/{name}"))
}

/// Represents the authorization response from the B2 API.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct B2Authorization {
    pub(crate) account_id: Secret,
    pub(crate) authorization_token: Secret,
    pub(crate) api_info: ApiInfo,
}

/// The parts of the authorization response which are specific to one of B2's APIs.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApiInfo {
    pub(crate) storage_api: StorageApi,
}

/// Where and how to use the storage API.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StorageApi {
    #[serde(with = "api_client::uri::serde")]
    pub(crate) api_url: Uri,
    #[serde(with = "api_client::uri::serde")]
    pub(crate) download_url: Uri,
    pub(crate) recommended_part_size: u64,
}

impl fmt::Debug for B2Authorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("B2Authorization")
            .field("account_id", &self.account_id)
            .field("authorization_token", &self.authorization_token)
            .field("api_url", &self.api_url().to_string())
            .field("download_url", &self.download_url().to_string())
            .finish()
    }
}

impl B2Authorization {
    #[cfg(test)]
    pub(crate) fn test() -> Self {
        B2Authorization {
            account_id: Secret::from("b2_account_id"),
            authorization_token: Secret::from("b2_authorization_token"),
            api_info: ApiInfo {
                storage_api: StorageApi {
                    api_url: "https://api.backblazeb2.test".parse().unwrap(),
                    download_url: "https://f999.backblazeb2.test".parse().unwrap(),
                    recommended_part_size: 1024 * 1024 * 100, // 100MB
                },
            },
        }
    }

    pub(crate) fn api_url(&self) -> &Uri {
        &self.api_info.storage_api.api_url
    }

    pub(crate) fn download_url(&self) -> &Uri {
        &self.api_info.storage_api.download_url
    }

    fn endpoint(&self, name: &str) -> Uri {
        b2_api_url(self.api_url(), name)
    }

    fn authorize(&self, req: &mut Request<Body>) {
        if !req.headers().contains_key(http::header::AUTHORIZATION) {
            let hdrs = req.headers_mut();
            let mut value: HeaderValue = self
                .authorization_token
                .revealed()
                .try_into()
                .expect("authorization should be a valid http header value");

            value.set_sensitive(true);

            hdrs.insert(http::header::AUTHORIZATION, value);
        }
    }

    pub(crate) fn recommended_part_size(&self) -> usize {
        self.api_info.storage_api.recommended_part_size as usize
    }

    #[allow(dead_code)]
    pub(crate) fn get(&self, name: &str) -> Request<Body> {
        let url = self.endpoint(name);
        tracing::trace!("GET {}", url);

        let mut req = Request::builder()
            .method(Method::GET)
            .uri(url)
            .body(Body::empty())
            .unwrap();
        self.authorize(&mut req);

        req
    }

    pub(crate) fn post<T: Serialize>(&self, name: &str, body: &T) -> Request<Body> {
        let url = self.endpoint(name);
        tracing::trace!("POST {}", url);

        let mut req = Request::builder()
            .method(Method::POST)
            .uri(url)
            .body(
                serde_json::to_string(body)
                    .expect("Serialize body to JSON")
                    .into(),
            )
            .unwrap();
        self.authorize(&mut req);

        req
    }
}

impl api_client::Authentication for B2Authorization {
    fn authenticate<B>(&self, mut req: http::Request<B>) -> http::Request<B> {
        if !req.headers().contains_key(http::header::AUTHORIZATION) {
            let hdrs = req.headers_mut();
            let mut value: HeaderValue = self
                .authorization_token
                .revealed()
                .try_into()
                .expect("authorization should be a valid http header value");

            value.set_sensitive(true);

            hdrs.insert(http::header::AUTHORIZATION, value);
        }

        req
    }
}

impl B2ApplicationKey {
    async fn client_inner(self) -> Result<B2Client, AuthenticationErrorKind> {
        let mut builder = hyperdriver::Client::build_tcp_http();
        let tcp = builder.transport();

        tcp.config_mut().connect_timeout = Some(crate::B2_DEFAULT_CONNECT_TIMEOUT);

        // The client's API timeout applies to requests made with the client, so the
        // transport has none. The authorization request is made before there is a
        // client, so it gets the same default timeout here.
        let client = builder.without_timeout().build_service();
        let mut authorizing =
            api_client::timeout::TimeoutService::new(client.clone(), crate::B2_DEFAULT_TIMEOUT);

        let auth = self.fetch_authorization(&mut authorizing).await?;
        Ok(B2Client::from_client_and_authorization(client, auth, self))
    }

    pub(crate) async fn fetch_authorization<S>(
        &self,
        client: &mut S,
    ) -> Result<B2Authorization, AuthenticationErrorKind>
    where
        S: tower::Service<
                http::Request<Body>,
                Response = http::Response<Body>,
                Error = hyperdriver::client::Error,
            > + Clone
            + Send
            + 'static,
        S::Future: Send + 'static,
    {
        if !self.key_id.revealed().starts_with("001") {
            tracing::warn!("B2 key id does not start with 001");
        }

        if !self.key.revealed().starts_with("K001") {
            tracing::warn!("B2 key does not start with K001");
        }

        let request = http::Request::builder()
            .method(Method::GET)
            .uri(b2_api_url(
                &Uri::from_static(B2_AUTHORIZATION_HOST),
                "b2_authorize_account",
            ))
            .basic_auth(self.key_id.revealed(), Some(self.key.revealed()))
            .body(Body::empty())
            .unwrap();
        let parts = request.parts();

        let resp = Retry::new(crate::retry::backoff(), client.clone())
            .oneshot(request)
            .await
            .map_err(api_client::Error::Request)?;
        let resp = Response::new(parts, resp).handle_errors().await?;

        let text = resp.text().await.map_err(AuthenticationErrorKind::Body)?;
        let auth = serde_json::from_str(&text)
            .map_err(|error| AuthenticationErrorKind::Deserialization(error, text))?;

        tracing::trace!("Got B2 Authorization: {:#?}", auth);
        Ok(auth)
    }

    /// Fetch a new authorization and create a client which can use that authorization
    /// to make API calls.
    pub async fn client(self) -> Result<B2Client, AuthenticationError> {
        let client = self.client_inner().await?;
        Ok(client)
    }
}

#[cfg(test)]
mod tests {
    use hyperdriver::service::SharedService;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn authorizes_a_key_for_one_bucket() {
        let mut mock = api_client::mock::MockService::new();
        mock.add(
            "/b2api/v4/b2_authorize_account",
            StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&json!({
                "accountId": "account",
                "applicationKeyExpirationTimestamp": null,
                "authorizationToken": "token",
                "apiInfo": {
                    "storageApi": {
                        "absoluteMinimumPartSize": 5_000_000,
                        "allowed": {
                            "buckets": [{ "id": "bucket-id", "name": "bucket" }],
                            "capabilities": ["listFiles", "readFiles"],
                            "namePrefix": null
                        },
                        "apiUrl": "https://api001.backblazeb2.test",
                        "downloadUrl": "https://f001.backblazeb2.test",
                        "recommendedPartSize": 100_000_000,
                        "s3ApiUrl": "https://s3.us-west-001.backblazeb2.test"
                    }
                }
            }))
            .unwrap(),
        );

        let auth = B2ApplicationKey::test()
            .fetch_authorization(&mut SharedService::new(mock))
            .await
            .unwrap();

        assert_eq!(auth.account_id.revealed(), "account");
        assert_eq!(auth.authorization_token.revealed(), "token");
        assert_eq!(auth.api_url(), "https://api001.backblazeb2.test/");
        assert_eq!(auth.download_url(), "https://f001.backblazeb2.test/");
        assert_eq!(auth.recommended_part_size(), 100_000_000);
        assert_eq!(
            auth.endpoint("b2_list_buckets"),
            "https://api001.backblazeb2.test/b2api/v4/b2_list_buckets"
        );
    }
}
