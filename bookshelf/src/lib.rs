//! Bookshelf is a library for managing collections in cloud storage, which are indexed by date.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use camino::{Utf8Path, Utf8PathBuf};
use storage::Storage;
use thiserror::Error;

mod epoch;
pub mod expiration;

pub use epoch::{Epoch, EpochSelector, InvalidEpoch};
use tokio::io;
use tracing::instrument;

/// Date type used to represent epochs.
pub type Date = jiff::civil::Date;

/// A collection of paths indexed by date.
type Paths = BTreeMap<Epoch, Vec<Utf8PathBuf>>;

/// Errors that can occur when working with bookshelves.
#[derive(Debug, Error)]
pub enum Error {
    /// The volume was not found.
    #[error("Volume {0} not found")]
    NotFound(String),

    /// An error occurred while interacting with the storage backend.
    #[error("Storage error: {0}")]
    Storage(#[from] storage::StorageError),
}

/// A set of volume objects that share a common prefix, storage
/// and bucket.
///
/// Clones share a cache of the volumes in storage. `join` and `with_prefix`
/// start a new cache, since the volumes depend on the prefix, but keep the
/// same change counter, so a change made through one bookshelf is seen by the
/// others.
#[derive(Debug, Clone)]
pub struct Bookshelf {
    storage: Storage,
    bucket: String,
    prefix: Option<Utf8PathBuf>,
    /// Incremented whenever a change is made through this family of bookshelves.
    generation: Arc<AtomicU64>,
    volumes: Arc<Mutex<Option<CachedVolumes>>>,
}

/// A listing of the volumes in storage, and the generation it was started at.
#[derive(Debug)]
struct CachedVolumes {
    generation: u64,
    volumes: Vec<Volume>,
}

impl Bookshelf {
    /// Create a new bookshelf with the given storage backend, bucket
    pub fn new(storage: Storage, bucket: String, prefix: Option<Utf8PathBuf>) -> Self {
        Self {
            storage,
            bucket,
            prefix,
            generation: Arc::new(AtomicU64::new(0)),
            volumes: Arc::new(Mutex::new(None)),
        }
    }

    /// Set the prefix for the bookshelf.
    ///
    /// The result has its own cache, and shares the change counter with this bookshelf.
    pub fn with_prefix(mut self, prefix: Utf8PathBuf) -> Self {
        self.prefix = Some(prefix);
        self.volumes = Arc::new(Mutex::new(None));
        self
    }

    /// Join a path to the prefix of the bookshelf.
    ///
    /// The result has its own cache, and shares the change counter with this bookshelf.
    pub fn join<P: AsRef<Utf8Path>>(mut self, path: P) -> Self {
        if let Some(prefix) = self.prefix.as_mut() {
            prefix.push(path);
        } else {
            self.prefix = Some(path.as_ref().to_owned());
        }
        self.volumes = Arc::new(Mutex::new(None));
        self
    }

    /// Get the bucket name for the bookshelf.
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Get the storage backend for the bookshelf.
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Get the prefix for the bookshelf.
    pub fn prefix(&self) -> Option<&Utf8Path> {
        self.prefix.as_deref()
    }

    /// Discard the cached listing, so that the next lookup lists storage again.
    ///
    /// Changes made through bookshelves sharing this one's change counter are
    /// already tracked, so this is for changes made by another process, or
    /// directly through [`Storage`]. Volumes, books and entries which are
    /// already held are snapshots, and are not updated.
    pub fn refresh(&self) {
        // Bumping the counter also stops a listing which is still in flight from
        // being cached as current, since it started before this change.
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.volumes.lock().unwrap() = None;
    }

    /// List all volumes in the bookshelf.
    ///
    /// The listing is cached, and reused until a change is made through a
    /// bookshelf sharing this one's change counter. Changes made by another
    /// process, or directly through [`Storage`], are only seen after
    /// [`Bookshelf::refresh`].
    ///
    /// The returned volumes are snapshots: volumes, books and entries which are
    /// already held are not updated by later changes. Call `list` or
    /// [`Bookshelf::volume`] again to see them.
    pub async fn list(&self) -> Result<Vec<Volume>, Error> {
        // Read the counter before listing storage. A change made while the
        // listing is in flight then leaves this result stale, rather than
        // cached as current.
        let generation = self.generation.load(Ordering::SeqCst);
        {
            let cache = self.volumes.lock().unwrap();
            if let Some(cached) = cache.as_ref().filter(|c| c.generation == generation) {
                return Ok(cached.volumes.clone());
            }
        }

        let mut list = self
            .storage
            .list(&self.bucket, self.prefix.as_deref())
            .await?
            .into_iter()
            .map(Utf8PathBuf::from)
            .collect::<Vec<_>>();
        list.sort();
        let shelves = self.process_list(list.as_slice())?;

        {
            let mut cache = self.volumes.lock().unwrap();
            // Keep a newer listing which finished first.
            if cache.as_ref().is_none_or(|c| c.generation < generation) {
                *cache = Some(CachedVolumes {
                    generation,
                    volumes: shelves.clone(),
                });
            }
        }

        Ok(shelves)
    }

    /// Process a list of paths, deduplicating and identifying volumes.
    fn process_list(&self, list: &[Utf8PathBuf]) -> Result<Vec<Volume>, Error> {
        tracing::trace!(paths=%list.len(), "Processing paths for bookshelves");

        let mut shelves: BTreeMap<Utf8PathBuf, BTreeMap<Epoch, Vec<Utf8PathBuf>>> = BTreeMap::new();

        let candidates = list.iter().filter_map(|path| {
            // Find the part of the path with the prefix stripped.
            let mut path = Utf8PathBuf::from(path);
            if let Some(base) = self.prefix.as_deref() {
                path = path.strip_prefix(base).ok()?.to_path_buf();
            }

            // Find the first valid epoch.
            let (i, epoch) = path
                .components()
                .enumerate()
                .find(|(_, c)| {
                    if let camino::Utf8Component::Normal(s) = c {
                        s.parse::<Epoch>().is_ok()
                    } else {
                        false
                    }
                })
                .and_then(|(i, c)| c.as_str().parse::<Epoch>().ok().map(|e| (i, e)))?;

            let components = path.components().collect::<Vec<_>>();

            let (name, suffix) = components.split_at(i);
            let name = name.iter().collect::<Utf8PathBuf>();

            // The remainder is the suffix.
            let suffix: Utf8PathBuf = suffix
                .iter()
                .skip_while(|c| !matches!(c, camino::Utf8Component::Normal(_)))
                .collect();

            Some((name, epoch, suffix))
        });

        for (name, epoch, path) in candidates {
            shelves
                .entry(name)
                .or_default()
                .entry(epoch)
                .or_default()
                .push(path);
        }

        Ok(shelves
            .into_iter()
            .map(|(name, paths)| {
                Volume::new(
                    self.storage.clone(),
                    self.bucket.clone(),
                    self.prefix.clone(),
                    self.generation.clone(),
                    name,
                    paths,
                )
            })
            .collect())
    }

    /// Get a volume by name, creating it if it does not exist.
    ///
    /// The volume is a snapshot of the listing from [`Bookshelf::list`]. A
    /// volume which does not exist yet is returned empty, and that is not cached:
    /// the next lookup lists storage again.
    #[instrument(level="debug", skip(self), fields(bucket = %self.bucket, prefix = ?self.prefix))]
    pub async fn volume(&self, name: &str) -> Result<Volume, Error> {
        //TODO: Don't list all volumes, just check if the volume exists.
        let shelves = self.list().await?;

        Ok(shelves
            .into_iter()
            .find(|s| s.name() == name)
            .unwrap_or_else(|| {
                // Another process may create this volume, so list storage again
                // the next time, rather than caching that it is missing.
                *self.volumes.lock().unwrap() = None;
                tracing::trace!("Creating new bookshelf: {}", name);
                Volume::new(
                    self.storage.clone(),
                    self.bucket.clone(),
                    self.prefix.clone(),
                    self.generation.clone(),
                    name.into(),
                    BTreeMap::new(),
                )
            }))
    }
}

/// Records a change to storage when dropped.
///
/// It is created before an operation starts, so a change is recorded even if
/// the operation fails, or is dropped part way through after some of it has
/// been made.
struct ChangeGuard(Arc<AtomicU64>);

impl Drop for ChangeGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[derive(Debug)]
struct VolumeConfig {
    storage: Storage,
    bucket: String,
    prefix: Option<Utf8PathBuf>,
    /// The bookshelves' change counter. This is shared with them, rather than
    /// the cache, so that a volume does not keep the cache alive.
    generation: Arc<AtomicU64>,
}

impl PartialEq for VolumeConfig {
    fn eq(&self, other: &Self) -> bool {
        self.bucket == other.bucket && self.prefix == other.prefix
    }
}

impl Eq for VolumeConfig {}

#[derive(Debug, PartialEq, Eq)]
struct InnerVolume {
    config: VolumeConfig,
    paths: Paths,
    name: Utf8PathBuf,
    path: Utf8PathBuf,
}

impl InnerVolume {
    fn new(config: VolumeConfig, paths: Paths, name: Utf8PathBuf) -> Self {
        let path = config
            .prefix
            .as_deref()
            .map(|p| p.join(&name))
            .unwrap_or_else(|| name.clone());

        Self {
            config,
            paths,
            name,
            path,
        }
    }
}

/// A volume is a collection of date-indexed artifacts in cloud storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Volume {
    inner: Arc<InnerVolume>,
}

impl Volume {
    fn new(
        storage: Storage,
        bucket: String,
        prefix: Option<Utf8PathBuf>,
        generation: Arc<AtomicU64>,
        name: Utf8PathBuf,
        paths: Paths,
    ) -> Self {
        let config = VolumeConfig {
            storage,
            bucket,
            prefix,
            generation,
        };

        let inner = InnerVolume::new(config, paths, name);

        Self {
            inner: Arc::new(inner),
        }
    }

    /// Start recording a change to this volume's storage. The change is
    /// recorded when the returned guard is dropped.
    fn record_change(&self) -> ChangeGuard {
        ChangeGuard(self.inner.config.generation.clone())
    }

    /// List all epochs in the volume.
    pub fn list(&self) -> BTreeSet<Epoch> {
        self.inner.paths.keys().cloned().collect()
    }

    /// Get the name of the volume.
    pub fn name(&self) -> &Utf8Path {
        &self.inner.name
    }

    /// Get the path of the volume, before the date component.
    pub fn path(&self) -> &Utf8Path {
        &self.inner.path
    }

    /// Inner storage driver, which can be used to perform arbitrary
    /// operations on the underlying storage backend.
    ///
    /// Changes made directly through this are not tracked by the bookshelves,
    /// so call [`Bookshelf::refresh`] after making them.
    pub fn storage(&self) -> &Storage {
        &self.inner.config.storage
    }

    /// Get the bucket name for the volume.
    pub fn bucket(&self) -> &str {
        &self.inner.config.bucket
    }

    /// Get the prefix for the volume.
    pub fn prefix(&self) -> Option<&Utf8Path> {
        self.inner.config.prefix.as_deref()
    }

    /// Get the paths indexed by epoch.
    fn paths(&self) -> &BTreeMap<Epoch, Vec<Utf8PathBuf>> {
        &self.inner.paths
    }

    /// Check if an epoch exists in the volume.
    pub fn exists(&self, epoch: Epoch) -> bool {
        self.inner.paths.contains_key(&epoch)
    }

    /// Get a book by epoch, creating it if it does not exist.
    pub fn get<E: Into<EpochSelector>>(&self, epoch: E) -> Option<Book> {
        let selector = epoch.into();
        let epoch = selector.find(self.paths());
        tracing::trace!("Selected epoch {epoch:?} as {selector}");
        epoch.map(|epoch| Book::new(self.clone(), epoch))
    }

    /// Create a new, possibly empty book.
    pub fn book(&self, epoch: Epoch) -> Book {
        Book::new(self.clone(), epoch)
    }

    /// Get the book for today.
    pub fn today(&self) -> Book {
        self.book(Epoch::today())
    }

    /// Get the book with the earliest date.
    pub fn earliest(&self) -> Option<Book> {
        let epoch = self.paths().keys().next().cloned();
        epoch.map(|epoch| Book::new(self.clone(), epoch))
    }

    /// Get the book with the latest date.
    pub fn latest(&self) -> Option<Book> {
        let epoch = self.paths().keys().last().cloned();
        epoch.map(|epoch| Book::new(self.clone(), epoch))
    }
}

/// A book is a collection of date-indexed artifacts within a volume.
#[derive(Debug, Clone)]
pub struct Book {
    volume: Volume,
    epoch: Epoch,
}

impl PartialEq for Book {
    fn eq(&self, other: &Self) -> bool {
        self.epoch == other.epoch && self.volume == other.volume
    }
}

impl Book {
    /// Create a new book with the given volume and epoch.
    pub fn new(bookshelf: Volume, epoch: Epoch) -> Self {
        Self {
            volume: bookshelf,
            epoch,
        }
    }

    /// Check if the artifact exists in cloud storage.
    pub fn exists(&self) -> bool {
        self.volume.exists(self.epoch)
    }

    /// Get the epoch of the book.
    pub fn epoch(&self) -> Epoch {
        self.epoch
    }

    /// Get the paths in the book.
    pub fn list(&self) -> Vec<Utf8PathBuf> {
        self.volume
            .paths()
            .get(&self.epoch)
            .cloned()
            .unwrap_or_default()
    }

    /// Check if the book contains the given path.
    pub async fn contains<P: AsRef<Utf8Path>>(&self, path: P) -> bool {
        self.volume
            .paths()
            .get(&self.epoch)
            .is_some_and(|paths| paths.iter().any(|p| p == path.as_ref()))
    }

    /// Get an entry in the book, with download and upload methods.
    pub fn entry<P: AsRef<Utf8Path>>(&self, path: P) -> Entry {
        Entry::new(self.volume.clone(), self.epoch, path.as_ref())
    }

    /// Delete all artifacts in the book.
    pub async fn delete(&self) -> Result<(), Error> {
        let _change = self.volume.record_change();
        let paths = self
            .volume
            .paths()
            .get(&self.epoch)
            .cloned()
            .unwrap_or_default();

        let mut futures = Vec::with_capacity(paths.len());
        for path in paths {
            let path = self.volume.path().join(path);
            futures.push(async move {
                self.volume
                    .storage()
                    .delete(&self.volume.inner.config.bucket, &path)
                    .await
            });
        }

        let _ = futures::future::try_join_all(futures).await?;
        Ok(())
    }
}

/// An entry is a single artifact in cloud storage.
#[derive(Debug, Clone)]
pub struct Entry {
    volume: Volume,
    epoch: Epoch,
    path: Utf8PathBuf,
}

impl Entry {
    /// Create a new entry with the given volume, epoch, and path.
    pub fn new(volume: Volume, epoch: Epoch, suffix: &Utf8Path) -> Self {
        let mut path = volume.prefix().map(|p| p.to_owned()).unwrap_or_default();
        path.push(volume.name());
        path.push(epoch.to_path());
        path.push(suffix);

        Self {
            volume,
            epoch,
            path,
        }
    }

    /// Full path (within the bucket) of the entry.
    pub fn path(&self) -> &Utf8Path {
        &self.path
    }

    /// Check if the artifact exists in cloud storage.
    pub fn exists(&self) -> bool {
        self.volume
            .paths()
            .get(&self.epoch)
            .is_some_and(|paths| paths.iter().any(|p| self.path.ends_with(p)))
    }

    /// Download the artifact to a writer.
    pub async fn download<'s, W>(&'s self, destination: &mut W) -> Result<(), Error>
    where
        W: io::AsyncWrite + Unpin + Send + Sync + 's,
    {
        let remote = self.path();

        self.volume
            .storage()
            .download(&self.volume.inner.config.bucket, remote, destination)
            .await
            .map_err(Error::from)
    }

    /// Upload the artifact from a reader.
    pub async fn upload<'s, R>(&'s self, source: &mut R) -> Result<(), Error>
    where
        R: io::AsyncBufRead + Unpin + Send + Sync + 's,
    {
        let _change = self.volume.record_change();
        let remote = self.path();

        self.volume
            .storage()
            .upload(&self.volume.inner.config.bucket, remote, source)
            .await?;
        Ok(())
    }

    /// Upload the artifact from a file.
    pub async fn upload_file(&self, source: &Utf8Path) -> Result<(), Error> {
        let _change = self.volume.record_change();
        let remote = self.path();

        self.volume
            .storage()
            .upload_file(&self.volume.inner.config.bucket, remote, source)
            .await?;
        Ok(())
    }

    /// Delete the artifact from cloud storage.
    pub async fn delete(&self) -> Result<(), Error> {
        let _change = self.volume.record_change();
        let remote = self.path();

        self.volume
            .storage()
            .delete(&self.volume.inner.config.bucket, remote)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use futures::FutureExt;
    use jiff::civil::date;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use storage::{Driver, MemoryStorage, Metadata, StorageError, StorageErrorKind};
    use storage_driver::{Reader, Writer};
    use tokio::sync::oneshot;

    macro_rules! epoch {
        ($year:tt / $month:tt / $day:tt) => {
            Epoch::from(date($year, $month, $day))
        };
    }

    #[tokio::test]
    async fn test_empty_bookshelf() {
        let bucket = "bucket";
        let prefix = Some(Utf8PathBuf::from("prefix"));

        let memory = MemoryStorage::new();
        memory.create_bucket(bucket.to_string()).await;
        let storage = Storage::new(memory);

        let case = Bookshelf::new(storage.clone(), bucket.to_string(), prefix.clone());
        let bookshelf = case.volume("shelf/parts").await.unwrap();

        assert_eq!(bookshelf.list(), BTreeSet::new());
        assert_eq!(bookshelf.bucket(), "bucket");
        assert_eq!(
            bookshelf.prefix(),
            Some(Utf8PathBuf::from("prefix").as_path())
        );

        let epoch = epoch!(2020 / 1 / 1);
        assert_eq!(bookshelf.get(epoch), None);
        assert!(!bookshelf.exists(epoch));

        let remote = "prefix/shelf/parts/20200101/foo";
        let mut reader = std::io::Cursor::new("foo");
        storage
            .upload(bucket, Utf8Path::new(remote), &mut reader)
            .await
            .unwrap();

        let shelf = bookshelf.book(epoch);
        assert_eq!(shelf.epoch(), epoch);

        let entry = shelf.entry("foo");
        assert_eq!(
            entry.path(),
            Utf8Path::new("prefix/shelf/parts/20200101/foo")
        );
        assert!(!entry.exists());
    }

    #[tokio::test]
    async fn bookshelf() {
        let bucket = "bucket";
        let prefix = Some(Utf8PathBuf::from("prefix"));

        let memory = MemoryStorage::new();
        memory.create_bucket(bucket.to_string()).await;
        let storage = Storage::new(memory);

        let case = Bookshelf::new(storage.clone(), bucket.to_string(), prefix.clone());

        let remote = "prefix/shelf/parts/20200101/foo";
        let mut reader = std::io::Cursor::new("foo");
        storage
            .upload(bucket, Utf8Path::new(remote), &mut reader)
            .await
            .unwrap();

        eprintln!("paths: {:#?}", storage.list(bucket, None).await.unwrap());

        let bookshelf = case.volume("shelf/parts").await.unwrap();
        eprintln!("paths: {:#?}", bookshelf.inner.paths);

        let epoch = epoch!(2020 / 1 / 1);

        let shelf = bookshelf.book(epoch);
        assert_eq!(shelf.epoch(), epoch);
        assert!(shelf.exists());

        let entry = shelf.entry("foo");
        assert_eq!(
            entry.path(),
            Utf8Path::new("prefix/shelf/parts/20200101/foo")
        );
        assert!(entry.exists());

        let entry = shelf.entry("bar");
        assert_eq!(
            entry.path(),
            Utf8Path::new("prefix/shelf/parts/20200101/bar")
        );
        assert!(!entry.exists());

        let shelf = bookshelf.earliest().unwrap();
        assert_eq!(shelf.epoch(), epoch);

        let shelf = bookshelf.book(epoch!(2023 / 2 / 28));
        assert_eq!(shelf.epoch(), epoch!(2023 / 2 / 28));
        assert!(!shelf.exists());

        let shelf = bookshelf.latest().unwrap();
        assert_eq!(shelf.epoch(), epoch);

        shelf.entry("foo").delete().await.unwrap();
        assert!(storage.list(bucket, None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn bookshelf_no_prefix() {
        let bucket = "bucket";
        let prefix = None;

        let memory = MemoryStorage::new();
        memory.create_bucket(bucket.to_string()).await;
        let storage = Storage::new(memory);

        let case = Bookshelf::new(storage.clone(), bucket.to_string(), prefix.clone());

        let remote = "shelf/deep/parts/20200101/foo";
        let mut reader = std::io::Cursor::new("foo");
        storage
            .upload(bucket, Utf8Path::new(remote), &mut reader)
            .await
            .unwrap();

        eprintln!("paths: {:#?}", storage.list(bucket, None).await.unwrap());

        let bookshelf = case.volume("shelf/deep/parts").await.unwrap();
        eprintln!("paths: {:#?}", bookshelf.inner.paths);

        let epoch = epoch!(2020 / 1 / 1);

        let shelf = bookshelf.book(epoch);
        assert_eq!(shelf.epoch(), epoch);
        assert!(shelf.exists());

        let entry = shelf.entry("foo");
        assert_eq!(entry.path(), Utf8Path::new("shelf/deep/parts/20200101/foo"));
        assert!(entry.exists());

        let entry = shelf.entry("bar");
        assert_eq!(entry.path(), Utf8Path::new("shelf/deep/parts/20200101/bar"));
        assert!(!entry.exists());

        let shelf = bookshelf.book(epoch!(2023 / 2 / 28));
        assert_eq!(shelf.epoch(), epoch!(2023 / 2 / 28));
        assert!(!shelf.exists());

        let shelf = bookshelf.earliest().unwrap();
        assert_eq!(shelf.epoch(), epoch);

        let shelf = bookshelf.latest().unwrap();
        assert_eq!(shelf.epoch(), epoch);

        shelf.entry("foo").delete().await.unwrap();
        assert!(storage.list(bucket, None).await.unwrap().is_empty());
    }

    /// Holds a listing open. `entered` is sent once the listing has taken its
    /// snapshot of storage, and the listing returns that snapshot once
    /// `release` is sent.
    #[derive(Debug)]
    struct Gate {
        entered: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    }

    /// Controls for a [`TestDriver`], shared with the test.
    #[derive(Debug, Default)]
    struct Control {
        lists: AtomicUsize,
        gate: Mutex<Option<Gate>>,
        fail_deletes: AtomicBool,
        hang_deletes: AtomicBool,
    }

    /// Storage driver backed by [`MemoryStorage`], which counts listings and can
    /// hold one open, or make deletes fail or hang.
    #[derive(Debug)]
    struct TestDriver {
        memory: MemoryStorage,
        control: Arc<Control>,
    }

    #[async_trait::async_trait]
    impl Driver for TestDriver {
        fn name(&self) -> &'static str {
            "test"
        }

        fn scheme(&self) -> &str {
            "test"
        }

        async fn delete(&self, bucket: &str, remote: &Utf8Path) -> Result<(), StorageError> {
            // The file is removed before any failure or hang, so that a failed
            // or dropped delete has still changed storage.
            self.memory.delete(bucket, remote).await?;
            if self.control.fail_deletes.load(Ordering::SeqCst) {
                return Err(StorageError::builder(
                    "test",
                    StorageErrorKind::Io,
                    std::io::Error::other("injected failure"),
                )
                .bucket(bucket)
                .build());
            }
            if self.control.hang_deletes.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            Ok(())
        }

        async fn metadata(
            &self,
            bucket: &str,
            remote: &Utf8Path,
        ) -> Result<Metadata, StorageError> {
            self.memory.metadata(bucket, remote).await
        }

        async fn upload(
            &self,
            bucket: &str,
            remote: &Utf8Path,
            reader: &mut Reader<'_>,
        ) -> Result<(), StorageError> {
            self.memory.upload(bucket, remote, reader).await
        }

        async fn download(
            &self,
            bucket: &str,
            remote: &Utf8Path,
            writer: &mut Writer<'_>,
        ) -> Result<(), StorageError> {
            self.memory.download(bucket, remote, writer).await
        }

        async fn list(
            &self,
            bucket: &str,
            prefix: Option<&Utf8Path>,
        ) -> Result<Vec<String>, StorageError> {
            self.control.lists.fetch_add(1, Ordering::SeqCst);
            let listing = self.memory.list(bucket, prefix).await?;
            let gate = self.control.gate.lock().unwrap().take();
            if let Some(Gate { entered, release }) = gate {
                let _ = entered.send(());
                let _ = release.await;
            }
            Ok(listing)
        }
    }

    const BUCKET: &str = "bucket";

    /// Storage with a [`TestDriver`] and an empty bucket.
    fn test_storage() -> (Storage, Arc<Control>) {
        let control = Arc::new(Control::default());
        let driver = TestDriver {
            memory: MemoryStorage::with_buckets(&[BUCKET]),
            control: control.clone(),
        };
        (Storage::new(driver), control)
    }

    /// Store a file directly in storage, bypassing any bookshelf.
    async fn put(storage: &Storage, remote: &str) {
        let mut reader = std::io::Cursor::new("data");
        storage
            .upload(BUCKET, Utf8Path::new(remote), &mut reader)
            .await
            .unwrap();
    }

    /// Upload a file to a book through a bookshelf, which records the change.
    async fn upload(shelf: &Bookshelf, volume: &str, epoch: Epoch, file: &str) {
        let mut body = tokio::io::BufReader::new(&b"data"[..]);
        shelf
            .volume(volume)
            .await
            .unwrap()
            .book(epoch)
            .entry(file)
            .upload(&mut body)
            .await
            .unwrap();
    }

    fn names(volumes: &[Volume]) -> Vec<String> {
        volumes.iter().map(|v| v.name().to_string()).collect()
    }

    async fn latest(shelf: &Bookshelf, name: &str) -> Option<Epoch> {
        shelf
            .volume(name)
            .await
            .unwrap()
            .latest()
            .map(|book| book.epoch())
    }

    /// A bookshelf with no prefix over storage with volumes `a/v1` (books on
    /// 2020-01-01 and 2020-01-02) and `b/v2` (a book on 2020-01-01).
    async fn two_volumes() -> (Bookshelf, Storage, Arc<Control>) {
        let (storage, control) = test_storage();
        put(&storage, "a/v1/20200101/file").await;
        put(&storage, "a/v1/20200102/file").await;
        put(&storage, "b/v2/20200101/file").await;
        let shelf = Bookshelf::new(storage.clone(), BUCKET.to_string(), None);
        (shelf, storage, control)
    }

    #[tokio::test]
    async fn joined_and_prefixed_clones_list_their_own_prefix() {
        let (shelf, _, _) = two_volumes().await;
        assert_eq!(names(&shelf.list().await.unwrap()), ["a/v1", "b/v2"]);

        let joined = shelf.clone().join("a").list().await.unwrap();
        assert_eq!(names(&joined), ["v1"]);
        assert_eq!(joined[0].path(), Utf8Path::new("a/v1"));

        let prefixed = shelf
            .clone()
            .with_prefix(Utf8PathBuf::from("b"))
            .list()
            .await
            .unwrap();
        assert_eq!(names(&prefixed), ["v2"]);
        assert_eq!(prefixed[0].path(), Utf8Path::new("b/v2"));

        // The original's listing is not replaced by the clones'.
        assert_eq!(names(&shelf.list().await.unwrap()), ["a/v1", "b/v2"]);
    }

    #[tokio::test]
    async fn book_delete_updates_latest() {
        let (shelf, _, _) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        let held = shelf.volume("a/v1").await.unwrap();
        held.book(epoch!(2020 / 1 / 2)).delete().await.unwrap();

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 1)));
        // A volume which is already held is a snapshot.
        assert_eq!(held.latest().map(|b| b.epoch()), Some(epoch!(2020 / 1 / 2)));
    }

    #[tokio::test]
    async fn entry_delete_updates_latest() {
        let (shelf, _, _) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        let volume = shelf.volume("a/v1").await.unwrap();
        volume
            .book(epoch!(2020 / 1 / 2))
            .entry("file")
            .delete()
            .await
            .unwrap();

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 1)));
    }

    #[tokio::test]
    async fn entry_upload_updates_latest() {
        let (shelf, _, _) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        upload(&shelf, "a/v1", epoch!(2020 / 1 / 3), "file").await;

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
    }

    #[tokio::test]
    async fn entry_upload_file_updates_latest() {
        let (shelf, _, _) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("file");
        std::fs::write(&local, "data").unwrap();
        let local = Utf8Path::from_path(&local).unwrap();

        let volume = shelf.volume("a/v1").await.unwrap();
        volume
            .book(epoch!(2020 / 1 / 3))
            .entry("file")
            .upload_file(local)
            .await
            .unwrap();

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
    }

    #[tokio::test]
    async fn change_through_joined_shelf_is_seen_both_ways() {
        let (shelf, _, _) = two_volumes().await;
        let joined = shelf.clone().join("a");
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));
        assert_eq!(latest(&joined, "v1").await, Some(epoch!(2020 / 1 / 2)));

        joined
            .volume("v1")
            .await
            .unwrap()
            .book(epoch!(2020 / 1 / 2))
            .delete()
            .await
            .unwrap();
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 1)));

        upload(&shelf, "a/v1", epoch!(2020 / 1 / 3), "file").await;
        assert_eq!(latest(&joined, "v1").await, Some(epoch!(2020 / 1 / 3)));
    }

    #[tokio::test]
    async fn unchanged_shelf_uses_cache() {
        let (shelf, _, control) = two_volumes().await;

        shelf.list().await.unwrap();
        shelf.list().await.unwrap();
        shelf.clone().list().await.unwrap();
        shelf.volume("a/v1").await.unwrap();
        assert_eq!(control.lists.load(Ordering::SeqCst), 1);

        upload(&shelf, "a/v1", epoch!(2020 / 1 / 3), "file").await;
        shelf.list().await.unwrap();
        shelf.list().await.unwrap();
        assert_eq!(control.lists.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn change_during_listing_is_not_cached_as_current() {
        let (shelf, _, control) = two_volumes().await;
        // A volume held from a different bookshelf sharing the change counter,
        // so that its lookup does not fill this shelf's cache.
        let held = shelf.clone().join("a").volume("v1").await.unwrap();

        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        *control.gate.lock().unwrap() = Some(Gate {
            entered,
            release: release_rx,
        });

        // If the listing never reaches the gate, clearing it drops `entered`,
        // so the change fails instead of waiting forever.
        let listing = async {
            let volumes = shelf.list().await.unwrap();
            control.gate.lock().unwrap().take();
            volumes
        };
        let change = async {
            entered_rx.await.unwrap();
            held.book(epoch!(2020 / 1 / 3))
                .entry("file")
                .upload(&mut tokio::io::BufReader::new(&b"data"[..]))
                .await
                .unwrap();
            release.send(()).unwrap();
        };
        let (listing, ()) = tokio::join!(listing, change);

        // The listing in flight returned what storage held before the change.
        let before = listing.iter().find(|v| v.name() == "a/v1").unwrap();
        assert_eq!(
            before.latest().map(|b| b.epoch()),
            Some(epoch!(2020 / 1 / 2))
        );

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
    }

    #[tokio::test]
    async fn older_listing_does_not_replace_newer() {
        let (shelf, _, control) = two_volumes().await;
        let held = shelf.clone().join("a").volume("v1").await.unwrap();

        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        *control.gate.lock().unwrap() = Some(Gate {
            entered,
            release: release_rx,
        });

        // The first listing is held open. While it is, a change is made and
        // listed again, so the newer listing is cached first.
        // See the note in `change_during_listing_is_not_cached_as_current`.
        let listing = async {
            shelf.list().await.unwrap();
            control.gate.lock().unwrap().take();
        };
        let change = async {
            entered_rx.await.unwrap();
            held.book(epoch!(2020 / 1 / 3))
                .entry("file")
                .upload(&mut tokio::io::BufReader::new(&b"data"[..]))
                .await
                .unwrap();
            shelf.list().await.unwrap();
            release.send(()).unwrap();
        };
        tokio::join!(listing, change);

        let lists = control.lists.load(Ordering::SeqCst);
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
        assert_eq!(control.lists.load(Ordering::SeqCst), lists);
    }

    #[tokio::test]
    async fn failed_delete_still_invalidates() {
        let (shelf, _, control) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));
        control.fail_deletes.store(true, Ordering::SeqCst);

        let volume = shelf.volume("a/v1").await.unwrap();
        assert!(
            volume
                .book(epoch!(2020 / 1 / 2))
                .entry("file")
                .delete()
                .await
                .is_err()
        );
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 1)));

        assert!(volume.book(epoch!(2020 / 1 / 1)).delete().await.is_err());
        assert_eq!(latest(&shelf, "a/v1").await, None);
    }

    #[tokio::test]
    async fn dropped_delete_still_invalidates() {
        let (shelf, _, control) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));
        control.hang_deletes.store(true, Ordering::SeqCst);

        // The file is removed, then the delete never completes and is dropped
        // after one poll.
        let book = shelf
            .volume("a/v1")
            .await
            .unwrap()
            .book(epoch!(2020 / 1 / 2));
        let dropped = tokio::task::unconstrained(book.delete()).now_or_never();
        assert!(dropped.is_none());
        control.hang_deletes.store(false, Ordering::SeqCst);

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 1)));
    }

    #[tokio::test]
    async fn refresh_during_listing_is_not_cached_as_current() {
        let (shelf, storage, control) = two_volumes().await;

        let (entered, entered_rx) = oneshot::channel();
        let (release, release_rx) = oneshot::channel();
        *control.gate.lock().unwrap() = Some(Gate {
            entered,
            release: release_rx,
        });

        // See the note in `change_during_listing_is_not_cached_as_current`.
        let listing = async {
            let volumes = shelf.list().await.unwrap();
            control.gate.lock().unwrap().take();
            volumes
        };
        let change = async {
            entered_rx.await.unwrap();
            // Another process makes a change, and refreshes while the listing
            // is still in flight.
            put(&storage, "a/v1/20200103/file").await;
            shelf.refresh();
            release.send(()).unwrap();
        };
        tokio::join!(listing, change);

        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
    }

    #[tokio::test]
    async fn missing_volume_is_found_once_another_process_creates_it() {
        let (shelf, storage, _control) = two_volumes().await;
        assert!(shelf.volume("c/v3").await.unwrap().list().is_empty());

        storage
            .upload(
                "bucket",
                Utf8Path::new("c/v3/20200101/f"),
                &mut std::io::Cursor::new("f"),
            )
            .await
            .unwrap();

        assert_eq!(shelf.volume("c/v3").await.unwrap().list().len(), 1);
    }

    #[tokio::test]
    async fn refresh_sees_change_made_directly_through_storage() {
        let (shelf, storage, _) = two_volumes().await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        put(&storage, "a/v1/20200103/file").await;
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 2)));

        shelf.refresh();
        assert_eq!(latest(&shelf, "a/v1").await, Some(epoch!(2020 / 1 / 3)));
    }
}
