use std::{borrow::Cow, str::Utf8Error};

use api_client::Secret;
use thiserror::Error;
use url::Url;

use crate::{
    OnePassword,
    client::{Kind, OnePasswordError},
    models::{items::Item, vaults::Vault},
};

const HOST: &str = "OP_CONNECT_HOST";
const TOKEN: &str = "OP_CONNECT_TOKEN";
const VAULT: &str = "OP_CONNECT_VAULT";

/// A manager for accessing 1Password connect items by URI
#[derive(Debug, Clone)]
pub struct SecretManager {
    client: Vault,
}

fn read_env_var(name: &str) -> Result<String, OnePasswordError> {
    let value = std::env::var(name).map_err(|_| {
        OnePasswordError::Configuration(format!("Environment variable {name} not found!"))
    })?;

    if value.is_empty() {
        return Err(OnePasswordError::Configuration(format!(
            "Environment variable {name} is empty!"
        )));
    }

    Ok(value)
}

fn percent_decode(text: &str) -> Result<Cow<'_, str>, Utf8Error> {
    percent_encoding::percent_decode(text.as_bytes()).decode_utf8()
}

impl crate::OnePasswordConfig {
    /// Create a new 1Password configuration from environment variables.
    pub fn from_environment() -> Result<Self, OnePasswordError> {
        let client = crate::ClientConfig::from_environment()?;
        let vault = read_env_var(VAULT)?;

        Ok(Self {
            client: Some(client),
            vault,
        })
    }
}

impl crate::ClientConfig {
    /// Construct a client config from the cannonical environment variables.
    pub fn from_environment() -> Result<Self, OnePasswordError> {
        let host: http::Uri = read_env_var(HOST)?.parse().map_err(|_| {
            OnePasswordError::Configuration(format!("Environment variable {HOST} not a URL!"))
        })?;

        let token = read_env_var(TOKEN)?;

        Ok(Self {
            token: token.into(),
            host,
        })
    }
}

#[derive(Debug, Error)]
pub enum InvalidSecretUrl {
    #[error("Unexpected URL scheme, expected op://")]
    UnexpectedScheme,

    #[error("Missing path segments (must have at least op://<vault>/<item>/<field>")]
    MissingPathSegments,

    #[error("The URL host component is missing (it should be the name of the 1Password vault)")]
    MissingVault,

    #[error("The percent decoding of {field} yeilded non-utf-8 characters")]
    Utf8Error { field: &'static str },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretReference<'s> {
    vault: Cow<'s, str>,
    item: Cow<'s, str>,
    section: Option<Cow<'s, str>>,
    field: Cow<'s, str>,
}

impl<'s> SecretReference<'s> {
    pub fn parse(url: &'s Url) -> Result<SecretReference<'s>, InvalidSecretUrl> {
        if url.scheme() != "op" {
            return Err(InvalidSecretUrl::UnexpectedScheme);
        }

        if url.path_segments().map(|c| c.count()).unwrap_or(0) < 2 {
            return Err(InvalidSecretUrl::MissingPathSegments);
        }

        let vault = url.host_str().ok_or(InvalidSecretUrl::MissingVault)?;
        let vault =
            percent_decode(vault).map_err(|_| InvalidSecretUrl::Utf8Error { field: "vault" })?;

        let mut segments = url
            .path_segments()
            .ok_or(InvalidSecretUrl::MissingPathSegments)?;

        let item = percent_decode(segments.next().unwrap())
            .map_err(|_| InvalidSecretUrl::Utf8Error { field: "name" })?;
        let field = percent_decode(segments.next_back().unwrap())
            .map_err(|_| InvalidSecretUrl::Utf8Error { field: "field" })?;
        let section = segments
            .next()
            .map(percent_decode)
            .transpose()
            .map_err(|_| InvalidSecretUrl::Utf8Error { field: "section" })?;

        tracing::trace!(%vault, %item, section=%section.as_deref().unwrap_or("-"), %field, "Decoded op:// URL");

        Ok(Self {
            vault,
            item,
            section,
            field,
        })
    }
}

impl SecretManager {
    /// Construct and connect a new 1Password Secrets manager
    pub async fn new(
        host: http::Uri,
        token: Secret,
        vault: &str,
    ) -> Result<Self, OnePasswordError> {
        let client = OnePassword::new(host, token);

        let vault = client.get_vault(vault).await?;

        Ok(Self { client: vault })
    }

    /// Access the inner API Client
    pub fn api_client(
        &self,
    ) -> &api_client::ApiClient<crate::client::OnePasswordApiAuthentication> {
        self.client.api_client()
    }

    /// Construct a 1Password Secrets Manager from environment variables
    pub async fn new_from_environmnet() -> Result<Self, OnePasswordError> {
        let host: http::Uri = read_env_var(HOST)?.parse().map_err(|_| {
            OnePasswordError::Configuration(format!("Environment variable {HOST} is not a URL!"))
        })?;

        let token = read_env_var(TOKEN)?;
        let vault = read_env_var(VAULT)?;

        Self::new(host, token.into(), &vault).await
    }

    /// Get a 1password secret by looking it up by URI (in the same formate the command line uses)
    pub async fn get<U: Into<Url>>(&self, address: U) -> Result<Secret, SecretsError> {
        let url: Url = address.into();

        let reference = SecretReference::parse(&url).map_err(|error| SecretsError {
            kind: Box::new(SecretsErrorKind::InvalidUrl(error)),
            url: url.clone(),
        })?;

        self.get_reference(&reference, &url).await
    }

    async fn get_reference(
        &self,
        reference: &SecretReference<'_>,
        url: &Url,
    ) -> Result<Secret, SecretsError> {
        let lookup: Result<Secret, SecretsErrorKind> = async {
            self.check_vault(&reference.vault)?;

            if let Some(section) = &reference.section {
                self.get_by_section_field(&reference.item, section, &reference.field)
                    .await
            } else {
                self.get_by_field(&reference.item, &reference.field).await
            }
        }
        .await;

        lookup.map_err(|error| SecretsError {
            kind: Box::new(error),
            url: url.clone(),
        })
    }

    /// Check that a reference's vault is the one this manager was built for. The vault may be
    /// named by its name (ASCII case-insensitive, as the `op` CLI does) or by its exact ID.
    fn check_vault(&self, requested: &str) -> Result<(), SecretsErrorKind> {
        let configured = self.client.name();
        if requested.eq_ignore_ascii_case(configured) || requested == &*self.client.id {
            Ok(())
        } else {
            Err(SecretsErrorKind::VaultMismatch {
                requested: requested.into(),
                configured: configured.into(),
            })
        }
    }

    async fn get_item(&self, name: &str) -> Result<Item, OnePasswordError> {
        let mut items = self.client.get_items_by_name(name).await?;
        items.retain(|item| item.category.is_secret());
        let summary = match items.as_slice() {
            [] => {
                return Err(OnePasswordError::NotFound(
                    Kind::Item,
                    format!("{name} as secret"),
                ));
            }
            [summary] => summary,
            _ => return Err(OnePasswordError::MultipleFound(Kind::Item, name.into())),
        };

        self.client.get_item(&summary.id).await
    }

    /// Get a 1password secret by item name. Will take the first concealed, non-empty field
    /// in the item.
    pub async fn get_by_name(&self, name: &str) -> Result<Secret, OnePasswordError> {
        let item = self.get_item(name).await?;

        let field = item
            .concealed()
            .find(|f| f.value.is_some())
            .ok_or_else(|| OnePasswordError::NotFound(crate::client::Kind::Item, name.into()))?;

        Ok(field.value.clone().unwrap())
    }

    /// Get a specific field from a 1Password item.
    async fn get_by_field(&self, name: &str, field: &str) -> Result<Secret, SecretsErrorKind> {
        let item = self.get_item(name).await?;

        let field = item
            .fields()
            .find(|f| {
                f.label.as_deref().map(|s| s.to_ascii_lowercase())
                    == Some(field.to_ascii_lowercase())
            })
            .ok_or_else(|| SecretsErrorKind::NotFound(name.into()))?;

        field
            .value
            .clone()
            .ok_or_else(|| SecretsErrorKind::NotFound(name.into()))
    }

    /// Get a specific field in a specifci section of a 1password item.
    async fn get_by_section_field(
        &self,
        name: &str,
        section: &str,
        field: &str,
    ) -> Result<Secret, SecretsErrorKind> {
        let item = self.get_item(name).await?;

        let section = item
            .sections()
            .find(|s| {
                s.label()
                    .is_some_and(|title| title.eq_ignore_ascii_case(section))
            })
            .ok_or_else(|| SecretsErrorKind::NotFound(name.into()))?;

        let field = section
            .fields()
            .find(|f| {
                f.label.as_deref().map(|s| s.to_ascii_lowercase())
                    == Some(field.to_ascii_lowercase())
            })
            .ok_or_else(|| SecretsErrorKind::NotFound(name.into()))?;

        field
            .value
            .clone()
            .ok_or_else(|| SecretsErrorKind::NotFound(name.into()))
    }
}

impl From<Vault> for SecretManager {
    fn from(vault: Vault) -> Self {
        SecretManager { client: vault }
    }
}

/// An error while processing a secret
#[derive(Debug, thiserror::Error)]
pub enum SecretsErrorKind {
    /// The secret could not be found
    #[error("Secret {0} not found")]
    NotFound(String),

    /// The secret URL was not valid for the format 1Password expected
    #[error("Invalid URL {0}")]
    InvalidUrl(InvalidSecretUrl),

    /// The reference names a vault other than the one this secret manager is configured for.
    #[error(
        "Reference names vault {requested}, but the secret manager is configured for vault {configured}"
    )]
    VaultMismatch {
        /// The vault named in the reference
        requested: String,
        /// The vault this secret manager was configured with
        configured: String,
    },

    /// There was an error from the 1Passwort Client
    #[error(transparent)]
    OnePassword(#[from] OnePasswordError),
}

/// An error returned while processing a secret.
#[derive(Debug, thiserror::Error)]
#[error("Secret '{url}' error: {kind}")]
pub struct SecretsError {
    #[source]
    kind: Box<SecretsErrorKind>,
    url: Url,
}

impl SecretsError {
    /// Inner error type
    pub fn kind(&self) -> &SecretsErrorKind {
        &self.kind
    }

    /// URL of this secret
    pub fn url(&self) -> &Url {
        &self.url
    }
}

#[cfg(test)]
mod tests {
    use api_client::{ApiClient, mock::MockService};
    use serde_json::{Value, json};

    use super::*;
    use crate::client::OnePasswordApiAuthentication;
    use crate::models::vaults::{Vault, VaultSummary};

    const VAULT_ID: &str = "vault-id-123";

    /// A secret manager whose vault has the given name, answering requests from `mock`.
    fn manager(vault_name: &str, mock: MockService) -> SecretManager {
        let base: http::Uri = "http://localhost".parse().unwrap();
        let client = ApiClient::new_with_inner_service(
            base,
            OnePasswordApiAuthentication::new("token".into()),
            mock,
        );
        let summary = VaultSummary {
            id: VAULT_ID.into(),
            name: vault_name.into(),
        };
        SecretManager::from(Vault::new(summary, client))
    }

    fn item_summary(id: &str, category: &str, title: &str) -> Value {
        json!({ "id": id, "title": title, "category": category })
    }

    /// The full item, with one concealed field whose value identifies the item.
    fn item(id: &str) -> Value {
        json!({
            "id": id,
            "title": "db",
            "category": "LOGIN",
            "vault": { "id": VAULT_ID },
            "fields": [{
                "id": "pw",
                "type": "CONCEALED",
                "label": "password",
                "value": format!("secret-of-{id}"),
            }],
        })
    }

    /// A mock where the vault's item list is `summaries`, and each full item is served by id.
    fn mock_items(summaries: Value, items: &[&str]) -> MockService {
        let mut mock = MockService::new();
        mock.add(
            &format!("/v1/vaults/{VAULT_ID}/items"),
            http::StatusCode::OK,
            http::HeaderMap::new(),
            serde_json::to_vec(&summaries).unwrap(),
        );
        for id in items {
            mock.add(
                &format!("/v1/vaults/{VAULT_ID}/items/{id}"),
                http::StatusCode::OK,
                http::HeaderMap::new(),
                serde_json::to_vec(&item(id)).unwrap(),
            );
        }
        mock
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[tokio::test]
    async fn reference_vault_matches_by_name_case_insensitively_or_by_id() {
        let summaries = json!([item_summary("item-1", "LOGIN", "db")]);
        let manager = manager("Team Vault", mock_items(summaries, &["item-1"]));

        for text in [
            "op://Team%20Vault/db/password",
            "op://team%20vault/db/password",
            "op://TEAM%20VAULT/db/password",
            "op://vault-id-123/db/password",
        ] {
            let secret = manager.get(url(text)).await.unwrap_or_else(|error| {
                panic!("{text} should resolve, got {error}");
            });
            assert_eq!(secret.revealed(), "secret-of-item-1", "{text}");
        }
    }

    #[tokio::test]
    async fn reference_to_another_vault_is_an_error_and_sends_no_request() {
        // The mock has no responses configured, so any request would panic.
        let manager = manager("Team Vault", MockService::new());

        for text in ["op://Other/db/password", "op://VAULT-ID-123/db/password"] {
            let error = manager.get(url(text)).await.unwrap_err();
            match error.kind() {
                SecretsErrorKind::VaultMismatch {
                    requested,
                    configured,
                } => {
                    assert_eq!(configured, "Team Vault");
                    assert!(text.contains(requested.as_str()), "{text} vs {requested}");
                }
                other => panic!("{text}: expected VaultMismatch, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn duplicate_secret_titles_are_an_error() {
        let summaries = json!([
            item_summary("item-a", "LOGIN", "db"),
            item_summary("item-b", "API_CREDENTIAL", "db"),
        ]);
        let manager = manager("Team Vault", mock_items(summaries, &[]));

        let error = manager.get_by_name("db").await.unwrap_err();
        assert!(
            matches!(error, OnePasswordError::MultipleFound(Kind::Item, ref name) if name == "db"),
            "expected MultipleFound, got {error:?}"
        );
    }

    #[tokio::test]
    async fn one_secret_and_one_non_secret_with_the_same_title_resolves_to_the_secret() {
        let summaries = json!([
            item_summary("note", "PASSWORD", "db"),
            item_summary("item-1", "LOGIN", "db"),
        ]);
        // Only the secret item is fetched; the non-secret one is filtered out first.
        let manager = manager("Team Vault", mock_items(summaries, &["item-1"]));

        let secret = manager.get_by_name("db").await.unwrap();
        assert_eq!(secret.revealed(), "secret-of-item-1");
    }
}
