#![allow(clippy::needless_pass_by_ref_mut)]

use percent_encoding::percent_decode_str;
use std::{fmt, fs::DirEntry, ops::Deref, os::unix::prelude::MetadataExt, path::Path, sync::Arc};
use tokio::io;
use tracing::Instrument;
use url::Url;

use crate::atomic::AtomicFile;
use crate::error::{StorageError, StorageErrorKind};
use camino::{Utf8Path, Utf8PathBuf};
use jiff::Timestamp;

/// Helper to convert io::Error to StorageError with appropriate kind detection
pub(crate) fn io_error_to_storage(engine: &'static str, err: io::Error) -> StorageError {
    let kind = match err.kind() {
        io::ErrorKind::NotFound => StorageErrorKind::NotFound,
        io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
        _ => StorageErrorKind::Io,
    };
    StorageError::new(engine, kind, err)
}

/// A reader stream for file contents.
pub type Reader<'r> = dyn io::AsyncBufRead + Unpin + Send + Sync + 'r;

/// A writer stream for file contents.
pub type Writer<'w> = dyn io::AsyncWrite + Unpin + Send + Sync + 'w;

/// File object metadata, which will be generically provided by the driver.
///
/// This struct only provides common metadata fields, and drivers may provide more specific
/// metadata fields directly.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Metadata {
    /// The size of the file in bytes.
    pub size: u64,

    /// The creation timestamp of the file.
    pub created: Timestamp,
}

/// A storage driver, which provides the ability to interact with a storage backend.
#[async_trait::async_trait]
pub trait Driver: fmt::Debug {
    /// The name of the driver.
    fn name(&self) -> &'static str;

    /// The Url of the driver.
    fn scheme(&self) -> &str;

    /// Delete a file from the storage, by path.
    ///
    /// Deleting a path which is not a file is an error, with kind
    /// [`StorageErrorKind::NotFound`], and leaves the storage unchanged. This includes a path
    /// that names a directory of files, or a path inside a file. Deletes of one file which run
    /// at the same time may each succeed.
    ///
    /// For this and every other operation which reads or removes, a missing bucket is an error
    /// with kind [`StorageErrorKind::BucketNotFound`].
    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError>;

    /// Get the metadata for a file, by path.
    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError>;

    /// Upload a file to the storage, using a reader stream to provide the contents.
    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        reader: &mut Reader<'_>,
    ) -> Result<(), StorageError>;

    /// Download a file from storage, into a writer stream.
    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        writer: &mut Writer<'_>,
    ) -> Result<(), StorageError>;

    /// Download a file from storage, into a local file.
    ///
    /// The download is written to a temporary file beside `local`, which replaces `local` only
    /// once the download has succeeded. If the download fails, or is cancelled part way, `local`
    /// is left unchanged. This protects against failed transfers, not power loss. See
    /// [`AtomicFile`].
    async fn download_file(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &Utf8Path,
    ) -> Result<(), StorageError> {
        tracing::trace!(%remote, %local, "Downloading to file: {local}");

        let mut file = AtomicFile::create(local, None).await?;
        self.download(bucket, remote, file.writer()).await?;
        file.commit().await
    }

    /// Upload a file to storage, from a local file.
    async fn upload_file(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &Utf8Path,
    ) -> Result<(), StorageError> {
        tracing::trace!(%remote, %local, "Uploading from file: {local}");
        let mut file = tokio::io::BufReader::new(
            tokio::fs::File::open(local)
                .await
                .map_err(|e| io_error_to_storage("tokio::fs", e))?,
        );

        self.upload(bucket, remote, &mut file).await
    }

    /// List the files in a bucket, optionally filtered by a prefix.
    ///
    /// The prefix matches whole path components, not strings. `foo` matches `foo` and
    /// `foo/bar`, but not `foobar` or `fo`. A trailing slash is ignored, so `foo/` is the same as
    /// `foo`, and an empty prefix is the same as no prefix. Each name is the full path of a file
    /// within the bucket. Names are returned in no particular order.
    ///
    /// An empty bucket lists nothing, but a missing bucket is an error, with kind
    /// [`StorageErrorKind::BucketNotFound`]. Listing must not create anything in the storage.
    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError>;

    /// Get an adaptor which accepts Url objects instead of explicit
    /// bucket and path pairs, and forwards those on to the underlying
    /// driver using `Driver::parse_url` to identify the bucket and
    /// path components.
    fn uri<'d>(&'d self) -> DriverUri<&'d Self>
    where
        Self: Sized + 'd,
    {
        DriverUri { driver: self }
    }

    /// Parse a Url object to extract the bucket and remote path.
    ///
    /// The host is the bucket, and the path is the remote name, which is
    /// percent-decoded (so `b2://bucket/my%20file` names `my file`).
    fn parse_url<'u>(&self, url: &'u Url) -> Result<(&'u str, Utf8PathBuf), StorageError> {
        if url.scheme() != self.scheme() {
            let err = std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "Invalid scheme: expected {}, got {}",
                    self.scheme(),
                    url.scheme()
                ),
            );
            return Err(StorageError::new(
                self.name(),
                StorageErrorKind::InvalidRequest,
                err,
            ));
        }

        let bucket = url
            .host_str()
            .filter(|host| !host.is_empty())
            .ok_or_else(|| {
                StorageError::new(
                    self.name(),
                    StorageErrorKind::InvalidRequest,
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("Missing host: invalid Url {url}"),
                    ),
                )
            })?;
        let path = decoded_path(self.name(), url)?;
        let remote = Utf8PathBuf::from(path.trim_start_matches('/'));

        Ok((bucket, remote))
    }
}

/// Percent-decode the path of a storage URL.
///
/// The result keeps its leading `/`, as a file path needs it.
fn decoded_path(engine: &'static str, url: &Url) -> Result<String, StorageError> {
    percent_decode_str(url.path())
        .decode_utf8()
        .map(|path| path.into_owned())
        .map_err(|_| {
            StorageError::new(
                engine,
                StorageErrorKind::InvalidRequest,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("Path is not valid UTF-8: invalid Url {url}"),
                ),
            )
        })
}

/// An adaptor which accepts Url objects instead of explicit
/// bucket and path pairs, and forwards those on to the underlying
/// driver using `Driver::parse_url` to identify the bucket and
/// path components.
#[derive(Debug)]
pub struct DriverUri<D> {
    driver: D,
}

macro_rules! forward_uri {
    ($here:ident.$driver:ident.$method:ident($url:expr)) => {
        async {
            let (bucket, remote) = $here.$driver.parse_url($url)?;
            $here.$driver.$method(bucket, &remote).await
        }
    };
    ($here:ident.$driver:ident.$method:ident($url:expr,$($args:expr),+)) => {
        async {
            let (bucket, remote) = $here.$driver.parse_url($url)?;
            $here.$driver.$method(bucket, &remote, $($args),+).await
        }
    };
}

/// An adaptor which accepts Url objects instead of explicit
/// bucket and path pairs, and forwards those on to the underlying
/// driver using `Driver::parse_url` to identify the bucket and
/// path components.
impl<D> DriverUri<D>
where
    D: Driver + Send + Sync + 'static,
{
    /// Create a new driver URI adaptor.
    pub fn new(driver: D) -> Self {
        Self { driver }
    }

    /// Delete a file from the storage, by path.
    pub async fn delete(&self, url: &Url) -> Result<(), StorageError> {
        forward_uri!(self.driver.delete(url)).await
    }

    /// Get the metadata for a file, by path.
    pub async fn metadata(&self, url: &Url) -> Result<Metadata, StorageError> {
        forward_uri!(self.driver.metadata(url)).await
    }

    /// Upload a file to the storage, using a reader stream to provide the contents.
    pub async fn upload(&self, url: &Url, reader: &mut Reader<'_>) -> Result<(), StorageError> {
        forward_uri!(self.driver.upload(url, reader)).await
    }

    /// Download a file from storage, into a writer stream.
    pub async fn download(&self, url: &Url, writer: &mut Writer<'_>) -> Result<(), StorageError> {
        forward_uri!(self.driver.download(url, writer)).await
    }

    /// Donwload a file from storage, into a local file.
    pub async fn download_file(&self, url: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        forward_uri!(self.driver.download_file(url, local)).await
    }

    /// Upload a file to storage, from a local file.
    pub async fn upload_file(&self, url: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        forward_uri!(self.driver.upload_file(url, local)).await
    }

    /// List the files in a bucket, optionally filtered by a prefix.
    pub async fn list(&self, url: &Url) -> Result<Vec<String>, StorageError> {
        let (bucket, prefix) = self.driver.parse_url(url)?;
        self.driver.list(bucket, Some(&prefix)).await
    }
}

impl DriverUri<()> {
    /// Create a new driver for the file system.
    pub fn file() -> Self {
        Self { driver: () }
    }

    /// Delete a file from the storage, by path.
    pub async fn delete(&self, url: &Url) -> Result<(), StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        tokio::fs::remove_file(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        Ok(())
    }

    /// Get the metadata for a file, by path.
    pub async fn metadata(&self, url: &Url) -> Result<Metadata, StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        let metadata = tokio::fs::metadata(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        Ok(Metadata {
            size: metadata.size(),
            created: metadata
                .created()
                .map_err(|e| io_error_to_storage("tokio::fs", e))?
                .try_into()
                .map_err(|e| StorageError::new("tokio::fs", StorageErrorKind::Io, e))?,
        })
    }

    /// Upload a file to the storage, using a reader stream to provide the contents.
    pub async fn upload(&self, url: &Url, reader: &mut Reader<'_>) -> Result<(), StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        tokio::io::copy(reader, &mut file)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        Ok(())
    }

    /// Download a file from storage, into a writer stream.
    pub async fn download(&self, url: &Url, writer: &mut Writer<'_>) -> Result<(), StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        let mut file = tokio::fs::File::open(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        tokio::io::copy(&mut file, writer)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        Ok(())
    }

    /// Download a file from storage, into a local file.
    ///
    /// As with `Driver::download_file`, `local` is replaced only once the copy has succeeded,
    /// and is left unchanged if the copy fails.
    pub async fn download_file(&self, url: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        let mut src = tokio::fs::File::open(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        let mut dst = AtomicFile::create(local, None).await?;
        tokio::io::copy(&mut src, dst.writer())
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        dst.commit().await
    }

    /// Upload a file to storage, from a local file.
    pub async fn upload_file(&self, url: &Url, local: &Utf8Path) -> Result<(), StorageError> {
        assert_eq!(url.scheme(), "file");
        let path = decoded_path("tokio::fs", url)?;
        let mut src = tokio::fs::File::open(local)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        let mut dst = tokio::fs::File::create(path)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        tokio::io::copy(&mut src, &mut dst)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        Ok(())
    }

    /// List the files in a bucket, optionally filtered by a prefix.
    pub async fn list(&self, uri: &Url) -> Result<Vec<String>, StorageError> {
        assert_eq!(uri.scheme(), "file");
        let path = decoded_path("tokio::fs", uri)?;

        let files = tokio::task::spawn_blocking(move || {
            let mut files: Vec<_> = Vec::new();
            fn visit_dirs(dir: &Path, cb: &mut dyn FnMut(&DirEntry)) -> io::Result<()> {
                if dir.is_dir() {
                    for entry in std::fs::read_dir(dir)? {
                        let entry = entry?;
                        let path = entry.path();
                        if path.is_dir() {
                            visit_dirs(&path, cb)?;
                        } else {
                            cb(&entry);
                        }
                    }
                }
                Ok(())
            }

            visit_dirs(
                Path::new(&path),
                &mut (|entry| files.push(entry.path().to_string_lossy().to_string())),
            )
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;

            Ok::<_, StorageError>(files)
        })
        .in_current_span()
        .await
        .map_err(|e| StorageError::new("tokio::fs", StorageErrorKind::Other, e))??;
        Ok(files)
    }
}

#[async_trait::async_trait]
impl<D> Driver for Arc<D>
where
    D: ?Sized + Driver + Sync + Send + 'static,
{
    fn name(&self) -> &'static str {
        self.deref().name()
    }

    fn scheme(&self) -> &str {
        self.deref().scheme()
    }

    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        self.deref().delete(bucket, remote).await
    }

    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError> {
        self.deref().metadata(bucket, remote).await
    }

    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        reader: &mut Reader<'_>,
    ) -> Result<(), StorageError> {
        self.deref().upload(bucket, remote, reader).await
    }

    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        writer: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        self.deref().download(bucket, remote, writer).await
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError> {
        self.deref().list(bucket, prefix).await
    }
}

#[async_trait::async_trait]
impl<D> Driver for &D
where
    D: ?Sized + Driver + Sync + Send + 'static,
{
    fn name(&self) -> &'static str {
        (*self).name()
    }

    /// The Url of the driver.
    fn scheme(&self) -> &str {
        (*self).scheme()
    }

    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        (**self).delete(bucket, remote).await
    }

    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError> {
        (**self).metadata(bucket, remote).await
    }

    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        reader: &mut Reader<'_>,
    ) -> Result<(), StorageError> {
        (**self).upload(bucket, remote, reader).await
    }

    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        writer: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        (**self).download(bucket, remote, writer).await
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError> {
        (**self).list(bucket, prefix).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use std::os::unix::fs::{FileTypeExt, PermissionsExt, symlink};
    use std::path::Path;
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;
    use tokio::sync::Notify;
    use url::Url;

    static_assertions::assert_obj_safe!(Driver);

    /// What the mock driver does when a download is requested.
    #[derive(Debug, Clone, Copy)]
    enum Transfer {
        /// The object does not exist.
        Missing,
        /// Send these bytes, then fail.
        FailAfter(&'static [u8]),
        /// Send these bytes, then never finish.
        HangAfter(&'static [u8]),
        /// Send these bytes and finish.
        Complete(&'static [u8]),
    }

    /// A driver which only implements downloads, as scripted by `transfer`.
    #[derive(Debug)]
    struct MockDriver {
        transfer: Transfer,
        /// Notified once a `HangAfter` transfer has written its bytes.
        started: Arc<Notify>,
    }

    impl MockDriver {
        fn new(transfer: Transfer) -> Self {
            Self {
                transfer,
                started: Arc::new(Notify::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Driver for MockDriver {
        fn name(&self) -> &'static str {
            "mock"
        }

        fn scheme(&self) -> &str {
            "mock"
        }

        async fn delete(&self, _bucket: &str, _remote: &Utf8Path) -> Result<(), StorageError> {
            unimplemented!("not used by these tests")
        }

        async fn metadata(
            &self,
            _bucket: &str,
            _remote: &Utf8Path,
        ) -> Result<Metadata, StorageError> {
            unimplemented!("not used by these tests")
        }

        async fn upload(
            &self,
            _bucket: &str,
            _remote: &Utf8Path,
            _reader: &mut Reader<'_>,
        ) -> Result<(), StorageError> {
            unimplemented!("not used by these tests")
        }

        async fn download(
            &self,
            _bucket: &str,
            _remote: &Utf8Path,
            writer: &mut Writer<'_>,
        ) -> Result<(), StorageError> {
            match self.transfer {
                Transfer::Missing => Err(StorageError::new(
                    "mock",
                    StorageErrorKind::NotFound,
                    std::io::Error::new(std::io::ErrorKind::NotFound, "no such object"),
                )),
                Transfer::FailAfter(bytes) => {
                    writer.write_all(bytes).await.unwrap();
                    Err(StorageError::new(
                        "mock",
                        StorageErrorKind::Io,
                        std::io::Error::other("connection reset"),
                    ))
                }
                Transfer::HangAfter(bytes) => {
                    writer.write_all(bytes).await.unwrap();
                    writer.flush().await.unwrap();
                    self.started.notify_one();
                    std::future::pending().await
                }
                Transfer::Complete(bytes) => {
                    writer.write_all(bytes).await.unwrap();
                    Ok(())
                }
            }
        }

        async fn list(
            &self,
            _bucket: &str,
            _prefix: Option<&Utf8Path>,
        ) -> Result<Vec<String>, StorageError> {
            unimplemented!("not used by these tests")
        }
    }

    fn utf8_tempdir() -> (tempfile::TempDir, Utf8PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let path = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        (tmp, path)
    }

    /// The sorted names of the entries directly inside `dir`.
    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn file_uri(path: &Utf8Path) -> Url {
        format!("file://localhost{path}").parse().unwrap()
    }

    #[tokio::test]
    async fn missing_object_keeps_existing_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("precious");
        std::fs::write(&local, b"precious").unwrap();

        let driver = MockDriver::new(Transfer::Missing);
        let err = driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap_err();

        assert_eq!(err.kind(), StorageErrorKind::NotFound);
        assert_eq!(std::fs::read(&local).unwrap(), b"precious");
        assert_eq!(names(dir.as_std_path()), ["precious"]);
    }

    #[tokio::test]
    async fn failed_transfer_keeps_existing_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("precious");
        std::fs::write(&local, b"precious").unwrap();

        let driver = MockDriver::new(Transfer::FailAfter(b"partial"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap_err();

        assert_eq!(std::fs::read(&local).unwrap(), b"precious");
        assert_eq!(names(dir.as_std_path()), ["precious"]);
    }

    #[tokio::test]
    async fn failed_transfer_creates_no_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("new.txt");

        let driver = MockDriver::new(Transfer::FailAfter(b"partial"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap_err();

        assert!(!local.exists());
        assert!(names(dir.as_std_path()).is_empty());
    }

    /// Download through a generic driver, as callers which are generic over `D: Driver` do.
    async fn download_generic<D: Driver + Sync>(driver: D, local: &Utf8Path) {
        driver
            .download_file("bkt", Utf8Path::new("obj"), local)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn driver_through_reference_delegates_to_inner_driver() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("file");

        let driver = MockDriver::new(Transfer::Complete(b"hello"));
        download_generic(&driver, &local).await;

        assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn complete_transfer_replaces_contents() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("file");
        std::fs::write(&local, b"old contents, longer than the new ones").unwrap();

        let driver = MockDriver::new(Transfer::Complete(b"new"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"new");
        assert_eq!(names(dir.as_std_path()), ["file"]);
    }

    #[tokio::test]
    async fn dropped_download_keeps_existing_file_and_leaves_no_temp_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("precious");
        std::fs::write(&local, b"precious").unwrap();

        let driver = MockDriver::new(Transfer::HangAfter(b"partial"));
        let started = driver.started.clone();
        tokio::select! {
            result = driver.download_file("bkt", Utf8Path::new("obj"), &local) => {
                panic!("download finished unexpectedly: {result:?}");
            }
            () = started.notified() => {}
        }

        assert_eq!(std::fs::read(&local).unwrap(), b"precious");
        assert_eq!(names(dir.as_std_path()), ["precious"]);
    }

    #[tokio::test]
    async fn missing_parent_directories_are_created() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("a/b/file.txt");

        let driver = MockDriver::new(Transfer::Complete(b"hello"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn new_file_mode_matches_file_create() {
        let (_tmp, dir) = utf8_tempdir();
        let reference = dir.join("reference");
        std::fs::File::create(&reference).unwrap();
        let local = dir.join("downloaded");

        let driver = MockDriver::new(Transfer::Complete(b"hello"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap();

        let expected = std::fs::metadata(&reference).unwrap().permissions().mode() & 0o777;
        let actual = std::fs::metadata(&local).unwrap().permissions().mode() & 0o777;
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn existing_file_mode_is_kept() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("file");
        std::fs::write(&local, b"old").unwrap();
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o640)).unwrap();

        let driver = MockDriver::new(Transfer::Complete(b"new"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"new");
        let mode = std::fs::metadata(&local).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
    }

    #[tokio::test]
    async fn read_only_file_is_not_replaced() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("file");
        std::fs::write(&local, b"old").unwrap();
        std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&local).is_ok() {
            // Root can write to any file.
            return;
        }

        let driver = MockDriver::new(Transfer::Complete(b"new"));
        let err = driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap_err();

        assert_eq!(err.kind(), StorageErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&local).unwrap(), b"old");
        assert_eq!(names(dir.as_std_path()), ["file"]);
    }

    #[tokio::test]
    async fn symlink_destination_is_written_through() {
        let (_tmp, dir) = utf8_tempdir();
        let target = dir.join("real.txt");
        std::fs::write(&target, b"old").unwrap();
        let link = dir.join("link.txt");
        symlink("real.txt", &link).unwrap();

        let driver = MockDriver::new(Transfer::Complete(b"new"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &link)
            .await
            .unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert_eq!(names(dir.as_std_path()), ["link.txt", "real.txt"]);
    }

    #[tokio::test]
    async fn directory_destination_is_an_error() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("sub");
        std::fs::create_dir(&local).unwrap();

        let driver = MockDriver::new(Transfer::Complete(b"new"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &local)
            .await
            .unwrap_err();

        assert!(local.is_dir());
        assert!(names(dir.as_std_path()) == ["sub"]);
    }

    #[tokio::test]
    async fn fifo_destination_is_written_directly() {
        let (_tmp, dir) = utf8_tempdir();
        let fifo = dir.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(fifo.as_std_path())
            .status()
            .unwrap();
        assert!(status.success());

        let reader_path = fifo.clone();
        let reader = std::thread::spawn(move || std::fs::read(reader_path).unwrap());

        let driver = MockDriver::new(Transfer::Complete(b"data"));
        driver
            .download_file("bkt", Utf8Path::new("obj"), &fifo)
            .await
            .unwrap();

        assert_eq!(reader.join().unwrap(), b"data");
        assert!(
            std::fs::symlink_metadata(&fifo)
                .unwrap()
                .file_type()
                .is_fifo()
        );
        assert_eq!(names(dir.as_std_path()), ["pipe"]);
    }

    #[tokio::test]
    async fn file_driver_missing_source_keeps_existing_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("precious");
        std::fs::write(&local, b"precious").unwrap();
        let source = dir.join("missing-source");

        DriverUri::file()
            .download_file(&file_uri(&source), &local)
            .await
            .unwrap_err();

        assert_eq!(std::fs::read(&local).unwrap(), b"precious");
        assert_eq!(names(dir.as_std_path()), ["precious"]);
    }

    #[tokio::test]
    async fn file_driver_failed_copy_keeps_existing_file() {
        let (_tmp, dir) = utf8_tempdir();
        let local = dir.join("precious");
        std::fs::write(&local, b"precious").unwrap();
        // A directory opens for reading on Unix, but reading it fails part way through.
        let source = dir.join("source-dir");
        std::fs::create_dir(&source).unwrap();

        DriverUri::file()
            .download_file(&file_uri(&source), &local)
            .await
            .unwrap_err();

        assert_eq!(std::fs::read(&local).unwrap(), b"precious");
        assert_eq!(names(dir.as_std_path()), ["precious", "source-dir"]);
    }

    #[tokio::test]
    async fn file_driver_success_replaces_contents() {
        let (_tmp, dir) = utf8_tempdir();
        let source = dir.join("source");
        std::fs::write(&source, b"new contents").unwrap();
        let local = dir.join("local");
        std::fs::write(&local, b"old").unwrap();

        DriverUri::file()
            .download_file(&file_uri(&source), &local)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"new contents");
        assert_eq!(names(dir.as_std_path()), ["local", "source"]);
    }

    #[tokio::test]
    async fn file_driver_creates_missing_parent_directories() {
        let (_tmp, dir) = utf8_tempdir();
        let source = dir.join("source");
        std::fs::write(&source, b"hello").unwrap();
        let local = dir.join("a/b/local");

        DriverUri::file()
            .download_file(&file_uri(&source), &local)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    }

    #[test]
    fn parse_url_decodes_remote_path() {
        let driver = MockDriver::new(Transfer::Missing);
        let url = Url::parse("mock://bkt/my%20file%3F.txt").unwrap();

        let (bucket, remote) = driver.parse_url(&url).unwrap();

        assert_eq!(bucket, "bkt");
        assert_eq!(remote, Utf8Path::new("my file?.txt"));
    }

    #[test]
    fn parse_url_rejects_invalid_utf8_path() {
        let driver = MockDriver::new(Transfer::Missing);
        let url = Url::parse("mock://bkt/%FF").unwrap();

        let err = driver.parse_url(&url).unwrap_err();

        assert_eq!(err.kind(), StorageErrorKind::InvalidRequest);
    }

    #[test]
    fn parse_url_requires_host() {
        let driver = MockDriver::new(Transfer::Missing);
        let url = Url::parse("mock:///obj").unwrap();

        let err = driver.parse_url(&url).unwrap_err();

        assert_eq!(err.kind(), StorageErrorKind::InvalidRequest);
    }

    #[tokio::test]
    async fn file_driver_accepts_empty_host_form() {
        let (_tmp, dir) = utf8_tempdir();
        let source = dir.join("my file");
        std::fs::write(&source, b"hello").unwrap();
        let local = dir.join("local");
        let encoded = source.as_str().replace(' ', "%20");
        let url = Url::parse(&format!("file://{encoded}")).unwrap();

        DriverUri::file().download_file(&url, &local).await.unwrap();

        assert_eq!(std::fs::read(&local).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn file_driver_decodes_path() {
        let (_tmp, dir) = utf8_tempdir();
        let source = dir.join("my file");
        std::fs::write(&source, b"hello").unwrap();
        let url = Url::parse(&format!(
            "file://localhost{}",
            source.as_str().replace(' ', "%20")
        ))
        .unwrap();

        let metadata = DriverUri::file().metadata(&url).await.unwrap();

        assert_eq!(metadata.size, 5);
    }
}
