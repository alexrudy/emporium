//! What an installation token may reach.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// The most repositories GitHub will narrow one token to.
const MAX_REPOSITORIES: usize = 500;

/// A scope which can't be asked for.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScopeError {
    /// GitHub takes a missing list to mean all repositories, so an empty one
    /// is refused rather than left out.
    #[error("No repositories were named")]
    NoRepositories,

    /// GitHub takes missing permissions to mean all of the installation's, so
    /// an empty set is refused rather than left out.
    #[error("No permissions were named")]
    NoPermissions,

    /// More repositories than GitHub accepts.
    #[error("{0} repositories were named, and GitHub accepts {MAX_REPOSITORIES}")]
    TooManyRepositories(usize),

    /// Repositories are named without their owner.
    #[error("Not a repository name (leave out the owner): {0:?}")]
    InvalidRepository(String),
}

/// The level of access a permission gives.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum Access {
    /// Read only.
    Read,
    /// Read and write.
    Write,
    /// Administer, which only a few permissions offer.
    Admin,
    /// A level this library does not know.
    Other(String),
}

impl Access {
    /// The name GitHub uses.
    pub fn as_str(&self) -> &str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
            Access::Admin => "admin",
            Access::Other(other) => other,
        }
    }

    /// Whether holding `limit` is enough to hold `self`.
    fn is_within(&self, limit: &Access) -> bool {
        match (self, limit) {
            (Access::Read, Access::Read | Access::Write | Access::Admin) => true,
            (Access::Write, Access::Write | Access::Admin) => true,
            _ => self == limit,
        }
    }
}

impl From<String> for Access {
    fn from(value: String) -> Self {
        match value.as_str() {
            "read" => Access::Read,
            "write" => Access::Write,
            "admin" => Access::Admin,
            _ => Access::Other(value),
        }
    }
}

impl From<Access> for String {
    fn from(value: Access) -> Self {
        value.as_str().to_owned()
    }
}

/// Permissions of a GitHub App, by GitHub's names for them, such as
/// `contents` or `pull_requests`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Permissions(BTreeMap<String, Access>);

impl Permissions {
    /// No permissions.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a permission, replacing any level it already had.
    #[must_use]
    pub fn with(mut self, name: impl Into<String>, access: Access) -> Self {
        self.0.insert(name.into(), access);
        self
    }

    /// The level of the permission `name`.
    pub fn get(&self, name: &str) -> Option<&Access> {
        self.0.get(name)
    }

    /// The permissions, in order of their names.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Access)> {
        self.0.iter().map(|(name, access)| (name.as_str(), access))
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether `limit` allows everything here.
    ///
    /// GitHub adds `metadata: read` to the tokens it narrows, so a limit on
    /// what was granted should include it.
    pub fn is_within(&self, limit: &Permissions) -> bool {
        self.0.iter().all(|(name, access)| {
            limit
                .0
                .get(name)
                .is_some_and(|limit| access.is_within(limit))
        })
    }
}

impl<K: Into<String>> FromIterator<(K, Access)> for Permissions {
    fn from_iter<T: IntoIterator<Item = (K, Access)>>(iter: T) -> Self {
        Self(iter.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }
}

/// What to ask of an installation token: which repositories and permissions.
///
/// Start from [`TokenScope::full`] and narrow it. It serializes as the body of
/// GitHub's request for a token.
///
/// ```
/// use octocat::{Access, Permissions, TokenScope};
///
/// let scope = TokenScope::full()
///     .only_repositories(["emporium"])?
///     .only_permissions(Permissions::new().with("contents", Access::Read))?;
/// # Ok::<(), octocat::ScopeError>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct TokenScope {
    #[serde(skip_serializing_if = "Option::is_none")]
    repositories: Option<BTreeSet<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<Permissions>,
}

impl TokenScope {
    /// Everything the installation has: all of its repositories, with all of
    /// its permissions.
    pub fn full() -> Self {
        Self {
            repositories: None,
            permissions: None,
        }
    }

    /// Narrow to these repositories, named without their owner.
    pub fn only_repositories<I, S>(mut self, names: I) -> Result<Self, ScopeError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let names: BTreeSet<String> = names.into_iter().map(Into::into).collect();
        if names.is_empty() {
            return Err(ScopeError::NoRepositories);
        }
        if names.len() > MAX_REPOSITORIES {
            return Err(ScopeError::TooManyRepositories(names.len()));
        }
        if let Some(name) = names
            .iter()
            .find(|name| name.is_empty() || name.contains('/'))
        {
            return Err(ScopeError::InvalidRepository(name.clone()));
        }
        self.repositories = Some(names);
        Ok(self)
    }

    /// Narrow to these permissions.
    pub fn only_permissions(mut self, permissions: Permissions) -> Result<Self, ScopeError> {
        if permissions.is_empty() {
            return Err(ScopeError::NoPermissions);
        }
        self.permissions = Some(permissions);
        Ok(self)
    }

    /// The repositories this is narrowed to, or `None` for all of them.
    pub fn repositories(&self) -> Option<&BTreeSet<String>> {
        self.repositories.as_ref()
    }

    /// The permissions this is narrowed to, or `None` for all of them.
    pub fn permissions(&self) -> Option<&Permissions> {
        self.permissions.as_ref()
    }

    /// Whether nothing is narrowed.
    pub fn is_full(&self) -> bool {
        self.repositories.is_none() && self.permissions.is_none()
    }
}
