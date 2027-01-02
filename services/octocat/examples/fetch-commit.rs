//! Fetch a single commit from a repository using the Github API.

use std::sync::Arc;

use api_client::response::ResponseBodyExt as _;
use eyre::Report;
use jaws::crypto::rsa::{self, pkcs1::DecodeRsaPrivateKey};

#[tokio::main]
async fn main() -> eyre::Result<()> {
    tracing_subscriber::fmt::init();

    let key = {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.github/app-key.pem");

        let dst = tokio::fs::read_to_string(path).await?;
        rsa::PrivateKey::from_pkcs1_pem(&dst).expect("valid pkcs8 key")
    };

    let app = octocat::GithubApp::new(
        std::env::var("GITHUB_APP_ID").expect("GITHUB_APP_ID is set"),
        Arc::new(key),
    );

    let scope = octocat::TokenScope::full()
        .only_repositories(["emporium"])?
        .only_permissions(octocat::Permissions::new().with("contents", octocat::Access::Read))?;
    let client = octocat::GithubClient::new(app, "alexrudy", scope).await?;
    let commit = client
        .get(&format!(
            "repos/{}/{}/commits/{}",
            "alexrudy", "emporium", "d74404e711c1710fee5486ea680295bc93d44aee"
        ))
        .send()
        .await
        .map_err(|error| Report::msg(format!("Request error: {error}")))?
        .json::<octocat::models::Commit>()
        .await
        .map_err(|error| Report::msg(format!("Deserialize: {error}")))?;

    println!("{}", serde_json::to_string_pretty(&commit).unwrap());

    Ok(())
}
