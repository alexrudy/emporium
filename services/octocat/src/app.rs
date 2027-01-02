//! The GitHub App itself, which holds the key.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};

use api_client::response::ResponseBodyExt as _;
use api_client::{RequestExt as _, Secret};
use async_trait::async_trait;
use http::header;
use hyperdriver::Body;
use jaws::claims::{Claims, RegisteredClaims};
use jaws::crypto::rsa::{self, sha2::Sha256};
use jaws::token::Token;
use jiff::{SignedDuration, Timestamp};
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::error::{Error, ResponseError};
use crate::models::{Installation, InstallationAccess};
use crate::scope::TokenScope;
use crate::source::{TokenSource, Transport};

const CLOCK_DRIFT_OFFSET_SECONDS: i64 = 60;
const TOKEN_DURATION_SECONDS: i64 = 5 * 60;
const GITHUB_APP_INSTALLATIONS: &str = "https://api.github.com/app/installations";
/// The largest page GitHub gives.
const PAGE_SIZE: usize = 100;

#[derive(Debug)]
struct TokenCache {
    secret: Secret,
    expires: Timestamp,
}

impl TokenCache {
    fn is_expired(&self) -> bool {
        self.expires < Timestamp::now()
    }
}

/// A Github App client that can be used to authenticate and make requests against the Github API.
///
/// This represents the high level oAuth application, not an individual installation.
/// Use it as a [`TokenSource`] to act as an installation.
#[derive(Clone)]
pub struct GithubApp {
    app_id: String,
    secret: Arc<rsa::PrivateKey>,
    token: Arc<RwLock<Option<TokenCache>>>,
    /// Installation IDs by account, lowercased.
    installation_ids: Arc<Mutex<HashMap<String, u64>>>,
    transport: Transport,
}

impl fmt::Debug for GithubApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubApp")
            .field("app_id", &self.app_id)
            .finish_non_exhaustive()
    }
}

impl GithubApp {
    /// Create a new Github App client
    pub fn new(app_id: String, secret: Arc<rsa::PrivateKey>) -> Self {
        Self {
            app_id,
            secret,
            token: Default::default(),
            installation_ids: Default::default(),
            transport: Transport::default(),
        }
    }

    /// Reach GitHub through `transport`.
    #[must_use]
    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = transport;
        self
    }

    /// List all installations for this app
    pub async fn installations(&self) -> Result<Vec<Installation>, Error> {
        let mut installations = Vec::new();
        for page in 1.. {
            let request = http::Request::get(format!(
                "{GITHUB_APP_INSTALLATIONS}?per_page={PAGE_SIZE}&page={page}"
            ));
            let found: Vec<Installation> = self.send(request, Body::empty()).await?;
            let full = found.len() >= PAGE_SIZE;
            installations.extend(found);
            if !full {
                break;
            }
        }

        tracing::debug!(
            app = self.app_id,
            "Found {} installations",
            installations.len()
        );

        Ok(installations)
    }

    /// Send a request as the App, and read the answer.
    async fn send<T: DeserializeOwned>(
        &self,
        request: http::request::Builder,
        body: Body,
    ) -> Result<T, Error> {
        let request = request
            .bearer_auth(self.authentication_token(None)?.revealed())
            .body(body)
            .expect("a valid request");

        let response = self.transport.service().oneshot(request).await?;

        if !response.status().is_success() {
            return Err(ResponseError::from_response(response).await.into());
        }

        let body = response.text().await.map_err(Error::Body)?;
        Ok(serde_json::from_str(&body)?)
    }

    async fn mint(&self, id: u64, scope: &TokenScope) -> Result<InstallationAccess, Error> {
        let mut request =
            http::Request::post(format!("{GITHUB_APP_INSTALLATIONS}/{id}/access_tokens"));
        let body = if scope.is_full() {
            Body::empty()
        } else {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(scope)?)
        };

        let access: InstallationAccess = self.send(request, body).await?;
        tracing::debug!(
            expires=%access.expires_at(),
            %id,
            narrowed = !scope.is_full(),
            "Got authentication token for installation",
        );
        Ok(access)
    }

    /// Get an authentication token for the Github App specific to an installation
    fn authentication_token(&self, now: Option<Timestamp>) -> Result<Secret, Error> {
        let now = now.unwrap_or_else(Timestamp::now);

        {
            let guard = self.token.read().unwrap();
            if let Some(cache) = &*guard
                && !cache.is_expired()
            {
                return Ok(cache.secret.clone());
            }
        }

        // Grab the lock now so that only one cache update occurs
        let mut guard = self.token.write().unwrap();

        let issued_at = now - SignedDuration::from_secs(CLOCK_DRIFT_OFFSET_SECONDS);
        let expire_at = now + SignedDuration::from_secs(TOKEN_DURATION_SECONDS);

        let claims: Claims<(), &str> = Claims {
            registered: RegisteredClaims {
                issuer: Some(&self.app_id),
                issued_at: Some(issued_at),
                expiration: Some(expire_at),
                ..Default::default()
            },
            claims: (),
        };

        let jwt = Token::compact((), claims);
        let algorihm: rsa::pkcs1v15::SigningKey<Sha256> =
            rsa::pkcs1v15::SigningKey::new((*self.secret).clone());
        let token =
            jwt.sign::<rsa::pkcs1v15::SigningKey<Sha256>, rsa::pkcs1v15::Signature>(&algorihm)?;

        let encoded_token: Secret = token.rendered()?.into();
        tracing::debug!(app = self.app_id, "Created a new Github App",);
        *guard = Some(TokenCache {
            secret: encoded_token.clone(),
            expires: expire_at - SignedDuration::from_secs(CLOCK_DRIFT_OFFSET_SECONDS),
        });

        Ok(encoded_token)
    }
}

#[async_trait]
impl TokenSource for GithubApp {
    #[tracing::instrument(level = "debug", skip(self, scope))]
    async fn installation_token(
        &self,
        owner: &str,
        scope: &TokenScope,
    ) -> Result<InstallationAccess, Error> {
        let key = owner.to_ascii_lowercase();
        let known = self.installation_ids.lock().unwrap().get(&key).copied();
        if let Some(id) = known {
            match self.mint(id, scope).await {
                // The App may have been installed again, under a new ID.
                Err(error) if error.is_not_found() => {
                    self.installation_ids.lock().unwrap().remove(&key);
                }
                result => return result,
            }
        }

        let id = self
            .installations()
            .await?
            .into_iter()
            .find(|installation| installation.account.login.eq_ignore_ascii_case(owner))
            .map(|installation| installation.id)
            .ok_or_else(|| Error::NotInstalled {
                owner: owner.to_owned(),
            })?;
        self.installation_ids.lock().unwrap().insert(key, id);
        self.mint(id, scope).await
    }

    fn transport(&self) -> Transport {
        self.transport.clone()
    }
}

#[cfg(test)]
pub(crate) mod tests {

    use rsa::pkcs8::DecodePrivateKey;

    use super::*;

    impl GithubApp {
        pub(crate) fn test() -> Self {
            let key = include_bytes!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test/rsa-2048-private-key.pk8"
            ));

            GithubApp::new(
                "1235".into(),
                Arc::new(rsa::PrivateKey::from_pkcs8_der(key).unwrap()),
            )
        }

        pub(crate) fn test_jwt(&self) -> Secret {
            self.authentication_token(None).unwrap()
        }
    }

    #[test]
    fn create_authentication_token() {
        let now: Timestamp = "2014-07-08T09:10:11Z".parse().unwrap();
        let app = GithubApp::test();

        let token = app.authentication_token(Some(now)).unwrap();
        assert_eq!(
            token.revealed(),
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/test/expected_token.txt"
            ))
            .trim()
        )
    }
}
