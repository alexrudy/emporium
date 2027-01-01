//! Throwaway certificates, for tests.
//!
//! Everything here panics if it fails, and the files are deleted with their [`Authority`].
//!
//! ```
//! use mtls::{Client, Server, testing::{Authority, Usage}};
//!
//! let (servers, clients) = (Authority::new("servers"), Authority::new("clients"));
//! let server = Server::new(servers.issue("web", &["127.0.0.1"], Usage::Server).trusting(&clients));
//! let client = Client::new(clients.issue("caller", &[], Usage::Client).trusting(&servers));
//! ```

use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair, KeyUsagePurpose,
};
use tempfile::TempDir;

use crate::TlsFiles;

/// What a certificate may be used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    /// To accept connections.
    Server,
    /// To make connections.
    Client,
    /// Either.
    Both,
}

impl Usage {
    fn purposes(self) -> Vec<ExtendedKeyUsagePurpose> {
        match self {
            Usage::Server => vec![ExtendedKeyUsagePurpose::ServerAuth],
            Usage::Client => vec![ExtendedKeyUsagePurpose::ClientAuth],
            Usage::Both => vec![
                ExtendedKeyUsagePurpose::ServerAuth,
                ExtendedKeyUsagePurpose::ClientAuth,
            ],
        }
    }
}

/// A certificate authority, and a directory of what it issued.
#[derive(Debug)]
pub struct Authority {
    dir: TempDir,
    issuer: CertifiedIssuer<'static, KeyPair>,
}

/// The files of a certificate which an [`Authority`] issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issued {
    /// The certificate.
    pub cert: PathBuf,
    /// Its private key.
    pub key: PathBuf,
}

impl Issued {
    /// Use this certificate, and trust those which `peers` issues.
    pub fn trusting(self, peers: &Authority) -> TlsFiles {
        TlsFiles {
            cert: self.cert,
            key: self.key,
            peer_ca: peers.ca(),
        }
    }
}

fn write(dir: &Path, name: &str, contents: String) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, contents).expect("the file is written");
    path
}

impl Authority {
    /// A new authority, with `name` as its common name.
    pub fn new(name: &str) -> Self {
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate().expect("a key is generated");
        let issuer = CertifiedIssuer::self_signed(params, key).expect("the authority is signed");

        let dir = tempfile::tempdir().expect("a directory is made");
        write(dir.path(), "ca.pem", issuer.pem());
        Self { dir, issuer }
    }

    /// The authority's own certificate.
    pub fn ca(&self) -> PathBuf {
        self.dir.path().join("ca.pem")
    }

    /// Issue a certificate with the common name `name`, for the DNS names and IP addresses in
    /// `hosts`. Issuing another with the same `name` replaces the first one's files.
    pub fn issue(&self, name: &str, hosts: &[&str], usage: Usage) -> Issued {
        let hosts: Vec<String> = hosts.iter().map(|&host| host.to_owned()).collect();
        let mut params = CertificateParams::new(hosts).expect("the hosts are valid");
        params.distinguished_name.push(DnType::CommonName, name);
        params.extended_key_usages = usage.purposes();
        let key = KeyPair::generate().expect("a key is generated");
        let cert = params
            .signed_by(&key, &self.issuer)
            .expect("the certificate is signed");

        let dir = self.dir.path();
        Issued {
            cert: write(dir, &format!("{name}.cert.pem"), cert.pem()),
            key: write(dir, &format!("{name}.key.pem"), key.serialize_pem()),
        }
    }
}
