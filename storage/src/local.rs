use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
use tokio::io::AsyncWriteExt;
use tracing::instrument;

use storage_driver::{
    AtomicFile, Driver, Metadata, Reader, StorageError, StorageErrorKind, Writer,
};

/// The directory, beside `b`, where uploads are written before they replace an object.
///
/// It is outside `b`, so a temporary file is never listed as an object.
const TEMP_DIR: &str = "tmp";

/// The directory, inside a bucket's directory, which holds the bucket's objects.
const BUCKET_DIR: &str = "b";

/// Helper to convert io::Error to StorageError with appropriate kind detection
fn io_error_to_storage(engine: &'static str, err: std::io::Error) -> StorageError {
    let kind = match err.kind() {
        std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
        std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
        _ => StorageErrorKind::Io,
    };
    StorageError::new(engine, kind, err)
}

/// A storage driver that stores files on the local filesystem.
#[derive(Debug)]
pub struct LocalDriver {
    root: Utf8PathBuf,
}

impl LocalDriver {
    /// Create a new `LocalDriver` instance, storing files in the given directory.
    pub fn new(root: Utf8PathBuf) -> Self {
        Self { root }
    }

    /// Build an `InvalidRequest` error for a bucket or remote path which would
    /// resolve outside of the root.
    fn invalid_request(&self, bucket: &str, remote: Option<&str>, reason: &str) -> StorageError {
        let mut builder = StorageError::builder(
            self.name(),
            StorageErrorKind::InvalidRequest,
            std::io::Error::new(std::io::ErrorKind::InvalidInput, reason.to_string()),
        )
        .bucket(bucket);
        if let Some(remote) = remote {
            builder = builder.path(remote);
        }
        builder.build()
    }

    /// The directory holding a bucket's objects and temporary files, under the root.
    ///
    /// The bucket must be exactly one normal path component, so that joining it
    /// onto the root stays inside the root.
    fn bucket_dir(&self, bucket: &str, remote: Option<&str>) -> Result<Utf8PathBuf, StorageError> {
        let mut components = Utf8Path::new(bucket).components();
        match (components.next(), components.next()) {
            (Some(Utf8Component::Normal(name)), None) if name == bucket => {}
            _ => {
                return Err(self.invalid_request(
                    bucket,
                    remote,
                    "bucket must be a single normal path component",
                ));
            }
        }

        Ok(self.root.join(bucket))
    }

    /// The directory holding a bucket's objects, under the root.
    fn bucket_root(&self, bucket: &str, remote: Option<&str>) -> Result<Utf8PathBuf, StorageError> {
        let mut path = self.bucket_dir(bucket, remote)?;
        path.push(BUCKET_DIR);
        Ok(path)
    }

    /// Check that a remote path is non-empty and has only normal components.
    ///
    /// `..`, `.`, absolute paths and path prefixes would all resolve outside the
    /// bucket directory when joined onto it, so they are rejected.
    fn check_remote(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        if remote.as_str().is_empty() {
            return Err(self.invalid_request(
                bucket,
                Some(remote.as_str()),
                "remote path is empty",
            ));
        }
        if remote
            .components()
            .any(|component| !matches!(component, Utf8Component::Normal(_)))
        {
            return Err(self.invalid_request(
                bucket,
                Some(remote.as_str()),
                "remote path must contain only normal components",
            ));
        }
        Ok(())
    }

    /// Whether a bucket's directory exists under the root.
    ///
    /// A bucket exists once it has been written to. Looking it up never creates it.
    async fn bucket_exists(&self, bucket_dir: &Utf8Path) -> Result<bool, StorageError> {
        match tokio::fs::metadata(bucket_dir).await {
            Ok(_) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(io_error_to_storage(self.name(), err)),
        }
    }

    /// Build a `NotFound` error for a bucket which has never been written to.
    fn bucket_not_found(&self, bucket: &str) -> StorageError {
        StorageError::builder(
            self.name(),
            StorageErrorKind::NotFound,
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Bucket not found: {bucket}"),
            ),
        )
        .bucket(bucket)
        .context("bucket not found")
        .build()
    }

    /// The file path for a remote object in a bucket.
    ///
    /// Both the bucket and the remote path are validated here, before any
    /// filesystem call, so callers can create directories only after this succeeds.
    fn path(&self, bucket: &str, remote: &Utf8Path) -> Result<Utf8PathBuf, StorageError> {
        let mut path = self.bucket_root(bucket, Some(remote.as_str()))?;
        self.check_remote(bucket, remote)?;
        path.push(remote);
        Ok(path)
    }
}

#[async_trait::async_trait]
impl Driver for LocalDriver {
    fn name(&self) -> &'static str {
        "local"
    }

    fn scheme(&self) -> &str {
        "local"
    }

    async fn metadata(&self, bucket: &str, remote: &Utf8Path) -> Result<Metadata, StorageError> {
        let remote = self.path(bucket, remote)?;
        let metadata = tokio::fs::metadata(&remote).await.map_err(|err| {
            let kind = match err.kind() {
                std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
                std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
                _ => StorageErrorKind::Io,
            };
            StorageError::builder(self.name(), kind, err)
                .bucket(bucket)
                .path(remote.as_str())
                .build()
        })?;
        Ok(Metadata {
            size: metadata.len(),
            created: metadata
                .created()
                .map_err(|err| io_error_to_storage(self.name(), err))?
                .try_into()
                .map_err(|err| StorageError::new(self.name(), StorageErrorKind::Io, err))?,
        })
    }

    async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
        let path = self.path(bucket, remote)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            // Nothing is stored at the path, so there is nothing to delete. A missing bucket
            // is still an error.
            Err(err) if is_missing_path(&err) => {
                if self
                    .bucket_exists(&self.bucket_dir(bucket, Some(remote.as_str()))?)
                    .await?
                {
                    Ok(())
                } else {
                    Err(self.bucket_not_found(bucket))
                }
            }
            Err(err) => {
                let kind = match err.kind() {
                    std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
                    std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
                    _ => StorageErrorKind::Io,
                };
                Err(StorageError::builder(self.name(), kind, err)
                    .bucket(bucket)
                    .path(path.as_str())
                    .build())
            }
        }
    }

    /// Upload an object to the bucket.
    ///
    /// The contents are written to a temporary file under the bucket's `tmp` directory, which
    /// replaces the object only once the upload has succeeded. A failed or cancelled upload
    /// leaves any existing object unchanged. This protects against failed transfers, not power
    /// loss.
    async fn upload(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Reader<'_>,
    ) -> Result<(), StorageError> {
        let temp_dir = self
            .bucket_dir(bucket, Some(remote.as_str()))?
            .join(TEMP_DIR);
        let remote = self.path(bucket, remote)?;

        let mut object = AtomicFile::create(&remote, Some(&temp_dir)).await?;
        tokio::io::copy(local, object.writer())
            .await
            .map_err(|err| io_error_to_storage(self.name(), err))?;
        object.commit().await
    }
    async fn download(
        &self,
        bucket: &str,
        remote: &Utf8Path,
        local: &mut Writer<'_>,
    ) -> Result<(), StorageError> {
        let remote = self.path(bucket, remote)?;

        let mut reader =
            tokio::io::BufReader::new(tokio::fs::File::open(&remote).await.map_err(|err| {
                let kind = match err.kind() {
                    std::io::ErrorKind::NotFound => StorageErrorKind::NotFound,
                    std::io::ErrorKind::PermissionDenied => StorageErrorKind::PermissionDenied,
                    _ => StorageErrorKind::Io,
                };
                StorageError::builder(self.name(), kind, err)
                    .bucket(bucket)
                    .path(remote.as_str())
                    .build()
            })?);

        tokio::io::copy(&mut reader, local)
            .await
            .map_err(|err| io_error_to_storage(self.name(), err))?;

        local
            .flush()
            .await
            .map_err(|err| io_error_to_storage(self.name(), err))?;

        Ok(())
    }

    #[instrument(skip(self), "local::list", level = "debug", fields(bucket=%bucket, prefix=%prefix.as_ref().map(|p| p.as_str()).unwrap_or("")))]
    async fn list(
        &self,
        bucket: &str,
        prefix: Option<&Utf8Path>,
    ) -> Result<Vec<String>, StorageError> {
        // An empty prefix lists the whole bucket, the same as no prefix.
        let prefix = prefix.filter(|part| !part.as_str().is_empty());
        let bucket_dir = self.bucket_dir(bucket, prefix.map(|part| part.as_str()))?;
        // Only the components of the prefix matter, so a trailing slash is dropped.
        let prefix = match prefix {
            Some(part) => {
                self.check_remote(bucket, part)?;
                Some(part.components().collect::<Utf8PathBuf>())
            }
            None => None,
        };

        if !self.bucket_exists(&bucket_dir).await? {
            return Err(self.bucket_not_found(bucket));
        }

        let root = bucket_dir.join(BUCKET_DIR);
        tracing::trace!(%root, ?prefix, "Searching directory tree");

        let span = tracing::Span::current();
        let items = tokio::task::spawn_blocking(move || {
            span.in_scope(|| collect_list(&root, prefix.as_deref()))
        })
        .await
        .map_err(|err| StorageError::new(self.name(), StorageErrorKind::Other, err))?
        .map_err(|err| io_error_to_storage(self.name(), err))?;

        if items.is_empty() {
            tracing::trace!("No remote entries found");
            return Ok(Vec::new());
        }

        tracing::debug!("Found {} entries", items.len());

        Ok(items.into_iter().map(|p| p.to_string()).collect())
    }
}

/// Whether an error from a path operation means that nothing is stored at the path.
///
/// A path inside a file is not a directory, and a directory is not a file, so neither can be
/// an object.
fn is_missing_path(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound
            | std::io::ErrorKind::NotADirectory
            | std::io::ErrorKind::IsADirectory
    )
}

/// The objects in `root` which match `prefix`, as paths within the bucket.
///
/// A prefix matches whole path components. It matches the object at the prefix itself, and
/// every object below it if the prefix is a directory. Both are found directly, so the walk
/// only covers the prefix's own directory.
fn collect_list(root: &Utf8Path, prefix: Option<&Utf8Path>) -> std::io::Result<Vec<Utf8PathBuf>> {
    let start = match prefix {
        Some(part) => root.join(part),
        None => root.to_owned(),
    };

    let metadata = match std::fs::metadata(&start) {
        Ok(metadata) => metadata,
        Err(err) if is_missing_path(&err) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    if metadata.is_file() {
        return Ok(prefix.map(|part| part.to_owned()).into_iter().collect());
    }

    let mut files = Vec::new();
    visit(&start, &mut files)?;

    Ok(files
        .into_iter()
        .filter_map(|p| {
            tracing::trace!(path=%p, prefix=?prefix, "processing path");
            let relative = p.strip_prefix(&start).ok()?;
            Some(match prefix {
                Some(part) => part.join(relative),
                None => relative.to_owned(),
            })
        })
        .collect())
}

fn visit(path: &Utf8Path, files: &mut Vec<Utf8PathBuf>) -> std::io::Result<()> {
    tracing::trace!(%path, "Visiting {}", path);
    for entry in path.read_dir_utf8()? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            visit(entry.path(), files)?;
        } else {
            tracing::trace!("Found file: {}", entry.path());
            files.push(entry.path().to_owned())
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use camino::{Utf8Component, Utf8Path, Utf8PathBuf};
    use storage_driver::{Driver, StorageError, StorageErrorKind};

    use super::LocalDriver;

    /// Build a fresh temporary directory, with a root for the driver inside it.
    ///
    /// Returns the guard (which removes the directory on drop), the directory
    /// itself, and the driver root.
    fn setup() -> (tempfile::TempDir, Utf8PathBuf, Utf8PathBuf) {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        (tmp, base, root)
    }

    /// Record every file and directory below `dir`, with file contents.
    fn snapshot(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
        fn visit(dir: &Path, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let key = path.display().to_string();
                if path.is_dir() {
                    out.insert(key, None);
                    visit(&path, out);
                } else {
                    out.insert(key, Some(std::fs::read(&path).unwrap()));
                }
            }
        }
        let mut out = BTreeMap::new();
        visit(dir, &mut out);
        out
    }

    /// Bucket and remote pairs which must be rejected by every operation.
    fn invalid_cases(base: &Utf8Path) -> Vec<(String, String)> {
        let absolute_remote = base.join("absolute-escape").to_string();
        vec![
            ("bkt".into(), "../x".into()),
            ("bkt".into(), "a/../../x".into()),
            ("bkt".into(), "../../../escape".into()),
            ("bkt".into(), absolute_remote),
            ("bkt".into(), String::new()),
            ("..".into(), "x".into()),
            ("a/b".into(), "x".into()),
            (base.to_string(), "x".into()),
            (String::new(), "x".into()),
        ]
    }

    /// Whether a bucket is rejected by the driver, independent of its remote path.
    fn bucket_is_invalid(bucket: &str) -> bool {
        let mut components = Utf8Path::new(bucket).components();
        !matches!(
            (components.next(), components.next()),
            (Some(Utf8Component::Normal(name)), None) if name == bucket
        )
    }

    fn assert_invalid<T>(result: Result<T, StorageError>, bucket: &str, op: &str) {
        match result {
            Ok(_) => panic!("{op} with bucket {bucket:?} should have been rejected"),
            Err(err) => {
                assert_eq!(
                    err.kind(),
                    StorageErrorKind::InvalidRequest,
                    "{op} with bucket {bucket:?}: unexpected error {err}"
                );
                assert_eq!(err.bucket(), Some(bucket), "{op}: bucket not recorded");
            }
        }
    }

    #[tokio::test]
    async fn invalid_paths_are_rejected_without_side_effects() {
        let (_tmp, base, root) = setup();
        std::fs::write(base.join("outside.txt"), b"keep me").unwrap();
        let driver = LocalDriver::new(root.clone());
        let before = snapshot(base.as_std_path());

        for (bucket, remote) in invalid_cases(&base) {
            let op = format!("bucket={bucket:?} remote={remote:?}");
            let remote_path = Utf8Path::new(&remote);

            assert_invalid(driver.metadata(&bucket, remote_path).await, &bucket, &op);
            assert_invalid(driver.delete(&bucket, remote_path).await, &bucket, &op);

            let mut reader = tokio::io::BufReader::new(&b"data"[..]);
            assert_invalid(
                driver.upload(&bucket, remote_path, &mut reader).await,
                &bucket,
                &op,
            );

            let mut sink: Vec<u8> = Vec::new();
            assert_invalid(
                driver.download(&bucket, remote_path, &mut sink).await,
                &bucket,
                &op,
            );

            // A missing prefix is only invalid when the bucket is.
            if bucket_is_invalid(&bucket) {
                assert_invalid(driver.list(&bucket, None).await, &bucket, &op);
            }
            if !remote.is_empty() {
                assert_invalid(driver.list(&bucket, Some(remote_path)).await, &bucket, &op);
            }
        }

        assert_eq!(
            snapshot(base.as_std_path()),
            before,
            "invalid requests changed the filesystem"
        );
    }

    #[tokio::test]
    async fn nested_paths_round_trip() {
        let (_tmp, _base, root) = setup();
        let driver = LocalDriver::new(root);
        let remote = Utf8Path::new("dir/sub/file.txt");

        let mut reader = tokio::io::BufReader::new(&b"hello"[..]);
        driver.upload("bkt", remote, &mut reader).await.unwrap();

        let metadata = driver.metadata("bkt", remote).await.unwrap();
        assert_eq!(metadata.size, 5);

        let mut sink: Vec<u8> = Vec::new();
        driver.download("bkt", remote, &mut sink).await.unwrap();
        assert_eq!(sink, b"hello");

        let all = driver.list("bkt", None).await.unwrap();
        assert_eq!(all, vec!["dir/sub/file.txt".to_string()]);

        for prefix in ["", "dir", "dir/", "dir/sub/"] {
            let found = driver
                .list("bkt", Some(Utf8Path::new(prefix)))
                .await
                .unwrap();
            assert_eq!(
                found,
                vec!["dir/sub/file.txt".to_string()],
                "prefix {prefix:?}"
            );
        }

        driver.delete("bkt", remote).await.unwrap();
        assert!(driver.metadata("bkt", remote).await.is_err());
    }

    #[tokio::test]
    async fn listing_a_missing_bucket_creates_nothing() {
        let (_tmp, _base, root) = setup();
        let driver = LocalDriver::new(root.clone());

        let error = driver.list("missing", None).await.unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
        let error = driver
            .list("missing", Some(Utf8Path::new("foo")))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), StorageErrorKind::NotFound);
        assert!(std::fs::read_dir(&root).unwrap().next().is_none());
    }

    /// One step in a scripted upload body.
    enum Chunk {
        /// Bytes to supply to the upload.
        Data(&'static [u8]),
        /// The reader fails here.
        Fail,
    }

    /// An upload body whose chunks are sent by the test, so the test controls
    /// when the upload is mid-transfer. The body ends when the sender is dropped.
    struct Scripted(tokio::sync::mpsc::UnboundedReceiver<Chunk>);

    impl tokio::io::AsyncRead for Scripted {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            use std::task::Poll;
            match self.0.poll_recv(cx) {
                Poll::Ready(Some(Chunk::Data(bytes))) => {
                    buf.put_slice(bytes);
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Some(Chunk::Fail)) => {
                    Poll::Ready(Err(std::io::Error::other("reader failed")))
                }
                Poll::Ready(None) => Poll::Ready(Ok(())),
                Poll::Pending => Poll::Pending,
            }
        }
    }

    /// The sorted names of every file under `dir`, relative to it.
    fn files_under(dir: &Path) -> Vec<String> {
        fn visit(base: &Path, dir: &Path, out: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(base, &path, out);
                } else {
                    out.push(path.strip_prefix(base).unwrap().display().to_string());
                }
            }
        }
        let mut out = Vec::new();
        visit(dir, dir, &mut out);
        out.sort();
        out
    }

    /// Wait for `condition`, while other tasks on this runtime make progress.
    ///
    /// Temporary files are created on a blocking thread, and removed on one if the upload is
    /// aborted while its file is being created, so neither happens at a predictable moment.
    async fn wait_until(what: &str, condition: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !condition() {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            std::thread::sleep(std::time::Duration::from_millis(1));
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn failed_upload_keeps_existing_object() {
        let (_tmp, _base, root) = setup();
        let driver = LocalDriver::new(root.clone());
        let mut reader = tokio::io::BufReader::new(&b"old contents"[..]);
        driver
            .upload("bkt", Utf8Path::new("obj"), &mut reader)
            .await
            .unwrap();

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Chunk::Data(b"partial")).unwrap();
        tx.send(Chunk::Fail).unwrap();
        let mut body = tokio::io::BufReader::new(Scripted(rx));
        driver
            .upload("bkt", Utf8Path::new("obj"), &mut body)
            .await
            .unwrap_err();

        let mut sink: Vec<u8> = Vec::new();
        driver
            .download("bkt", Utf8Path::new("obj"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink, b"old contents");
        assert_eq!(driver.list("bkt", None).await.unwrap(), ["obj"]);
        assert!(
            files_under(root.join("bkt").as_std_path())
                .iter()
                .all(|f| f == "b/obj")
        );
    }

    #[tokio::test]
    async fn failed_upload_creates_no_object() {
        let (_tmp, _base, root) = setup();
        let driver = LocalDriver::new(root.clone());

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        tx.send(Chunk::Data(b"partial")).unwrap();
        tx.send(Chunk::Fail).unwrap();
        let mut body = tokio::io::BufReader::new(Scripted(rx));
        driver
            .upload("bkt", Utf8Path::new("obj"), &mut body)
            .await
            .unwrap_err();

        assert!(driver.list("bkt", None).await.unwrap().is_empty());
        assert!(files_under(root.join("bkt").as_std_path()).is_empty());
    }

    #[tokio::test]
    async fn list_during_and_after_upload_shows_no_temporary_file() {
        let (_tmp, _base, root) = setup();
        let driver = std::sync::Arc::new(LocalDriver::new(root.clone()));
        let mut reader = tokio::io::BufReader::new(&b"old"[..]);
        driver
            .upload("bkt", Utf8Path::new("obj"), &mut reader)
            .await
            .unwrap();
        let bucket_dir = root.join("bkt");

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let upload = {
            let driver = driver.clone();
            tokio::spawn(async move {
                let mut body = tokio::io::BufReader::new(Scripted(rx));
                driver.upload("bkt", Utf8Path::new("obj"), &mut body).await
            })
        };

        tx.send(Chunk::Data(b"partial")).unwrap();
        let temp_files = || files_under(bucket_dir.join("tmp").as_std_path());
        wait_until("temporary file created", || !temp_files().is_empty()).await;
        assert_eq!(driver.list("bkt", None).await.unwrap(), ["obj"]);

        tx.send(Chunk::Data(b" more")).unwrap();
        drop(tx);
        upload.await.unwrap().unwrap();

        assert_eq!(driver.list("bkt", None).await.unwrap(), ["obj"]);
        let mut sink: Vec<u8> = Vec::new();
        driver
            .download("bkt", Utf8Path::new("obj"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink, b"partial more");
        assert!(temp_files().is_empty());
    }

    #[tokio::test]
    async fn aborted_upload_keeps_object_and_leaves_no_temporary_file() {
        let (_tmp, _base, root) = setup();
        let driver = std::sync::Arc::new(LocalDriver::new(root.clone()));
        let mut reader = tokio::io::BufReader::new(&b"old"[..]);
        driver
            .upload("bkt", Utf8Path::new("obj"), &mut reader)
            .await
            .unwrap();
        let bucket_dir = root.join("bkt");

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let upload = {
            let driver = driver.clone();
            tokio::spawn(async move {
                let mut body = tokio::io::BufReader::new(Scripted(rx));
                driver.upload("bkt", Utf8Path::new("obj"), &mut body).await
            })
        };
        tx.send(Chunk::Data(b"partial")).unwrap();
        let temp_files = || files_under(bucket_dir.join("tmp").as_std_path());
        wait_until("temporary file created", || !temp_files().is_empty()).await;

        upload.abort();
        assert!(upload.await.unwrap_err().is_cancelled());

        let mut sink: Vec<u8> = Vec::new();
        driver
            .download("bkt", Utf8Path::new("obj"), &mut sink)
            .await
            .unwrap();
        assert_eq!(sink, b"old");
        wait_until("temporary file removed", || temp_files().is_empty()).await;
    }
}
