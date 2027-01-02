//! Github API object models.

use api_client::{Authentication, RequestExt, Secret};
use http::HeaderValue;
use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;

use crate::scope::Permissions;

pub mod commits;

pub use commits::Commit;

/// How long before it expires that a token counts as expired, so that it does
/// not run out while a request is on its way.
const EXPIRY_MARGIN: SignedDuration = SignedDuration::from_mins(5);

/// Github API response for a single installation.
#[derive(Debug, Deserialize)]
pub struct Installation {
    /// Installation ID.
    pub id: u64,

    /// Account associated with the installation.
    pub account: Account,
}

/// Account associated with an installation.
#[derive(Debug, Deserialize)]
pub struct Account {
    /// Installation title
    pub title: Option<String>,

    /// Account ID.
    pub id: i64,

    /// Account login.
    pub login: String,
}

/// Which repositories of an installation a token reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RepositorySelection {
    /// Every repository the installation has.
    All,
    /// Only some of them.
    Selected,
    /// An answer this library does not know.
    #[serde(other)]
    Unknown,
}

/// A repository a token was narrowed to.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Repository {
    /// Repository ID.
    pub id: u64,
    /// Name, without the owner.
    pub name: String,
    /// Name, as `owner/name`.
    pub full_name: String,
}

/// An installation access token, with what it was granted.
///
/// This deserializes from GitHub's answer to a request for a token.
#[derive(Debug, Clone, Deserialize)]
pub struct InstallationAccess {
    token: Secret,
    expires_at: Timestamp,
    #[serde(default)]
    permissions: Permissions,
    #[serde(default)]
    repository_selection: Option<RepositorySelection>,
    #[serde(default)]
    repositories: Option<Vec<Repository>>,
}

impl InstallationAccess {
    /// A token which expires at `expires_at`, with nothing said of what it was
    /// granted.
    pub fn new(token: impl Into<Secret>, expires_at: Timestamp) -> Self {
        Self {
            token: token.into(),
            expires_at,
            permissions: Permissions::default(),
            repository_selection: None,
            repositories: None,
        }
    }

    /// Record the permissions the token was granted.
    #[must_use]
    pub fn with_permissions(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// Record which repositories the token reaches.
    #[must_use]
    pub fn with_repositories(
        mut self,
        selection: RepositorySelection,
        repositories: Option<Vec<Repository>>,
    ) -> Self {
        self.repository_selection = Some(selection);
        self.repositories = repositories;
        self
    }

    /// The token itself.
    pub fn token(&self) -> &Secret {
        &self.token
    }

    /// When the token stops working.
    pub fn expires_at(&self) -> Timestamp {
        self.expires_at
    }

    /// The permissions GitHub says it granted.
    pub fn permissions(&self) -> &Permissions {
        &self.permissions
    }

    /// Which repositories GitHub says the token reaches.
    pub fn repository_selection(&self) -> Option<RepositorySelection> {
        self.repository_selection
    }

    /// The repositories, where GitHub listed them, as it does for a token
    /// narrowed to some.
    pub fn repositories(&self) -> Option<&[Repository]> {
        self.repositories.as_deref()
    }

    /// Whether the token has expired, or is within five minutes of it.
    pub fn is_expired(&self) -> bool {
        self.expires_at.duration_since(Timestamp::now()) <= EXPIRY_MARGIN
    }

    /// The `Authorization` header which carries this token.
    pub(crate) fn header(&self) -> Option<HeaderValue> {
        self.token.bearer().ok()
    }
}

impl Authentication for InstallationAccess {
    fn authenticate<B>(&self, builder: http::Request<B>) -> http::Request<B> {
        builder.bearer_auth(self.token.revealed())
    }
}
