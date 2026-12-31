//! Access 1Password secrets via the 1Password Connect API
//!
//! This requires a running instance of 1Passowrd Connect, which can be set up via docker.

mod client;
pub mod models;
mod secrets;

use api_client::Secret;
pub use client::{OnePassword, OnePasswordError};
use http::Uri;
pub use secrets::{SecretManager, SecretsError};
use serde::Deserialize;

/// Configuration for a 1Password Connect client
#[derive(Debug, Clone, Deserialize)]
pub struct ClientConfig {
    /// The secret token used to authenticate
    pub token: Secret,

    /// The host URI for 1Password connect
    #[serde(with = "api_client::uri::serde")]
    pub host: Uri,
}

/// Configuration for 1Password secrets management
///
/// `token` and `host` are either both set, or both absent. If both are absent, the client
/// comes from the environment when the [`SecretManager`] is built. Setting only one of them, or
/// an invalid `host`, is a deserialization error.
#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawOnePasswordConfig")]
pub struct OnePasswordConfig {
    /// Configuration of the 1Password Client
    pub client: Option<ClientConfig>,

    /// The name of the primary vault to search for secrets
    pub vault: String,
}

/// The fields of [`OnePasswordConfig`] as they appear in a config file.
///
/// The client fields are flattened into the same table as `vault`, so they are read as plain
/// optional values and checked together in [`TryFrom`]. Unknown keys are ignored, because this
/// type is flattened into the callers' own config structs.
#[derive(Deserialize)]
struct RawOnePasswordConfig {
    token: Option<Secret>,
    host: Option<String>,
    vault: String,
}

impl TryFrom<RawOnePasswordConfig> for OnePasswordConfig {
    type Error = String;

    fn try_from(raw: RawOnePasswordConfig) -> Result<Self, Self::Error> {
        let client = match (raw.token, raw.host) {
            (Some(token), Some(host)) => {
                let host = host
                    .parse::<Uri>()
                    .map_err(|error| format!("onepassword `host` is not a valid URI: {error}"))?;
                Some(ClientConfig { token, host })
            }
            (None, None) => None,
            (Some(_), None) => {
                return Err("onepassword `token` is set, but `host` is missing".into());
            }
            (None, Some(_)) => {
                return Err("onepassword `host` is set, but `token` is missing".into());
            }
        };

        Ok(Self {
            client,
            vault: raw.vault,
        })
    }
}

/// Create a new secret manager from the configuration.
///
/// Without a client in the config, the host and token come from the environment, and the vault
/// is `config.vault`.
pub async fn secret_manager(config: &OnePasswordConfig) -> Result<SecretManager, OnePasswordError> {
    let (host, token) = match config.client.as_ref() {
        Some(client) => (client.host.clone(), client.token.clone()),
        None => {
            let client = ClientConfig::from_environment()?;
            (client.host, client.token)
        }
    };

    SecretManager::new(host, token, &config.vault).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse(value: serde_json::Value) -> Result<OnePasswordConfig, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn config_with_token_and_host_has_a_client() {
        let config = parse(json!({
            "token": "sekrit",
            "host": "http://localhost:8080",
            "vault": "Team",
            "unrelated": true,
        }))
        .unwrap();

        let client = config.client.unwrap();
        assert_eq!(client.host.to_string(), "http://localhost:8080/");
        assert_eq!(config.vault, "Team");
    }

    #[test]
    fn config_with_neither_token_nor_host_has_no_client() {
        let config = parse(json!({ "vault": "Team" })).unwrap();
        assert!(config.client.is_none());
        assert_eq!(config.vault, "Team");
    }

    #[test]
    fn config_with_only_one_of_token_or_host_is_an_error() {
        let only_token = parse(json!({ "token": "sekrit", "vault": "Team" })).unwrap_err();
        assert!(only_token.to_string().contains("`host` is missing"));
        assert!(!only_token.to_string().contains("sekrit"));

        let only_host =
            parse(json!({ "host": "http://localhost:8080", "vault": "Team" })).unwrap_err();
        assert!(only_host.to_string().contains("`token` is missing"));
    }

    #[test]
    fn misspelled_host_key_is_an_error_when_the_token_is_set() {
        let error = parse(json!({
            "token": "sekrit",
            "hots": "http://localhost:8080",
            "vault": "Team",
        }))
        .unwrap_err();
        assert!(error.to_string().contains("`host` is missing"));
        assert!(!error.to_string().contains("sekrit"));
    }

    #[test]
    fn unparseable_host_is_an_error_without_leaking_the_token() {
        let error = parse(json!({
            "token": "sekrit",
            "host": "not a uri",
            "vault": "Team",
        }))
        .unwrap_err();
        assert!(error.to_string().contains("not a valid URI"));
        assert!(!error.to_string().contains("sekrit"));
    }

    #[test]
    fn config_flattens_into_a_containing_struct() {
        #[derive(Deserialize)]
        struct Parent {
            name: String,
            #[serde(flatten)]
            secrets: OnePasswordConfig,
        }

        let parent: Parent = serde_json::from_value(json!({
            "name": "storage",
            "token": "sekrit",
            "host": "http://localhost:8080",
            "vault": "Team",
        }))
        .unwrap();

        assert_eq!(parent.name, "storage");
        assert!(parent.secrets.client.is_some());
        assert_eq!(parent.secrets.vault, "Team");
    }
}
