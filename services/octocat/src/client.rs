//! Acting as one installation of an App.

use std::fmt;
use std::sync::{Arc, Mutex};

use api_client::response::{ResponseBodyExt as _, ResponseExt as _};
use api_client::{ApiClient, Secret};
use http::{HeaderValue, header};
use hyperdriver::Body;
use serde::Serialize;
use tower::ServiceExt as _;

use crate::GithubCredentialsHelper;
use crate::error::{Error, ResponseError};
use crate::models::InstallationAccess;
use crate::scope::TokenScope;
use crate::source::{TokenSource, Transport};

const GITHUB_BASE: &str = "https://api.github.com/";

/// The `Authorization` header of the last request whose token is no good.
type Refused = Arc<Mutex<Option<HeaderValue>>>;

/// A Github client that can be used to make requests against the Github API
/// as an installation of an App.
///
/// Clones share one token, and keep to the scope the client was made with.
#[derive(Clone)]
pub struct GithubClient {
    source: Arc<dyn TokenSource>,
    owner: Arc<str>,
    scope: Arc<TokenScope>,
    client: ApiClient<InstallationAccess>,
    refused: Refused,
    refreshing: Arc<tokio::sync::Mutex<()>>,
}

impl fmt::Debug for GithubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubClient")
            .field("owner", &self.owner)
            .field("scope", &self.scope)
            .field("access", &self.access())
            .finish_non_exhaustive()
    }
}

/// Check that `owner` is safe to put in a path.
pub(crate) fn check_owner(owner: &str) -> Result<(), Error> {
    let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    if owner.is_empty() || !owner.chars().all(allowed) {
        return Err(Error::InvalidOwner(owner.to_owned()));
    }
    Ok(())
}

/// Note which token GitHub says is no good.
fn watch_for_refusals(
    transport: Transport,
    refused: Refused,
) -> impl tower::Service<
    http::Request<Body>,
    Response = http::Response<Body>,
    Error = hyperdriver::client::Error,
    Future: Send + 'static,
> + Clone
+ Send
+ Sync
+ 'static {
    let service = transport.service();
    tower::service_fn(move |request: http::Request<Body>| {
        let sent = request.headers().get(header::AUTHORIZATION).cloned();
        let response = service.clone().oneshot(request);
        let refused = refused.clone();
        async move {
            let response = response.await?;
            if response.status() == http::StatusCode::UNAUTHORIZED {
                *refused.lock().unwrap() = sent;
            }
            Ok(response)
        }
    })
}

impl GithubClient {
    /// Make a client for the installation on `owner`, with a token narrowed to
    /// `scope`.
    pub async fn new(
        source: impl TokenSource + 'static,
        owner: &str,
        scope: TokenScope,
    ) -> Result<Self, Error> {
        Self::from_shared(Arc::new(source), owner, scope).await
    }

    pub(crate) async fn from_shared(
        source: Arc<dyn TokenSource>,
        owner: &str,
        scope: TokenScope,
    ) -> Result<Self, Error> {
        check_owner(owner)?;
        let access = source.installation_token(owner, &scope).await?;
        let refused = Refused::default();
        let client = ApiClient::new_with_inner_service(
            GITHUB_BASE.parse().expect("a valid address"),
            access,
            watch_for_refusals(source.transport(), refused.clone()),
        );
        Ok(Self {
            source,
            owner: owner.into(),
            scope: Arc::new(scope),
            client,
            refused,
            refreshing: Default::default(),
        })
    }

    /// The account this client acts on, as it was asked for.
    pub fn owner(&self) -> &str {
        &self.owner
    }

    /// What was asked of this client's tokens. See [`GithubClient::access`] for
    /// what was granted.
    pub fn scope(&self) -> &TokenScope {
        &self.scope
    }

    /// The current token, with what it was granted.
    pub fn access(&self) -> Arc<InstallationAccess> {
        Arc::clone(&self.client.auth())
    }

    /// Build a GET request against a Github endpoint.
    pub fn get(&self, endpoint: &str) -> api_client::RequestBuilder {
        self.client.get(endpoint)
    }

    /// Build a POST request against a Github endpoint.
    pub fn post(&self, endpoint: &str) -> api_client::RequestBuilder {
        self.client.post(endpoint)
    }

    /// Send a GraphQL request, such as `{"query": …, "variables": …}`.
    ///
    /// The answer is GitHub's whole body. GitHub reports GraphQL errors in a
    /// successful response, under `errors`, and can send them along with
    /// `data`, so check both. An `Err` means there was no such answer.
    pub async fn graphql<R: Serialize + ?Sized>(
        &self,
        request: &R,
    ) -> Result<serde_json::Value, Error> {
        let response = self
            .post("graphql")
            .header(header::CONTENT_TYPE, "application/json")
            .body(serde_json::to_vec(request)?)
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await.map_err(Error::Body)?;
        if !status.is_success() {
            return Err(ResponseError::new(status, body).into());
        }
        Ok(serde_json::from_str(&body)?)
    }

    /// Whether the token needs to be replaced: it is about to expire, GitHub
    /// has refused it, or it was revoked.
    pub fn is_expired(&self) -> bool {
        let access = self.access();
        access.is_expired() || *self.refused.lock().unwrap() == access.header()
    }

    /// Get the authentication token.
    pub fn token(&self) -> Secret {
        self.access().token().clone()
    }

    /// Access the inner API Client
    pub fn api_client(&self) -> &ApiClient<InstallationAccess> {
        &self.client
    }

    /// Set up git credentials for this installation with a token.
    pub async fn install_credentials(&self) -> Result<GithubCredentialsHelper, Error> {
        let path = format!(
            "/etc/octocat/credentials/{}",
            self.owner.to_ascii_lowercase()
        );
        GithubCredentialsHelper::new(path, &self.token()).await
    }

    /// Replace the token with a new one.
    pub async fn refresh(&self) -> Result<(), Error> {
        let _refreshing = self.refreshing.lock().await;
        self.replace_token().await
    }

    /// Replace the token if [`GithubClient::is_expired`]. Callers who find it
    /// expired at the same time share one new token.
    pub async fn refresh_if_expired(&self) -> Result<(), Error> {
        if !self.is_expired() {
            return Ok(());
        }
        let _refreshing = self.refreshing.lock().await;
        if !self.is_expired() {
            return Ok(());
        }
        self.replace_token().await
    }

    async fn replace_token(&self) -> Result<(), Error> {
        let access = self
            .source
            .installation_token(&self.owner, &self.scope)
            .await?;
        self.client.refresh_auth(access);
        Ok(())
    }

    /// Ask GitHub to revoke the current token, for every holder of it.
    ///
    /// This client then counts as expired, and a refresh gives it a new token.
    pub async fn revoke(&self) -> Result<(), Error> {
        let _refreshing = self.refreshing.lock().await;
        let revoked = self.access().header();
        let response = self.client.delete("installation/token").send().await?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(ResponseError::new(status, body).into());
        }
        *self.refused.lock().unwrap() = revoked;
        Ok(())
    }
}
