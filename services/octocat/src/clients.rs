//! One client for each account.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use tokio::sync::OnceCell;

use crate::client::{GithubClient, check_owner};
use crate::error::Error;
use crate::scope::TokenScope;
use crate::source::TokenSource;

type Slot = Arc<OnceCell<GithubClient>>;

/// Clients for the accounts an App is installed on, made when first asked for
/// and then kept.
pub struct Clients {
    source: Arc<dyn TokenSource>,
    scope: TokenScope,
    /// By owner, lowercased.
    slots: Mutex<HashMap<String, Slot>>,
}

impl fmt::Debug for Clients {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Clients")
            .field("source", &self.source)
            .field("scope", &self.scope)
            .finish_non_exhaustive()
    }
}

impl Clients {
    /// Clients whose tokens come from `source`, each narrowed to `scope`.
    pub fn new(source: impl TokenSource + 'static, scope: TokenScope) -> Self {
        Self {
            source: Arc::new(source),
            scope,
            slots: Default::default(),
        }
    }

    /// The client for `owner`, ignoring case, with a token which is not about
    /// to expire.
    ///
    /// A new token is asked for only when there is none, or the one held is
    /// expired or was refused by GitHub. Callers for one owner wait for the
    /// same token, and don't wait on other owners.
    pub async fn client(&self, owner: &str) -> Result<GithubClient, Error> {
        check_owner(owner)?;
        let key = owner.to_ascii_lowercase();
        let slot = self
            .slots
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .clone();

        let result = async {
            let client = slot
                .get_or_try_init(|| {
                    GithubClient::from_shared(self.source.clone(), owner, self.scope.clone())
                })
                .await?;
            client.refresh_if_expired().await?;
            Ok(client.clone())
        }
        .await;

        if let Err(error) = &result {
            self.discard(&key, &slot, error);
        }
        result
    }

    /// Drop the client for `owner`, so that the next one is made afresh.
    pub fn forget(&self, owner: &str) {
        self.slots
            .lock()
            .unwrap()
            .remove(&owner.to_ascii_lowercase());
    }

    /// Drop a slot which is not worth keeping after `error`.
    fn discard(&self, key: &str, slot: &Slot, error: &Error) {
        let mut slots = self.slots.lock().unwrap();
        let current = slots.get(key).is_some_and(|held| Arc::ptr_eq(held, slot));
        // An empty slot which another caller is waiting on stays, so that what
        // that caller makes is kept.
        let unused = slot.get().is_none() && Arc::strong_count(slot) == 2;
        if current && (unused || error.is_not_installed()) {
            slots.remove(key);
        }
    }
}
