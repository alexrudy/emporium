use std::io;

use rustls::pki_types::ServerName;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::testing::{Authority, Usage};
use super::*;

// A dev-dependency on `aws-lc-rs` would turn on both backends for every crate when the workspace's
// tests are built together, and the others need there to be one.
#[expect(
    deprecated,
    reason = "ring lacks post-quantum algorithms, which don't matter here"
)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// An authority for each side.
struct Pki {
    servers: Authority,
    clients: Authority,
}

impl Pki {
    fn new() -> Self {
        Self {
            servers: Authority::new("servers"),
            clients: Authority::new("clients"),
        }
    }

    fn server(&self) -> Server {
        let cert = self
            .servers
            .issue("web", &["web.example", "127.0.0.1"], Usage::Server);
        Server::new(cert.trusting(&self.clients))
    }

    fn client(&self) -> Client {
        let cert = self.clients.issue("caller", &[], Usage::Client);
        Client::new(cert.trusting(&self.servers))
    }

    /// A client which trusts the server, and has no certificate.
    fn anonymous(&self) -> ClientConfig {
        ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(read_roots(self.servers.ca()).unwrap())
            .with_no_client_auth()
    }
}

/// Connect to `host`. Returns how the handshake ended for the server, with how many certificates
/// the client presented, and for the client.
async fn handshake(
    server: &Server,
    client: ClientConfig,
    host: &str,
) -> (io::Result<usize>, io::Result<()>) {
    let acceptor = TlsAcceptor::from(Arc::new(server.config(provider()).unwrap()));
    let connector = TlsConnector::from(Arc::new(client));
    let host = ServerName::try_from(host.to_owned()).unwrap();
    let (near, far) = tokio::io::duplex(64 * 1024);

    // Both streams last until both sides are done, as the server writes after the client is.
    let (server, client) = tokio::join!(acceptor.accept(far), connector.connect(host, near));
    let presented = match &server {
        Ok(stream) => Ok(stream.get_ref().1.peer_certificates().map_or(0, <[_]>::len)),
        Err(error) => Err(io::Error::new(error.kind(), error.to_string())),
    };
    (presented, client.map(drop))
}

fn message(result: io::Result<impl std::fmt::Debug>) -> String {
    result.unwrap_err().to_string()
}

#[tokio::test]
async fn sides_which_trust_each_other_connect() {
    let pki = Pki::new();
    let client = pki.client().config(provider()).unwrap();

    let (server, client) = handshake(&pki.server(), client, "web.example").await;

    assert_eq!(server.unwrap(), 1);
    client.unwrap();
}

#[tokio::test]
async fn a_client_without_a_certificate_is_refused_unless_allowed() {
    let pki = Pki::new();

    let (server, _) = handshake(&pki.server(), pki.anonymous(), "web.example").await;
    assert!(message(server).contains("no certificates"));

    let optional = pki.server().allow_unauthenticated();
    let (server, client) = handshake(&optional, pki.anonymous(), "web.example").await;
    assert_eq!(server.unwrap(), 0);
    client.unwrap();
}

#[tokio::test]
async fn a_client_from_another_authority_is_refused_until_it_is_trusted() {
    let pki = Pki::new();
    let others = Authority::new("others");
    let cert = others.issue("stranger", &[], Usage::Client);
    let stranger = Client::new(cert.trusting(&pki.servers))
        .config(provider())
        .unwrap();

    // Presenting a bad certificate is not the same as presenting none.
    for server in [pki.server(), pki.server().allow_unauthenticated()] {
        let (server, _) = handshake(&server, stranger.clone(), "web.example").await;
        assert!(message(server).contains("invalid peer certificate"));
    }

    let server = pki.server().also_trust(others.ca());
    let (server, _) = handshake(&server, stranger, "web.example").await;
    assert_eq!(server.unwrap(), 1);
    let client = pki.client().config(provider()).unwrap();
    let server = pki.server().also_trust(others.ca());
    let (server, _) = handshake(&server, client, "web.example").await;
    assert_eq!(server.unwrap(), 1);
}

#[tokio::test]
async fn a_servers_certificate_is_no_use_as_a_client() {
    let pki = Pki::new();
    let cert = pki.servers.issue("web-2", &["web-2.example"], Usage::Both);
    let client = Client::new(cert.trusting(&pki.servers))
        .config(provider())
        .unwrap();

    let (server, _) = handshake(&pki.server(), client, "web.example").await;

    assert!(message(server).contains("invalid peer certificate"));
}

#[tokio::test]
async fn a_server_from_another_authority_is_refused() {
    let pki = Pki::new();
    let others = Authority::new("others");
    let cert = others.issue("web", &["web.example", "localhost"], Usage::Server);
    let server = Server::new(cert.trusting(&pki.clients));

    for (client, host) in [
        (pki.client(), "web.example"),
        (pki.client().allow_any_name_on_localhost(true), "localhost"),
    ] {
        let client = client.config(provider()).unwrap();
        let (_, client) = handshake(&server, client, host).await;
        assert!(message(client).contains("UnknownIssuer"));
    }
}

#[tokio::test]
async fn a_server_with_another_name_is_only_accepted_on_localhost_if_allowed() {
    let pki = Pki::new();
    let strict = pki.client().config(provider()).unwrap();
    let lenient = pki
        .client()
        .allow_any_name_on_localhost(true)
        .config(provider())
        .unwrap();

    for (client, host) in [
        (&strict, "other.example"),
        (&strict, "localhost"),
        (&lenient, "other.example"),
        (&lenient, "192.0.2.1"),
    ] {
        let (_, client) = handshake(&pki.server(), client.clone(), host).await;
        assert!(message(client).contains("not valid for name"), "{host}");
    }
    for host in ["localhost", "::1"] {
        let (_, client) = handshake(&pki.server(), lenient.clone(), host).await;
        client.unwrap();
    }
}

#[test]
fn both_sides_offer_http_2_and_1() {
    let pki = Pki::new();
    let expected = [b"h2".to_vec(), b"http/1.1".to_vec()];

    let server = pki.server().config(provider()).unwrap();
    assert_eq!(server.alpn_protocols, expected);
    let client = pki.client().config(provider()).unwrap();
    assert_eq!(client.alpn_protocols, expected);
}

#[test]
fn a_verifier_tells_authorities_apart() {
    let pki = Pki::new();
    let cert = pki.clients.issue("caller", &[], Usage::Client);
    let cert = read_certs(cert.cert).unwrap().remove(0);
    let now = rustls::pki_types::UnixTime::now();

    for (authority, issued) in [(&pki.clients, true), (&pki.servers, false)] {
        let verifier = client_verifier(authority.ca(), provider()).unwrap();
        let verified = verifier.verify_client_cert(&cert, &[], now);
        assert_eq!(verified.is_ok(), issued);
    }
}

#[test]
fn errors_name_the_file() {
    let pki = Pki::new();
    let dir = tempfile::tempdir().unwrap();
    let (missing, empty) = (dir.path().join("missing.pem"), dir.path().join("empty.pem"));
    std::fs::write(&empty, "").unwrap();

    let error = read_certs(&missing).unwrap_err();
    assert!(matches!(&error, Error::Read { path, .. } if *path == missing));
    assert!(error.to_string().contains("missing.pem"));
    let error = read_roots(&empty).unwrap_err();
    assert!(matches!(&error, Error::NoCertificates { path } if *path == empty));
    let error = read_key(&empty).unwrap_err();
    assert!(matches!(&error, Error::Read { path, .. } if *path == empty));

    let (one, two) = (
        pki.servers.issue("one", &[], Usage::Server),
        pki.servers.issue("two", &[], Usage::Server),
    );
    let mixed = TlsFiles {
        cert: one.cert.clone(),
        key: two.key,
        peer_ca: pki.clients.ca(),
    };
    let error = Server::new(mixed).config(provider()).unwrap_err();
    assert!(matches!(&error, Error::Certificate { path, .. } if *path == one.cert));
}
