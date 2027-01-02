//! Where installation tokens come from, and how GitHub is reached.

use std::fmt;
use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use http::{HeaderName, HeaderValue, header};
use hyperdriver::client::SharedClientService;
use hyperdriver::client::conn::transport::tcp::TcpTransportConfig;
use hyperdriver::service::SharedService;
use hyperdriver::{Body, Client};
use tower::ServiceBuilder;
use tower_http::set_header::SetRequestHeaderLayer;

use crate::error::Error;
use crate::models::InstallationAccess;
use crate::scope::TokenScope;

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const GITHUB_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_API_VERSION: &str = "2022-11-28";
const GITHUB_API_VERSION_HEADER: &str = "x-github-api-version";
const USER_AGENT: &str = "alexrudy/octocat/0.1.0";

/// Something which can make installation tokens.
///
/// [`GithubApp`](crate::GithubApp) makes them with the App's key. Tokens may
/// come from somewhere other than a local App key, such as tests or another
/// process.
#[async_trait]
pub trait TokenSource: fmt::Debug + Send + Sync {
    /// Make a new token for the installation on `owner`, ignoring case,
    /// narrowed to `scope`.
    ///
    /// An implementation must not give more than `scope` asks for, and should
    /// answer [`Error::NotInstalled`] where there is no installation.
    async fn installation_token(
        &self,
        owner: &str,
        scope: &TokenScope,
    ) -> Result<InstallationAccess, Error>;

    /// How to reach GitHub with these tokens.
    fn transport(&self) -> Transport {
        Transport::default()
    }
}

#[async_trait]
impl<T: TokenSource + ?Sized> TokenSource for Arc<T> {
    async fn installation_token(
        &self,
        owner: &str,
        scope: &TokenScope,
    ) -> Result<InstallationAccess, Error> {
        (**self).installation_token(owner, scope).await
    }

    fn transport(&self) -> Transport {
        (**self).transport()
    }
}

/// The HTTP service which carries requests to GitHub.
///
/// [`Transport::default`] connects over TLS, and shares one pool of
/// connections.
#[derive(Clone)]
pub struct Transport(SharedClientService<Body, Body>);

impl Transport {
    /// Send requests through `service`, such as a fake GitHub in a test. The
    /// headers GitHub wants are added before the service sees a request.
    pub fn new<S>(service: S) -> Self
    where
        S: tower::Service<
                http::Request<Body>,
                Response = http::Response<Body>,
                Error = hyperdriver::client::Error,
            > + Clone
            + Send
            + Sync
            + 'static,
        S::Future: Send + 'static,
    {
        let header = |name: HeaderName, value: &'static str| {
            SetRequestHeaderLayer::if_not_present(name, HeaderValue::from_static(value))
        };
        Self(SharedService::new(
            ServiceBuilder::new()
                .layer(header(header::ACCEPT, GITHUB_ACCEPT))
                .layer(header(header::USER_AGENT, USER_AGENT))
                .layer(header(
                    HeaderName::from_static(GITHUB_API_VERSION_HEADER),
                    GITHUB_API_VERSION,
                ))
                .service(service),
        ))
    }

    pub(crate) fn service(&self) -> SharedClientService<Body, Body> {
        self.0.clone()
    }
}

impl Default for Transport {
    fn default() -> Self {
        static DEFAULT: LazyLock<Transport> = LazyLock::new(|| {
            let mut tcp = TcpTransportConfig::default();
            tcp.connect_timeout = Some(CONNECT_TIMEOUT);

            Transport::new(
                Client::builder()
                    .with_tcp(tcp)
                    .with_default_tls()
                    .with_auto_http()
                    .with_timeout(TIMEOUT)
                    .build_service(),
            )
        });
        DEFAULT.clone()
    }
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transport").finish_non_exhaustive()
    }
}
