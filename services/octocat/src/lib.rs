//! Simple client for using oAuth applications with the Github API.

use std::fmt;
use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::{Arc, RwLock};

use api_client::response::ResponseBodyExt;
use api_client::{ApiClient, RequestExt, Secret};

use http::HeaderValue;
use hyperdriver::client::conn::transport::tcp::TcpTransportConfig;
use hyperdriver::service::ServiceExt as _;
use jaws::claims::{Claims, RegisteredClaims};
use jaws::crypto::{rsa, signature};
use jaws::token::{Token, TokenFormattingError, TokenSigningError};
use jiff::{SignedDuration, Timestamp};

use http::header;
use hyperdriver::{Body, Client};
use models::InstallationAccess;
use rsa::sha2::Sha256;
use thiserror::Error;

pub mod config;
pub mod models;

pub use crate::config::{GithubAppConfig, GithubAppKey};

const CLOCK_DRIFT_OFFSET_SECONDS: i64 = 60;
const TOKEN_DURATION_SECONDS: i64 = 5 * 60;
const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const GITHUB_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITHUB_API_VERSION_HEADER: &str = "X-GitHub-Api-Version";
const GITHUB_BASE: &str = "https://api.github.com/";
const GITHUB_LIST_INSTALLATIONS: &str = "https://api.github.com/app/installations";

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
    async fn from_response(response: http::Response<Body>) -> Self {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        Self { status, body }
    }
}

/// Where the credentials helper keeps the state it needs to undo its changes.
struct GithubCredentialHelperSettings {
    /// The file holding the token, read by git's `credential-store`.
    credentials: PathBuf,
    /// Directories created to hold `credentials`, shallowest first.
    created_dirs: Vec<PathBuf>,
    /// Every `credential.helper` value before we replaced them, in order.
    existing_global_setting: Vec<String>,
    /// A global git config file to use instead of the user's. Only tests set this.
    git_config_global: Option<PathBuf>,
}

/// A guard that points git's global `credential.helper` at a file holding a
/// token. Dropping it restores the previous helpers and deletes the file.
///
/// Cleanup runs git synchronously, so `drop` blocks the current thread for as
/// long as those commands take. Restoring removes every `credential.helper`
/// value and re-adds the original ones, so a helper that someone adds while the
/// guard is alive is removed too. Two guards alive at once overwrite each
/// other's settings. If the process is killed before the guard is dropped, the
/// token file and the changed config are left behind. Neither case is handled.
pub struct GithubCredentialsHelper {
    settings: GithubCredentialHelperSettings,
}

/// Build a `git` command. When `git_config_global` is set, git reads and writes
/// that file as its global config.
fn git(git_config_global: Option<&Path>) -> Command {
    let mut command = Command::new("git");
    if let Some(path) = git_config_global {
        command.env("GIT_CONFIG_GLOBAL", path);
    }
    command
}

/// Run git and return its output. An exit code in `allowed` counts as success
/// too. Any other failure is an error that carries stderr, but not the args,
/// so a token that is passed as an argument never appears in it.
fn run_git(
    git_config_global: Option<&Path>,
    action: &'static str,
    args: &[&str],
    allowed: &[i32],
) -> Result<Output, Error> {
    let output = git(git_config_global).args(args).output()?;
    let accepted = output.status.success()
        || output
            .status
            .code()
            .is_some_and(|code| allowed.contains(&code));
    if accepted {
        Ok(output)
    } else {
        Err(Error::GitCommand {
            action,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        })
    }
}

/// Read every `credential.helper` value in the global config, in order.
fn read_helpers(git_config_global: Option<&Path>) -> Result<Vec<String>, Error> {
    // Exit code 1 means the key is unset. Any other failure is an error.
    let output = run_git(
        git_config_global,
        "reading credential.helper",
        &[
            "config",
            "--global",
            "--null",
            "--get-all",
            "credential.helper",
        ],
        &[1],
    )?;
    if output.status.code() == Some(1) {
        return Ok(Vec::new());
    }

    // With --null every value ends in a NUL byte, so an empty value is an empty
    // piece and is kept. Git treats an empty helper as a reset of the list.
    Ok(String::from_utf8(output.stdout)?
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}

/// The `credential.helper` value that makes git read the file at `path`. Git
/// runs helpers through a shell, so the path is single-quoted.
fn store_helper(path: &Path) -> Result<String, Error> {
    let text = path
        .to_str()
        .ok_or_else(|| Error::InvalidPath(path.to_path_buf()))?;
    Ok(format!("store --file '{}'", text.replace('\'', r"'\''")))
}

/// Create the directories above `path` that don't exist yet, with mode 0700.
/// Each one is recorded in `created` as soon as it exists, so that a failure
/// part way through can still be cleaned up.
fn create_parent_dirs(path: &Path, created: &mut Vec<PathBuf>) -> io::Result<()> {
    let mut missing = Vec::new();
    let mut ancestor = path.parent();
    while let Some(dir) = ancestor {
        if dir.as_os_str().is_empty() || dir.exists() {
            break;
        }
        missing.push(dir);
        ancestor = dir.parent();
    }

    // Create the shallowest directory first, so each parent already exists.
    for dir in missing.into_iter().rev() {
        DirBuilder::new().mode(0o700).create(dir)?;
        created.push(dir.to_path_buf());
    }
    Ok(())
}

/// Write `contents` to `path` with mode 0600. An existing file is restricted
/// before anything is written to it, so the token is never in a file that
/// other users can read.
fn write_token(path: &Path, contents: &str) -> io::Result<()> {
    let mut file = match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let file = OpenOptions::new().write(true).open(path)?;
            file.set_permissions(Permissions::from_mode(0o600))?;
            file.set_len(0)?;
            file
        }
        Err(error) => return Err(error),
    };
    file.write_all(contents.as_bytes())
}

impl GithubCredentialHelperSettings {
    /// Create the token file and point the global `credential.helper` at it.
    /// The caller removes the file if this fails. A failed `--replace-all`
    /// leaves the config as it was, because git writes it through a lock file.
    fn write_and_point(&mut self, contents: &str, helper: &str) -> Result<(), Error> {
        create_parent_dirs(&self.credentials, &mut self.created_dirs)?;
        write_token(&self.credentials, contents)?;
        run_git(
            self.git_config_global.as_deref(),
            "setting credential.helper",
            &[
                "config",
                "--global",
                "--replace-all",
                "credential.helper",
                helper,
            ],
            &[],
        )?;
        Ok(())
    }

    /// Replace the global `credential.helper` values with the originals.
    fn restore_config(&self) -> Result<(), Error> {
        let git_config = self.git_config_global.as_deref();
        // Exit code 5 means the key is already unset, which is what we want.
        run_git(
            git_config,
            "removing credential.helper",
            &["config", "--global", "--unset-all", "credential.helper"],
            &[5],
        )?;
        for value in &self.existing_global_setting {
            run_git(
                git_config,
                "restoring credential.helper",
                &[
                    "config",
                    "--global",
                    "--add",
                    "credential.helper",
                    value.as_str(),
                ],
                &[],
            )?;
        }
        Ok(())
    }

    /// Delete the token file, then the directories we created for it, deepest
    /// first. Errors are logged and never returned.
    fn remove_credentials(&self) {
        match std::fs::remove_file(&self.credentials) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::error!(path = ?self.credentials, "Failed to remove github app git credentials: {}", error);
            }
        }

        for dir in self.created_dirs.iter().rev() {
            match std::fs::remove_dir(dir) {
                Ok(()) => {}
                // Something else is in the directory now, so it stays.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => {
                    tracing::error!(path = ?dir, "Failed to remove directory for github app git credentials: {}", error);
                }
            }
        }
    }
}

impl GithubCredentialsHelper {
    /// Set the current credentials to be used by git.
    ///
    /// The `credential.helper` values already in the global git config are read
    /// first, and they are restored when the returned guard is dropped. This
    /// call blocks the current thread while git runs.
    pub async fn new(path: impl Into<PathBuf>, credential: &Secret) -> Result<Self, Error> {
        Self::install(path.into(), credential, None)
    }

    /// Install the credential, reading and writing `git_config_global` as the
    /// global config when it is given.
    fn install(
        path: PathBuf,
        credential: &Secret,
        git_config_global: Option<PathBuf>,
    ) -> Result<Self, Error> {
        let helper = store_helper(&path)?;
        let existing_global_setting = read_helpers(git_config_global.as_deref())?;
        let contents = format!(
            "https://x-access-token:{}@github.com\n",
            credential.revealed()
        );

        let mut settings = GithubCredentialHelperSettings {
            credentials: path,
            created_dirs: Vec::new(),
            existing_global_setting,
            git_config_global,
        };

        if let Err(error) = settings.write_and_point(&contents, &helper) {
            settings.remove_credentials();
            return Err(error);
        }

        Ok(Self { settings })
    }
}

impl fmt::Debug for GithubCredentialsHelper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GithubCredentialsHelper")
            .field("credentials", &self.settings.credentials)
            .field(
                "existing_global_setting",
                &self.settings.existing_global_setting,
            )
            .finish()
    }
}

impl Drop for GithubCredentialsHelper {
    fn drop(&mut self) {
        if let Err(error) = self.settings.restore_config() {
            tracing::error!(
                existing_global_setting = ?self.settings.existing_global_setting,
                "Failed to restore git credential.helper: {}",
                error
            );
        }
        self.settings.remove_credentials();
    }
}

/// A Github client that can be used to make requests against the Github API
/// using an oAuth application and a specific installation.
#[derive(Debug, Clone)]
pub struct GithubClient {
    app: GithubApp,
    client: ApiClient<InstallationAccess>,
    id: u64,
}

impl GithubClient {
    fn new(
        app: GithubApp,
        client: hyperdriver::client::SharedClientService<Body, Body>,
        installation: InstallationAccess,
        id: u64,
    ) -> Self {
        Self {
            app,
            client: ApiClient::new_with_inner_service(
                GITHUB_BASE.parse().unwrap(),
                installation,
                client,
            ),
            id,
        }
    }

    fn from_app(app: GithubApp, installation: InstallationAccess, id: u64) -> Self {
        let client = app.client.clone();
        Self::new(app, client, installation, id)
    }

    /// Build a GET request against a Github endpoint.
    pub fn get(&self, endpoint: &str) -> api_client::RequestBuilder {
        self.client.get(endpoint).version(http::Version::HTTP_2)
    }

    /// Build a POST request against a Github endpoint.
    pub fn post(&self, endpoint: &str) -> api_client::RequestBuilder {
        self.client.post(endpoint).version(http::Version::HTTP_2)
    }

    /// Check if the authentication token is expired.
    pub fn is_expired(&self) -> bool {
        self.client.auth().is_expired()
    }

    /// Get the authentication token.
    pub fn token(&self) -> Secret {
        self.client.auth().token.clone()
    }

    /// Access the inner API Client
    pub fn api_client(&self) -> &ApiClient<InstallationAccess> {
        &self.client
    }

    /// Set up git credentials for this installation with a token.
    pub async fn install_credentials(&self) -> Result<GithubCredentialsHelper, Error> {
        let path = format!("/etc/octocat/credentials/{}", self.id);
        GithubCredentialsHelper::new(path, &self.token()).await
    }

    /// refresh the authentication token.
    pub async fn refresh(&self) -> Result<(), Error> {
        let installation = self.app.installation_token(self.id).await?;
        self.client.refresh_auth(installation);
        Ok(())
    }
}

#[derive(Debug)]
struct TokenCache {
    secret: Secret,
    expires: Timestamp,
}

impl TokenCache {
    fn new(secret: Secret, expires: Timestamp) -> Self {
        Self { secret, expires }
    }

    fn is_expired(&self) -> bool {
        self.expires < Timestamp::now()
    }
}

/// A Github App client that can be used to authenticate and make requests against the Github API.
///
/// This represents the high level oAuth application, not an individual installation.
#[derive(Debug, Clone)]
pub struct GithubApp {
    app_id: String,
    secret: Arc<rsa::PrivateKey>,
    token: Arc<RwLock<Option<TokenCache>>>,
    client: hyperdriver::client::SharedClientService<Body, Body>,
}

impl GithubApp {
    /// Create a new Github App client
    pub fn new(app_id: String, secret: Arc<rsa::PrivateKey>) -> Self {
        let mut tcp = TcpTransportConfig::default();
        tcp.connect_timeout = Some(CONNECT_TIMEOUT);

        let client = Client::builder()
            .layer(
                tower_http::set_header::SetRequestHeaderLayer::if_not_present(
                    header::ACCEPT,
                    GITHUB_ACCEPT.parse::<HeaderValue>().unwrap(),
                ),
            )
            .layer(
                tower_http::set_header::SetRequestHeaderLayer::if_not_present(
                    GITHUB_API_VERSION_HEADER.parse().unwrap(),
                    GITHUB_API_VERSION.parse::<HeaderValue>().unwrap(),
                ),
            )
            .with_tcp(tcp)
            .with_default_tls()
            .with_auto_http()
            .with_user_agent("alexrudy/octocat/0.1.0".to_owned())
            .with_timeout(TIMEOUT)
            .build_service();

        Self {
            app_id,
            secret,
            token: Default::default(),
            client,
        }
    }

    /// List all installations for this app
    pub async fn installations(&self) -> Result<Vec<crate::models::Installation>, Error> {
        let req = http::Request::get(GITHUB_LIST_INSTALLATIONS)
            .version(http::Version::HTTP_2)
            .bearer_auth(self.authentication_token(None)?.revealed())
            .body(Body::empty())
            .unwrap();

        let resp = self.client.clone().oneshot(req).await?;

        if !resp.status().is_success() {
            let error = ResponseError::from_response(resp).await;
            return Err(Error::Response(error));
        }

        let contents: Vec<crate::models::Installation> = resp.json().await.map_err(Error::Body)?;

        tracing::debug!(app = self.app_id, "Found {} installations", contents.len());

        Ok(contents)
    }

    /// Get an authentication token for an installation
    pub(crate) async fn installation_token(
        &self,
        installation_id: u64,
    ) -> Result<InstallationAccess, Error> {
        let req = http::Request::post(format!(
            "https://api.github.com/app/installations/{installation_id}/access_tokens"
        ))
        .version(http::Version::HTTP_2)
        .bearer_auth(self.authentication_token(None)?.revealed())
        .body(Body::empty())
        .unwrap();

        let resp = self.client.clone().oneshot(req).await?;

        if !resp.status().is_success() {
            let error = ResponseError::from_response(resp).await;
            return Err(Error::Response(error));
        }

        let body = resp.text().await.map_err(Error::Body)?;
        let access: InstallationAccess = serde_json::from_str(&body)?;
        tracing::debug!(
            expires=%access.expires_at,
            id=%installation_id,
            "Got authentication token for installation",
        );
        Ok(access)
    }

    /// Get a github client with an installation token for a repository.
    #[tracing::instrument(level = "trace", skip(self))]
    pub async fn installation_for_repo(
        self,
        user: &str,
        repository: &str,
    ) -> Result<GithubClient, Error> {
        let req = http::Request::get(format!(
            "https://api.github.com/repos/{user}/{repository}/installation"
        ))
        .version(http::Version::HTTP_2)
        .bearer_auth(self.authentication_token(None)?.revealed())
        .body(Body::empty())
        .unwrap();

        let resp = self.client.clone().oneshot(req).await?;

        if !resp.status().is_success() {
            let error = ResponseError::from_response(resp).await;
            return Err(Error::Response(error));
        }

        let body = resp.text().await.map_err(Error::Body)?;
        let installation: crate::models::Installation = serde_json::from_str(&body)?;
        tracing::debug!(id=%installation.id, "Got installation for repo {user}/{repository}");

        let token = self.installation_token(installation.id).await?;

        Ok(GithubClient::from_app(self, token, installation.id))
    }

    /// Get a github client with an installation token.
    #[tracing::instrument(level = "debug", skip(self))]
    pub async fn installation(self, installation_id: u64) -> Result<GithubClient, Error> {
        let access = self.installation_token(installation_id).await?;
        Ok(GithubClient::from_app(self, access, installation_id))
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
        let cache = TokenCache::new(
            encoded_token.clone(),
            expire_at - SignedDuration::from_secs(CLOCK_DRIFT_OFFSET_SECONDS),
        );
        *guard = Some(cache);

        Ok(encoded_token)
    }
}

#[cfg(test)]
mod tests {

    use rsa::pkcs8::DecodePrivateKey;

    use super::*;

    impl GithubApp {
        fn test() -> Self {
            let key = {
                include_bytes!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/test/rsa-2048-private-key.pk8"
                ))
            };

            GithubApp {
                app_id: "1235".into(),
                secret: Arc::new(rsa::PrivateKey::from_pkcs8_der(key).unwrap()),
                token: Default::default(),
                client: Client::builder()
                    .with_auto_http()
                    .with_tcp(Default::default())
                    .build_service(),
            }
        }
    }

    /// A writer that appends everything tracing emits to a shared buffer.
    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn authentication_token_is_not_logged_at_trace() {
        let now: Timestamp = "2014-07-08T09:10:11Z".parse().unwrap();
        let app = GithubApp::test();

        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer({
                let logs = logs.clone();
                move || logs.clone()
            })
            .finish();

        // Tracing caches whether a log callsite is enabled for the whole process, using the
        // subscriber of whichever thread reaches it first. A subscriber scoped to this thread
        // can lose that race to another test and capture nothing, so install it globally, then
        // recompute any callsites which were cached before it was in place.
        tracing::subscriber::set_global_default(subscriber).unwrap();
        tracing::callsite::rebuild_interest_cache();

        let token = GithubApp::authentication_token(&app, Some(now)).unwrap();

        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        // Make sure the subscriber actually saw the events, so the absence check means something.
        // Don't print `output` in either failure message: it could carry the JWT.
        assert!(
            output.contains("Created a new Github App"),
            "the subscriber did not capture the expected debug event"
        );
        assert!(
            !output.contains(token.revealed()),
            "the signed app JWT was written to the trace logs"
        );
    }

    #[test]
    fn create_authentication_token() {
        let now: Timestamp = "2014-07-08T09:10:11Z".parse().unwrap();
        let app = GithubApp::test();

        let token = GithubApp::authentication_token(&app, Some(now)).unwrap();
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

#[cfg(test)]
mod credential_helper_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const TOKEN: &str = "ghs_test_token";

    /// A temporary directory with its own global git config, so the tests
    /// never touch the user's.
    struct Sandbox {
        dir: tempfile::TempDir,
    }

    impl Sandbox {
        fn new(config: &str) -> Self {
            let sandbox = Self {
                dir: tempfile::tempdir().unwrap(),
            };
            std::fs::write(sandbox.config(), config).unwrap();
            sandbox
        }

        fn config(&self) -> PathBuf {
            self.dir.path().join("gitconfig")
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn install(&self, path: PathBuf) -> Result<GithubCredentialsHelper, Error> {
            GithubCredentialsHelper::install(path, &Secret::from(TOKEN), Some(self.config()))
        }
    }

    /// The `credential.helper` values in a config file, in order.
    fn helpers(config: &Path) -> Vec<String> {
        let output = Command::new("git")
            .args(["config", "--file"])
            .arg(config)
            .args(["--null", "--get-all", "credential.helper"])
            .output()
            .unwrap();
        if output.status.code() == Some(1) {
            return Vec::new();
        }
        String::from_utf8(output.stdout)
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect()
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn no_previous_helper_is_unset_after_drop() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(
            helpers(&sandbox.config()),
            vec![format!("store --file '{}'", token.display())]
        );
        drop(guard);

        assert!(helpers(&sandbox.config()).is_empty());
        assert!(!token.exists());
    }

    #[test]
    fn one_previous_helper_is_restored() {
        let sandbox = Sandbox::new("[credential]\n\thelper = osxkeychain\n");

        let guard = sandbox.install(sandbox.path("token")).unwrap();
        assert_eq!(helpers(&sandbox.config()).len(), 1);
        drop(guard);

        assert_eq!(helpers(&sandbox.config()), vec!["osxkeychain"]);
    }

    #[test]
    fn several_previous_helpers_are_restored_in_order_including_empty() {
        let sandbox = Sandbox::new(
            "[credential]\n\thelper =\n\thelper = cache\n\thelper = !/bin/helper --flag\n",
        );
        let original = vec![
            String::new(),
            "cache".to_owned(),
            "!/bin/helper --flag".to_owned(),
        ];
        assert_eq!(helpers(&sandbox.config()), original);

        let guard = sandbox.install(sandbox.path("token")).unwrap();
        assert_eq!(helpers(&sandbox.config()).len(), 1);
        drop(guard);

        assert_eq!(helpers(&sandbox.config()), original);
    }

    #[test]
    fn token_file_is_removed_when_runtime_is_dropped_right_after() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let config = sandbox.config();
        let path = token.clone();

        let guard = runtime
            .block_on(async move {
                GithubCredentialsHelper::install(path, &Secret::from(TOKEN), Some(config))
            })
            .unwrap();
        assert!(token.exists());

        drop(runtime);
        drop(guard);

        assert!(!token.exists());
        assert!(helpers(&sandbox.config()).is_empty());
    }

    #[test]
    fn token_file_is_private_from_creation() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&token), 0o600);
        assert_eq!(
            std::fs::read_to_string(&token).unwrap(),
            format!("https://x-access-token:{TOKEN}@github.com\n")
        );
        drop(guard);
    }

    #[test]
    fn existing_world_readable_file_is_restricted_before_writing() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("token");
        std::fs::write(&token, "stale contents that are longer than the token").unwrap();
        std::fs::set_permissions(&token, Permissions::from_mode(0o644)).unwrap();

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&token), 0o600);
        assert_eq!(
            std::fs::read_to_string(&token).unwrap(),
            format!("https://x-access-token:{TOKEN}@github.com\n")
        );
        drop(guard);
        assert!(!token.exists());
    }

    #[test]
    fn failed_git_command_is_an_error_and_leaves_no_token_file() {
        let malformed = "[credential\n";
        let sandbox = Sandbox::new(malformed);
        let token = sandbox.path("token");

        let error = sandbox
            .install(token.clone())
            .expect_err("a malformed config must fail");

        assert!(matches!(error, Error::GitCommand { .. }), "{error:?}");
        assert!(!error.to_string().contains(TOKEN));
        assert!(!token.exists());
        assert_eq!(
            std::fs::read_to_string(sandbox.config()).unwrap(),
            malformed
        );
    }

    #[test]
    fn path_with_space_is_quoted_for_the_shell() {
        let sandbox = Sandbox::new("");
        let token = sandbox.path("with space").join("token");

        let guard = sandbox.install(token.clone()).unwrap();

        // Git runs the helper through a shell, so this only works if the
        // path survives the shell.
        let output = Command::new("git")
            .args(["credential", "fill"])
            .env("GIT_CONFIG_GLOBAL", sandbox.config())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"protocol=https\nhost=github.com\n\n")?;
                child.wait_with_output()
            })
            .unwrap();
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(&format!("password={TOKEN}")),
            "git did not read the token: {:?}",
            String::from_utf8_lossy(&output.stdout)
        );

        drop(guard);
        assert!(!token.exists());
        assert!(!sandbox.path("with space").exists());
    }

    #[test]
    fn missing_parent_directories_are_created_private_and_removed() {
        let sandbox = Sandbox::new("");
        let outer = sandbox.path("etc-like");
        let token = outer.join("octocat").join("credentials").join("1");

        let guard = sandbox.install(token.clone()).unwrap();
        assert_eq!(mode(&outer), 0o700);
        assert_eq!(mode(&outer.join("octocat")), 0o700);
        assert_eq!(mode(&outer.join("octocat").join("credentials")), 0o700);
        assert_eq!(mode(&token), 0o600);
        drop(guard);

        assert!(!token.exists());
        assert!(!outer.exists());
        assert!(sandbox.dir.path().exists());
    }
}
