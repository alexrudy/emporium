//! A storage backend that can use multiple drivers based on the URI scheme,
//! and possibly the bucket.

#![allow(clippy::needless_pass_by_ref_mut)]
use std::collections::HashMap;

use camino::Utf8Path;
use storage_driver::{Driver, DriverUri, Metadata, StorageError, StorageErrorKind};
use tokio::io;
use url::Url;

use crate::Storage;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Key {
    scheme: String,
    bucket: Option<String>,
}

/// A storage backend that can use multiple drivers based on the URI scheme,
/// and possibly the bucket.
#[derive(Debug, Default)]
pub struct MultiStorage {
    drivers: HashMap<Key, Storage>,
}

macro_rules! forward_driver {
    ($this:ident.$method:ident($url:expr)) => {
        async {
            let _span = tracing::trace_span!("multi", method=%stringify!($method));
            if $url.scheme() == "file" {
                tracing::trace!(method=%stringify!($method), "Using file driver");
                return DriverUri::file().$method($url).await;
            }
            let driver = $this
                .get($url)?
                .ok_or_else(|| {
                    StorageError::new(
                        "multi driver",
                        StorageErrorKind::InvalidRequest,
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("Driver for {}:// not found", $url.scheme())
                        )
                    )
                })?;
            tracing::trace!(method=%stringify!($method), driver=%driver.name(), "Using {} driver", driver.name());

            driver.uri().$method($url).await
        }
    };


    ($this:ident.$method:ident($url:expr, $($args:expr),+)) => {
        async {
            if $url.scheme() == "file" {
                return DriverUri::file().$method($url,$($args),+).await;
            }
            let driver = $this
                .get($url)?
                .ok_or_else(|| {
                    StorageError::new(
                        "multi driver",
                        StorageErrorKind::InvalidRequest,
                        std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            format!("Driver for {}:// not found", $url.scheme())
                        )
                    )
                })?;

            driver.uri().$method($url,$($args),+).await
        }
    };


}

impl MultiStorage {
    /// Create a new `MultiStorage` instance, with no drivers.
    pub fn new() -> Self {
        Self {
            drivers: HashMap::new(),
        }
    }

    /// Add a new driver to the storage backend, applicable to all URIs with the
    /// same scheme.
    pub fn add<D>(&mut self, driver: D)
    where
        D: Driver + Send + Sync + 'static,
    {
        assert_ne!(driver.scheme(), "file");
        self.drivers.insert(
            Key {
                scheme: driver.scheme().into(),
                bucket: None,
            },
            driver.into(),
        );
    }

    /// Get a driver for the given URI.
    pub fn get(&self, uri: &Url) -> Result<Option<&Storage>, StorageError> {
        let bucket = uri.host_str();

        if let Some(s) = self.drivers.get(&Key {
            scheme: uri.scheme().to_owned(),
            bucket: bucket.map(|s| s.to_owned()),
        }) {
            return Ok(Some(s));
        }

        if let Some(s) = self.drivers.get(&Key {
            scheme: uri.scheme().to_owned(),
            bucket: None,
        }) {
            return Ok(Some(s));
        }

        Ok(None)
    }

    /// Get file metadata.
    pub async fn metadata(&self, uri: &Url) -> Result<Metadata, StorageError> {
        forward_driver!(self.metadata(uri)).await
    }

    /// Download a file to a writer.
    pub async fn download<'d, W>(&'d self, uri: &Url, writer: &mut W) -> Result<(), StorageError>
    where
        W: io::AsyncWrite + Unpin + Send + Sync + 'd,
    {
        forward_driver!(self.download(uri, writer)).await
    }

    /// Upload a file from a reader.
    pub async fn upload<'d, R>(&'d self, uri: &Url, reader: &mut R) -> Result<(), StorageError>
    where
        R: io::AsyncBufRead + Unpin + Send + Sync + 'd,
    {
        forward_driver!(self.upload(uri, reader)).await
    }

    /// Upload a file from a reader.
    pub async fn upload_file(&self, uri: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        forward_driver!(self.upload_file(uri, local)).await
    }

    /// Download a file to a local path.
    pub async fn download_file(&self, uri: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        forward_driver!(self.download_file(uri, local)).await
    }

    /// List files in a directory.
    pub async fn list(&self, uri: &Url) -> Result<Vec<String>, StorageError> {
        forward_driver!(self.list(uri)).await
    }

    /// Delete a file.
    pub async fn delete(&self, uri: &Url) -> Result<(), StorageError> {
        forward_driver!(self.delete(uri)).await
    }
}

#[cfg(test)]
mod tests {
    use url::Url;

    #[test]
    fn parse_b2_url() {
        let url = Url::parse("b2://bucket/path/to/file").unwrap();
        assert_eq!(url.scheme(), "b2");
        assert_eq!(url.host_str(), Some("bucket"));
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_s3_url() {
        let url = Url::parse("s3://bucket/path/to/file").unwrap();
        assert_eq!(url.scheme(), "s3");
        assert_eq!(url.host_str(), Some("bucket"));
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_local_url() {
        let url = Url::parse("local://bucket/path/to/file").unwrap();
        assert_eq!(url.scheme(), "local");
        assert_eq!(url.host_str(), Some("bucket"));
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_tmp_url() {
        let url = Url::parse("tmp://bucket/path/to/file").unwrap();
        assert_eq!(url.scheme(), "tmp");
        assert_eq!(url.host_str(), Some("bucket"));
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_memory_url() {
        let url = Url::parse("memory://bucket/path/to/file").unwrap();
        assert_eq!(url.scheme(), "memory");
        assert_eq!(url.host_str(), Some("bucket"));
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_file_url() {
        let url = Url::parse("file:///path/to/file").unwrap();
        assert_eq!(url.scheme(), "file");
        assert_eq!(url.host_str(), None);
        assert_eq!(url.path(), "/path/to/file");
    }

    #[test]
    fn parse_file_localhost_url() {
        let url = Url::parse("file://localhost/path/to/file").unwrap();
        assert_eq!(url.scheme(), "file");
        assert_eq!(url.host_str(), None);
        assert_eq!(url.path(), "/path/to/file");
    }

    #[tokio::test]
    async fn file_url_without_host_reads_decoded_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("my file.txt");
        std::fs::write(&path, b"hello").unwrap();
        let encoded = path.to_str().unwrap().replace(' ', "%20");
        let url = Url::parse(&format!("file://{encoded}")).unwrap();

        let storage = super::MultiStorage::new();
        let metadata = storage.metadata(&url).await.unwrap();

        assert_eq!(metadata.size, 5);
    }
}
