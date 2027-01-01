//! [`rustls`] configurations for mutual TLS between services, from PEM files.
//!
//! Each side presents a certificate, and names the authority which must have issued the other
//! side's. Give servers and clients an authority each. Then a certificate which lets a program
//! serve doesn't also let it call the other servers.
//!
//! ```no_run
//! use std::sync::Arc;
//! use mtls::{Client, Server, TlsFiles};
//! use rustls::crypto::CryptoProvider;
//!
//! # fn run(provider: Arc<CryptoProvider>) -> Result<(), mtls::Error> {
//! let server = Server::new(TlsFiles {
//!     cert: "server.pem".into(),
//!     key: "server.key".into(),
//!     peer_ca: "clients-ca.pem".into(),
//! })
//! .config(provider.clone())?;
//!
//! let client = Client::new(TlsFiles {
//!     cert: "client.pem".into(),
//!     key: "client.key".into(),
//!     peer_ca: "servers-ca.pem".into(),
//! })
//! .config(provider)?;
//! # Ok(())
//! # }
//! ```
//!
//! The files are read when a configuration is made, and not again. A renewed certificate needs
//! a new configuration.
//!
//! The caller chooses the [`CryptoProvider`], so this crate works the same whichever of rustls's
//! backends are compiled in. Both configurations offer HTTP/2 and HTTP/1.1. To offer something
//! else, set `alpn_protocols` on the result.
//!
//! The `testing` feature adds `mtls::testing`, which issues throwaway certificates.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::{self, PemObject as _};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::danger::ClientCertVerifier;
use rustls::server::{VerifierBuilderError, WebPkiClientVerifier};
use rustls::{ClientConfig, RootCertStore, ServerConfig};

mod localhost;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use localhost::LocalhostVerifier;

/// One side's PEM files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    /// The certificate chain this side presents, leaf first.
    pub cert: PathBuf,
    /// The private key for `cert`.
    pub key: PathBuf,
    /// The authority, or authorities, which may issue the other side's certificate.
    pub peer_ca: PathBuf,
}

/// Why a configuration couldn't be made.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A file couldn't be read, or isn't PEM of the right kind.
    #[error("cannot read {}: {source}", path.display())]
    Read {
        /// The file.
        path: PathBuf,
        /// What was wrong with it.
        source: pem::Error,
    },

    /// A file which should have certificates has none.
    #[error("no certificates in {}", path.display())]
    NoCertificates {
        /// The file.
        path: PathBuf,
    },

    /// A certificate can't be used as an authority.
    #[error("invalid certificate authority in {}: {source}", path.display())]
    Authority {
        /// The file.
        path: PathBuf,
        /// What was wrong with it.
        source: rustls::Error,
    },

    /// The certificate and key can't be used, such as when they don't belong together.
    #[error("invalid certificate or key in {}: {source}", path.display())]
    Certificate {
        /// The certificate's file.
        path: PathBuf,
        /// What was wrong with it.
        source: rustls::Error,
    },

    /// The authorities can't be used to check certificates.
    #[error("cannot verify certificates: {0}")]
    Verifier(#[from] VerifierBuilderError),

    /// The crypto provider doesn't support the TLS versions this crate needs.
    #[error("unusable crypto provider: {0}")]
    Provider(#[source] rustls::Error),
}

impl From<Error> for std::io::Error {
    fn from(error: Error) -> Self {
        Self::new(std::io::ErrorKind::InvalidData, error)
    }
}

/// Read a chain of certificates. A file without any is an error.
pub fn read_certs(path: impl AsRef<Path>) -> Result<Vec<CertificateDer<'static>>, Error> {
    let path = path.as_ref();
    let read = |source| Error::Read {
        path: path.to_owned(),
        source,
    };
    let certs = CertificateDer::pem_file_iter(path)
        .map_err(read)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(read)?;
    if certs.is_empty() {
        return Err(Error::NoCertificates {
            path: path.to_owned(),
        });
    }
    Ok(certs)
}

/// Read a private key, as PKCS#8, PKCS#1 or SEC1.
pub fn read_key(path: impl AsRef<Path>) -> Result<PrivateKeyDer<'static>, Error> {
    let path = path.as_ref();
    PrivateKeyDer::from_pem_file(path).map_err(|source| Error::Read {
        path: path.to_owned(),
        source,
    })
}

/// Read the certificate authorities in a file.
pub fn read_roots(path: impl AsRef<Path>) -> Result<RootCertStore, Error> {
    let mut roots = RootCertStore::empty();
    add_roots(&mut roots, path.as_ref())?;
    Ok(roots)
}

fn add_roots(roots: &mut RootCertStore, path: &Path) -> Result<(), Error> {
    for cert in read_certs(path)? {
        roots.add(cert).map_err(|source| Error::Authority {
            path: path.to_owned(),
            source,
        })?;
    }
    Ok(())
}

/// Verifies client certificates issued by the authorities in `ca`.
///
/// [`Server`] makes its own. This one is for asking which authority issued a certificate, when a
/// server accepts more than one.
pub fn client_verifier(
    ca: impl AsRef<Path>,
    provider: Arc<CryptoProvider>,
) -> Result<Arc<dyn ClientCertVerifier>, Error> {
    let roots = Arc::new(read_roots(ca)?);
    Ok(WebPkiClientVerifier::builder_with_provider(roots, provider).build()?)
}

fn alpn() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

/// The side which accepts connections. It refuses clients without a certificate it trusts.
#[derive(Debug, Clone)]
#[must_use]
pub struct Server {
    files: TlsFiles,
    also_trusted: Vec<PathBuf>,
    allow_unauthenticated: bool,
}

impl Server {
    /// Present `files.cert`, and require clients to have a certificate from `files.peer_ca`.
    pub fn new(files: TlsFiles) -> Self {
        Self {
            files,
            also_trusted: Vec::new(),
            allow_unauthenticated: false,
        }
    }

    /// Also accept clients whose certificates were issued by the authorities in `ca`.
    ///
    /// A handshake doesn't say which authority a client's certificate came from. If that decides
    /// what the client may do, find out with [`client_verifier`].
    pub fn also_trust(mut self, ca: impl Into<PathBuf>) -> Self {
        self.also_trusted.push(ca.into());
        self
    }

    /// Accept clients which present no certificate. One which presents a certificate must still
    /// be trusted.
    ///
    /// The program then has to authenticate those clients some other way, such as with a token.
    pub fn allow_unauthenticated(mut self) -> Self {
        self.allow_unauthenticated = true;
        self
    }

    /// Read the files, and make the configuration.
    pub fn config(&self, provider: Arc<CryptoProvider>) -> Result<ServerConfig, Error> {
        let mut roots = read_roots(&self.files.peer_ca)?;
        for ca in &self.also_trusted {
            add_roots(&mut roots, ca)?;
        }
        let mut verifier =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider.clone());
        if self.allow_unauthenticated {
            verifier = verifier.allow_unauthenticated();
        }

        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(Error::Provider)?
            .with_client_cert_verifier(verifier.build()?)
            .with_single_cert(read_certs(&self.files.cert)?, read_key(&self.files.key)?)
            .map_err(|source| Error::Certificate {
                path: self.files.cert.clone(),
                source,
            })?;
        config.alpn_protocols = alpn();
        Ok(config)
    }
}

/// The side which makes connections. It refuses servers without a certificate it trusts, or whose
/// certificate doesn't name the host it connected to.
#[derive(Debug, Clone)]
#[must_use]
pub struct Client {
    files: TlsFiles,
    any_name_on_localhost: bool,
}

impl Client {
    /// Present `files.cert`, and require servers to have a certificate from `files.peer_ca`.
    pub fn new(files: TlsFiles) -> Self {
        Self {
            files,
            any_name_on_localhost: false,
        }
    }

    /// On connections to `localhost`, `127.0.0.1` or `::1`, accept a certificate for another name.
    /// It must still come from a trusted authority.
    ///
    /// This is for development, where a server's certificate may name the host it will run on.
    /// Any program on this machine which holds a trusted certificate can then pass for any other.
    pub fn allow_any_name_on_localhost(mut self, allow: bool) -> Self {
        self.any_name_on_localhost = allow;
        self
    }

    /// Read the files, and make the configuration.
    pub fn config(&self, provider: Arc<CryptoProvider>) -> Result<ClientConfig, Error> {
        let roots = Arc::new(read_roots(&self.files.peer_ca)?);
        let verifier =
            WebPkiServerVerifier::builder_with_provider(roots, provider.clone()).build()?;

        let builder = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(Error::Provider)?;
        let builder = if self.any_name_on_localhost {
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(LocalhostVerifier(verifier)))
        } else {
            builder.with_webpki_verifier(verifier)
        };
        let mut config = builder
            .with_client_auth_cert(read_certs(&self.files.cert)?, read_key(&self.files.key)?)
            .map_err(|source| Error::Certificate {
                path: self.files.cert.clone(),
                source,
            })?;
        config.alpn_protocols = alpn();
        Ok(config)
    }
}

#[cfg(test)]
mod tests;
