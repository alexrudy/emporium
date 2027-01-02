//! Tests against a fake GitHub.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use api_client::response::{ResponseBodyExt as _, ResponseExt as _};
use async_trait::async_trait;
use http::{Method, StatusCode, header};
use http_body_util::BodyExt as _;
use hyperdriver::Body;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::models::{InstallationAccess, RepositorySelection};
use crate::{
    Access, Clients, Error, GithubApp, GithubClient, Permissions, ScopeError, TokenScope,
    TokenSource, Transport,
};

#[derive(Debug, Clone)]
struct Seen {
    method: Method,
    target: String,
    headers: http::HeaderMap,
    body: String,
}

#[derive(Debug, Default)]
struct State {
    /// Accounts with an installation, whose IDs count from 1.
    accounts: Vec<String>,
    seen: Vec<Seen>,
    minted: usize,
    /// Tokens which are answered with a 401.
    refused: BTreeSet<String>,
    /// How long each new token lasts, in seconds.
    lifetime: i64,
}

/// A fake GitHub.
#[derive(Debug, Clone)]
struct Github {
    state: Arc<Mutex<State>>,
    /// Requests for the token of this installation wait to be released.
    held: Option<(u64, Arc<Notify>)>,
}

impl Github {
    fn new(accounts: &[&str]) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                accounts: accounts.iter().map(|a| (*a).to_owned()).collect(),
                lifetime: 3600,
                ..State::default()
            })),
            held: None,
        }
    }

    fn app(&self) -> GithubApp {
        let github = self.clone();
        GithubApp::test().with_transport(Transport::new(tower::service_fn(
            move |request: http::Request<Body>| {
                let github = github.clone();
                async move { Ok::<_, hyperdriver::client::Error>(github.answer(request).await) }
            },
        )))
    }

    async fn answer(&self, request: http::Request<Body>) -> http::Response<Body> {
        let (parts, body) = request.into_parts();
        let body = body.collect().await.unwrap().to_bytes();
        let seen = Seen {
            method: parts.method.clone(),
            target: parts.uri.path_and_query().unwrap().to_string(),
            headers: parts.headers.clone(),
            body: String::from_utf8(body.to_vec()).unwrap(),
        };
        self.state.lock().unwrap().seen.push(seen.clone());

        let path = parts.uri.path();
        let id = path
            .strip_prefix("/app/installations/")
            .and_then(|rest| rest.strip_suffix("/access_tokens"))
            .map(|id| id.parse::<u64>().unwrap());
        if let Some((held, release)) = &self.held
            && id == Some(*held)
        {
            release.notified().await;
        }
        // Give other tasks a chance to ask at the same time.
        tokio::task::yield_now().await;

        let mut state = self.state.lock().unwrap();
        let (status, answer) = if let Some(id) = id {
            if id == 0 || id as usize > state.accounts.len() {
                (StatusCode::NOT_FOUND, json!({"message": "Not Found"}))
            } else {
                state.minted += 1;
                let expires = Timestamp::now() + SignedDuration::from_secs(state.lifetime);
                let mut answer = json!({
                    "token": format!("ghs_secret_{}", state.minted),
                    "expires_at": expires.to_string(),
                    "permissions": {"contents": "read", "metadata": "read"},
                    "repository_selection": "all",
                });
                if !seen.body.is_empty() {
                    answer["repository_selection"] = json!("selected");
                    answer["repositories"] =
                        json!([{"id": 7, "name": "app", "full_name": "acme/app"}]);
                }
                (StatusCode::CREATED, answer)
            }
        } else if path == "/app/installations" {
            let query = parts.uri.query().unwrap();
            let page: usize = query.rsplit_once("page=").unwrap().1.parse().unwrap();
            let found: Vec<Value> = state
                .accounts
                .iter()
                .enumerate()
                .skip((page - 1) * 100)
                .take(100)
                .map(|(i, login)| json!({"id": i + 1, "account": {"id": i, "login": login}}))
                .collect();
            (StatusCode::OK, Value::Array(found))
        } else {
            let token = parts.headers[header::AUTHORIZATION].to_str().unwrap();
            let token = token.trim_start_matches("Bearer ");
            if state.refused.contains(token) {
                (
                    StatusCode::UNAUTHORIZED,
                    json!({"message": "Bad credentials"}),
                )
            } else if parts.method == Method::DELETE && path == "/installation/token" {
                state.refused.insert(token.to_owned());
                (StatusCode::NO_CONTENT, Value::Null)
            } else if path == "/graphql" {
                (
                    StatusCode::OK,
                    json!({"data": {"a": 1}, "errors": [{"message": "half"}]}),
                )
            } else {
                (StatusCode::NOT_FOUND, json!("<html>".repeat(1000)))
            }
        };
        let mut response = http::Response::new(Body::from(answer.to_string()));
        *response.status_mut() = status;
        response
    }

    fn token_requests(&self) -> Vec<Seen> {
        let state = self.state.lock().unwrap();
        state
            .seen
            .iter()
            .filter(|seen| seen.target.ends_with("/access_tokens"))
            .cloned()
            .collect()
    }

    fn minted(&self) -> usize {
        self.state.lock().unwrap().minted
    }
}

fn narrowed() -> TokenScope {
    TokenScope::full()
        .only_repositories(["app"])
        .unwrap()
        .only_permissions(Permissions::new().with("contents", Access::Read))
        .unwrap()
}

#[tokio::test]
async fn a_full_token_is_asked_for_with_no_body() {
    let github = Github::new(&["Acme"]);

    let client = GithubClient::new(github.app(), "acme", TokenScope::full())
        .await
        .unwrap();

    let [request] = &github.token_requests()[..] else {
        panic!("one token");
    };
    assert_eq!(request.method, Method::POST);
    assert_eq!(request.target, "/app/installations/1/access_tokens");
    assert_eq!(request.body, "");
    assert_eq!(
        request.headers[header::ACCEPT],
        "application/vnd.github+json"
    );
    assert_eq!(request.headers["x-github-api-version"], "2022-11-28");
    assert!(request.headers.contains_key(header::USER_AGENT));
    assert_eq!(
        client.access().repository_selection(),
        Some(RepositorySelection::All)
    );
    assert_eq!(client.access().repositories(), None);
}

#[tokio::test]
async fn a_narrowed_token_says_what_it_wants_and_what_it_got() {
    let github = Github::new(&["acme"]);

    let client = GithubClient::new(github.app(), "acme", narrowed())
        .await
        .unwrap();

    let body: Value = serde_json::from_str(&github.token_requests()[0].body).unwrap();
    assert_eq!(
        body,
        json!({"repositories": ["app"], "permissions": {"contents": "read"}})
    );

    let access = client.access();
    assert_eq!(
        access.repository_selection(),
        Some(RepositorySelection::Selected)
    );
    assert_eq!(access.repositories().unwrap()[0].full_name, "acme/app");
    assert_eq!(access.permissions().get("contents"), Some(&Access::Read));
}

#[tokio::test]
async fn a_narrowed_client_stays_narrowed_when_it_refreshes() {
    let github = Github::new(&["acme"]);
    let client = GithubClient::new(github.app(), "acme", narrowed())
        .await
        .unwrap();
    let first = client.token();

    client.refresh().await.unwrap();

    assert_ne!(client.token().revealed(), first.revealed());
    let requests = github.token_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].body, requests[1].body);
}

#[test]
fn a_scope_which_names_nothing_is_refused() {
    let none: [&str; 0] = [];
    assert_eq!(
        TokenScope::full().only_repositories(none),
        Err(ScopeError::NoRepositories)
    );
    assert_eq!(
        TokenScope::full().only_permissions(Permissions::new()),
        Err(ScopeError::NoPermissions)
    );
    assert_eq!(
        TokenScope::full().only_repositories(["acme/app"]),
        Err(ScopeError::InvalidRepository("acme/app".into()))
    );
    assert_eq!(
        TokenScope::full().only_repositories((0..501).map(|n| n.to_string())),
        Err(ScopeError::TooManyRepositories(501))
    );
}

#[test]
fn permissions_are_compared_by_level() {
    let read = Permissions::new().with("something_new", Access::Read);
    let write = Permissions::new().with("something_new", Access::Write);
    assert!(read.is_within(&write));
    assert!(!write.is_within(&read));
    assert!(!read.is_within(&Permissions::new()));

    let odd: Permissions = serde_json::from_value(json!({"x": "triage"})).unwrap();
    assert!(odd.is_within(&odd));
    assert!(!odd.is_within(&Permissions::new().with("x", Access::Admin)));
    assert_eq!(serde_json::to_value(&odd).unwrap(), json!({"x": "triage"}));
}

#[test]
fn a_token_counts_as_expired_shortly_before_it_is() {
    let expires_in = |seconds| {
        InstallationAccess::new(
            "t".to_owned(),
            Timestamp::now() + SignedDuration::from_secs(seconds),
        )
    };
    assert!(expires_in(-1).is_expired());
    assert!(expires_in(4 * 60).is_expired());
    assert!(!expires_in(6 * 60).is_expired());
}

#[tokio::test]
async fn installations_are_read_from_every_page() {
    let accounts: Vec<String> = (0..201).map(|n| format!("account-{n}")).collect();
    let accounts: Vec<&str> = accounts.iter().map(String::as_str).collect();
    let github = Github::new(&accounts);
    let app = github.app();

    assert_eq!(app.installations().await.unwrap().len(), 201);
    app.installation_token("ACCOUNT-200", &TokenScope::full())
        .await
        .unwrap();
    assert_eq!(
        github.token_requests()[0].target,
        "/app/installations/201/access_tokens"
    );
}

#[tokio::test]
async fn simultaneous_callers_share_one_token() {
    let github = Github::new(&["acme"]);
    let clients = Arc::new(Clients::new(github.app(), TokenScope::full()));
    let together = || {
        let tasks: Vec<_> = ["acme", "Acme", "ACME", "acme"]
            .into_iter()
            .map(|owner| {
                let clients = clients.clone();
                tokio::spawn(async move { clients.client(owner).await.unwrap() })
            })
            .collect();
        async {
            for task in tasks {
                task.await.unwrap();
            }
        }
    };

    together().await;
    assert_eq!(github.minted(), 1);

    // And when the one they share is refused.
    github
        .state
        .lock()
        .unwrap()
        .refused
        .insert("ghs_secret_1".into());
    let client = clients.client("acme").await.unwrap();
    client.get("anything").send().await.unwrap();
    together().await;
    assert_eq!(github.minted(), 2);
}

#[tokio::test]
async fn a_token_near_expiry_is_replaced() {
    let github = Github::new(&["acme"]);
    github.state.lock().unwrap().lifetime = 60;
    let clients = Clients::new(github.app(), narrowed());

    let client = clients.client("acme").await.unwrap();

    // Made, and found to be expiring at once.
    assert_eq!(github.minted(), 2);
    assert!(client.is_expired());
    let requests = github.token_requests();
    assert_eq!(requests[0].body, requests[1].body);
}

#[tokio::test]
async fn one_owner_does_not_wait_for_another() {
    let release = Arc::new(Notify::new());
    let mut github = Github::new(&["slow", "quick"]);
    github.held = Some((1, release.clone()));
    let clients = Arc::new(Clients::new(github.app(), TokenScope::full()));

    let slow = tokio::spawn({
        let clients = clients.clone();
        async move { clients.client("slow").await }
    });
    while github.token_requests().is_empty() {
        tokio::task::yield_now().await;
    }

    tokio::time::timeout(Duration::from_secs(5), clients.client("quick"))
        .await
        .expect("not held up")
        .unwrap();
    release.notify_one();
    slow.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_new_installation_id_is_found() {
    let github = Github::new(&["gone", "acme"]);
    let app = github.app();
    app.installation_token("acme", &TokenScope::full())
        .await
        .unwrap();

    github.state.lock().unwrap().accounts = vec!["acme".into()];
    app.installation_token("acme", &TokenScope::full())
        .await
        .unwrap();

    assert_eq!(
        github.token_requests().last().unwrap().target,
        "/app/installations/1/access_tokens"
    );
}

#[tokio::test]
async fn errors_say_what_is_missing() {
    let github = Github::new(&["acme"]);
    let clients = Clients::new(github.app(), TokenScope::full());

    let error = clients.client("nobody").await.unwrap_err();
    assert!(error.is_not_installed(), "{error}");
    assert!(!error.is_not_found());

    let error = clients.client("../etc").await.unwrap_err();
    assert!(matches!(error, Error::InvalidOwner(_)), "{error}");

    let client = clients.client("acme").await.unwrap();
    let response = client.get("repos/acme/gone").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response.text().await.unwrap();
    let error = Error::from(crate::ResponseError::new(StatusCode::NOT_FOUND, body));
    assert!(error.is_not_found() && !error.is_not_installed());
    assert!(error.to_string().len() < 1100);
}

#[tokio::test]
async fn graphql_keeps_data_and_errors() {
    let github = Github::new(&["acme"]);
    let client = GithubClient::new(github.app(), "acme", TokenScope::full())
        .await
        .unwrap();

    let answer = client.graphql(&json!({"query": "{ a }"})).await.unwrap();

    assert_eq!(answer["data"]["a"], 1);
    assert_eq!(answer["errors"][0]["message"], "half");

    github
        .state
        .lock()
        .unwrap()
        .refused
        .insert("ghs_secret_1".into());
    let error = client.graphql(&json!({})).await.unwrap_err();
    assert_eq!(error.status(), Some(StatusCode::UNAUTHORIZED));
    assert!(client.is_expired());
}

#[tokio::test]
async fn a_revoked_token_is_replaced() {
    let github = Github::new(&["acme"]);
    let clients = Clients::new(github.app(), narrowed());
    let client = clients.client("acme").await.unwrap();

    client.revoke().await.unwrap();

    assert!(client.is_expired());
    assert!(
        github
            .state
            .lock()
            .unwrap()
            .refused
            .contains("ghs_secret_1")
    );
    assert_eq!(
        clients.client("acme").await.unwrap().token().revealed(),
        "ghs_secret_2"
    );
}

/// Tokens from somewhere other than an App key.
#[derive(Debug, Default)]
struct Elsewhere(AtomicUsize);

#[async_trait]
impl TokenSource for Elsewhere {
    async fn installation_token(
        &self,
        _: &str,
        _: &TokenScope,
    ) -> Result<InstallationAccess, Error> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(Error::Source("not yet".into()));
        }
        Ok(InstallationAccess::new(
            "ghs_elsewhere".to_owned(),
            Timestamp::now() + SignedDuration::from_hours(1),
        ))
    }
}

#[tokio::test]
async fn tokens_can_come_from_another_source() {
    let clients = Clients::new(Elsewhere::default(), TokenScope::full());

    assert!(matches!(
        clients.client("acme").await,
        Err(Error::Source(_))
    ));
    let client = clients.client("acme").await.unwrap();
    assert_eq!(client.token().revealed(), "ghs_elsewhere");
}

/// A writer that appends everything tracing emits to a shared buffer.
#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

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
fn secrets_are_not_logged_at_trace() {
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

    let github = Github::new(&["acme"]);
    let app = github.app();
    let jwt = app.test_jwt();

    let debugged = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let clients = Clients::new(app.clone(), narrowed());
        let client = clients.client("acme").await.unwrap();
        client.graphql(&json!({})).await.unwrap();
        client.refresh().await.unwrap();
        client.revoke().await.unwrap();
        client.get("anything").send().await.unwrap();
        format!("{app:?} {clients:?} {client:?} {:?}", client.access())
    });

    let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    // Make sure the subscriber actually saw the events, so the absence check means something.
    // Don't print `output` in either failure message: it could carry the JWT.
    assert!(
        output.contains("Created a new Github App")
            && output.contains("Got authentication token for installation"),
        "the subscriber did not capture the expected debug events"
    );
    for text in [&output, &debugged] {
        assert!(
            !text.contains(jwt.revealed()),
            "the signed app JWT was written out"
        );
        assert!(
            !text.contains("ghs_secret"),
            "an installation token was written out"
        );
    }
    // The key's fields, as a derived `Debug` would name them.
    assert!(!debugged.contains("PrivateKey") && !debugged.contains("primes"));
}
