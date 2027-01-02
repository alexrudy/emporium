//! Loading the RSA private key of a GitHub App.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jaws::crypto::rsa;
use rsa::pkcs1::DecodeRsaPrivateKey as _;
use rsa::pkcs8::DecodePrivateKey as _;
use thiserror::Error;

use crate::GithubApp;

/// Why a key file could not be loaded.
#[derive(Debug, Error)]
pub enum KeyFileError {
    /// The file could not be read.
    #[error("Reading key file {path:?}")]
    Read {
        /// The key file.
        path: PathBuf,
        /// The error from the filesystem.
        source: io::Error,
    },

    /// The file is neither a PKCS#1 nor a PKCS#8 PEM private key.
    #[error("Decoding key file {path:?} as PKCS#1 ({pkcs1}) or PKCS#8")]
    Decode {
        /// The key file.
        path: PathBuf,
        /// Why the file is not a PKCS#1 key.
        pkcs1: Box<rsa::pkcs1::Error>,
        /// Why the file is not a PKCS#8 key.
        source: rsa::pkcs8::Error,
    },
}

/// Read an RSA private key from a PEM file, in either PKCS#1 or PKCS#8 form.
pub fn read_key_file(path: impl AsRef<Path>) -> Result<rsa::PrivateKey, KeyFileError> {
    let path = path.as_ref();
    let pem = std::fs::read_to_string(path).map_err(|source| KeyFileError::Read {
        path: path.to_path_buf(),
        source,
    })?;

    rsa::PrivateKey::from_pkcs1_pem(&pem).or_else(|pkcs1| {
        rsa::PrivateKey::from_pkcs8_pem(&pem).map_err(|source| KeyFileError::Decode {
            path: path.to_path_buf(),
            pkcs1: Box::new(pkcs1),
            source,
        })
    })
}

impl GithubApp {
    /// Create a new GithubApp whose key is in a PEM file.
    pub fn from_key_file(
        app_id: impl Into<String>,
        path: impl AsRef<Path>,
    ) -> Result<Self, KeyFileError> {
        let key = read_key_file(path)?;
        Ok(GithubApp::new(app_id.into(), Arc::new(key)))
    }
}

#[cfg(test)]
mod tests {
    use rsa::pkcs1::EncodeRsaPrivateKey as _;
    use rsa::pkcs8::{EncodePrivateKey as _, LineEnding};

    use super::*;

    fn test_key() -> rsa::PrivateKey {
        let der = include_bytes!("../test/rsa-2048-private-key.pk8");
        rsa::PrivateKey::from_pkcs8_der(der).unwrap()
    }

    fn load(contents: &str) -> Result<rsa::PrivateKey, KeyFileError> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.pem");
        std::fs::write(&path, contents).unwrap();
        read_key_file(&path)
    }

    #[test]
    fn reads_pkcs1_pem() {
        let pem = test_key().to_pkcs1_pem(LineEnding::LF).unwrap();
        assert!(load(&pem).unwrap() == test_key());
    }

    #[test]
    fn reads_pkcs8_pem() {
        let pem = test_key().to_pkcs8_pem(LineEnding::LF).unwrap();
        assert!(load(&pem).unwrap() == test_key());
    }

    #[test]
    fn rejects_other_contents() {
        assert!(matches!(
            load("not a key"),
            Err(KeyFileError::Decode { .. })
        ));
    }

    #[test]
    fn reports_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            read_key_file(dir.path().join("missing.pem")),
            Err(KeyFileError::Read { .. })
        ));
    }
}
