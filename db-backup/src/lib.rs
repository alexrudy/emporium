//! Compressed snapshots of SQLite databases in object storage, and restoring from them.
//!
//! A snapshot is a `VACUUM INTO` copy, zstd compressed, under a name that sorts by time.
//! [`Backups::run`] makes one after the database changes and then deletes those which the
//! [`Retention`] no longer keeps.
//!
//! A snapshot holds everything the database does, so keep it as private as the database.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use async_compression::tokio::{bufread::ZstdDecoder, write::ZstdEncoder};
use camino::{Utf8Path, Utf8PathBuf};
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags};
use storage::{Storage, StorageError};
use tokio::{
    io::{AsyncWriteExt as _, BufReader},
    time::Instant,
};

mod retention;

pub use retention::Retention;

/// How often to look for changes to back up, and to retry after a failure.
const CHECK_EVERY: Duration = Duration::from_secs(60);

/// A cause which this crate knows nothing about.
pub type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A snapshot could not be made or restored.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// SQLite reported an error.
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The storage reported an error.
    #[error("backup storage: {0}")]
    Storage(#[from] StorageError),
    /// A local file could not be read or written.
    #[error("backup file: {0}")]
    Io(#[from] std::io::Error),
    /// A background task panicked or was cancelled.
    #[error("the backup task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    /// There is no snapshot of that name.
    #[error("there is no backup named {0:?}")]
    NoSuchBackup(String),
    /// Restoring would overwrite this file.
    #[error(
        "{} exists. Stop the application and move the database, with its -wal and -shm files, \
         out of the way first", .0.display()
    )]
    InTheWay(PathBuf),
    /// The snapshot is not a usable database.
    #[error("the backup cannot be used: {0}")]
    Unusable(String),
}

/// Where the snapshots of one database are kept.
#[derive(Debug, Clone)]
pub struct Backups {
    storage: Storage,
    bucket: String,
    directory: Utf8PathBuf,
    interval: Duration,
    retention: Retention,
}

impl Backups {
    /// Snapshots in `directory` of `bucket`, made at least every `interval`.
    pub fn new(
        storage: Storage,
        bucket: impl Into<String>,
        directory: impl Into<Utf8PathBuf>,
        interval: Duration,
        retention: Retention,
    ) -> Self {
        Backups {
            storage,
            bucket: bucket.into(),
            directory: directory.into(),
            interval,
            retention,
        }
    }

    /// The longest to go without a snapshot.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Upload a snapshot of the database at `database`, and return its name.
    ///
    /// The snapshot and its compressed copy are written to the temporary directory on the
    /// way, so it needs room for both.
    pub async fn create(&self, database: &Path) -> Result<String, Error> {
        let scratch = tempfile::tempdir()?;
        let copy = scratch.path().join("database");
        let compressed = scratch.path().join("database.zst");

        let (source, target) = (database.to_owned(), copy.clone());
        tokio::task::spawn_blocking(move || snapshot(&source, &target)).await??;

        let mut reader = BufReader::new(tokio::fs::File::open(&copy).await?);
        let mut encoder = ZstdEncoder::new(tokio::fs::File::create(&compressed).await?);
        tokio::io::copy_buf(&mut reader, &mut encoder).await?;
        encoder.shutdown().await?;

        let name = retention::name_at(Timestamp::now());
        let mut reader = BufReader::new(tokio::fs::File::open(&compressed).await?);
        self.storage
            .upload(&self.bucket, &self.directory.join(&name), &mut reader)
            .await?;
        Ok(name)
    }

    /// The names of the snapshots, oldest first.
    pub async fn list(&self) -> Result<Vec<String>, Error> {
        let directory = Utf8PathBuf::from(format!("{}/", self.directory));
        let mut names: Vec<String> = self
            .storage
            .list(&self.bucket, Some(&directory))
            .await?
            .iter()
            .filter_map(|key| Utf8Path::new(key).file_name())
            .filter(|name| name.ends_with(retention::SUFFIX))
            .map(str::to_owned)
            .collect();
        names.sort();
        Ok(names)
    }

    /// The newest snapshot there is, and when it was made. Only a finished upload is listed,
    /// so this is the last backup which succeeded.
    pub async fn latest(&self) -> Result<Option<(String, Timestamp)>, Error> {
        Ok(self.list().await?.into_iter().rev().find_map(|name| {
            let at = retention::made_at(&name)?;
            Some((name, at))
        }))
    }

    /// Delete the snapshots the retention no longer keeps, and return their names.
    pub async fn prune(&self) -> Result<Vec<String>, Error> {
        let names = self.list().await?;
        let mut deleted = Vec::new();
        for name in self.retention.expired(&names, Timestamp::now()) {
            self.storage
                .delete(&self.bucket, &self.directory.join(name))
                .await?;
            deleted.push(name.to_owned());
        }
        Ok(deleted)
    }

    /// Put the snapshot `name` at `target`, where there must be no database.
    ///
    /// `check` runs on the database after its integrity has been checked and before it is
    /// moved into place. Refuse the snapshot, say because its schema is unknown, by
    /// returning an error. What it returns is passed on.
    pub async fn restore<T>(
        &self,
        name: &str,
        target: &Path,
        check: impl FnOnce(&mut Connection) -> Result<T, BoxError> + Send + 'static,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
    {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut path = target.as_os_str().to_owned();
            path.push(suffix);
            let path = PathBuf::from(path);
            if path.try_exists()? {
                return Err(Error::InTheWay(path));
            }
        }
        // Only a listed name, so that it cannot reach outside the directory.
        if !self.list().await?.iter().any(|n| n == name) {
            return Err(Error::NoSuchBackup(name.to_owned()));
        }

        // Beside the target, to be moved into place only once it has been checked.
        let parent = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let scratch = tempfile::tempdir_in(parent)?;
        let compressed = scratch.path().join("database.zst");
        let copy = scratch.path().join("database");

        let mut file = private_file(&compressed).await?;
        self.storage
            .download(&self.bucket, &self.directory.join(name), &mut file)
            .await?;
        file.flush().await?;

        let reader = BufReader::new(tokio::fs::File::open(&compressed).await?);
        let mut file = private_file(&copy).await?;
        tokio::io::copy(&mut ZstdDecoder::new(reader), &mut file).await?;
        file.flush().await?;
        file.sync_all().await?;
        drop(file);

        let path = copy.clone();
        let checked = tokio::task::spawn_blocking(move || verify(&path, check)).await??;
        // A link, unlike a rename, never replaces a file that has appeared meanwhile.
        std::fs::hard_link(&copy, target)?;
        Ok(checked)
    }

    /// Back up the database at `database` soon after it changes, and at least every
    /// interval, pruning old snapshots after each. Never returns.
    ///
    /// `marker` says what the database holds, such as the id of its latest audit entry: a
    /// snapshot is due when it differs from the last one's. While it is `None` no snapshot
    /// is made, so that an empty database, as after losing the real one, doesn't push the
    /// good snapshots out.
    pub async fn run<F>(self, database: PathBuf, marker: F)
    where
        F: Fn(&Connection) -> rusqlite::Result<Option<i64>> + Clone + Send + 'static,
    {
        let mut backed_up: Option<(i64, Instant)> = None;
        let mut ticks = tokio::time::interval(CHECK_EVERY);
        loop {
            ticks.tick().await;
            if let Err(error) = self
                .back_up_if_due(&database, marker.clone(), &mut backed_up)
                .await
            {
                tracing::error!("Database backup failed: {error}");
            }
        }
    }

    async fn back_up_if_due<F>(
        &self,
        database: &Path,
        marker: F,
        backed_up: &mut Option<(i64, Instant)>,
    ) -> Result<(), Error>
    where
        F: FnOnce(&Connection) -> rusqlite::Result<Option<i64>> + Send + 'static,
    {
        let path = database.to_owned();
        let latest = tokio::task::spawn_blocking(move || marker(&read_only(&path)?)).await??;
        let Some(latest) = latest else {
            return Ok(());
        };
        let due = match backed_up {
            Some((marked, at)) => *marked != latest || at.elapsed() >= self.interval,
            None => true,
        };
        if !due {
            return Ok(());
        }

        let name = self.create(database).await?;
        tracing::info!("Backed up the database as {name}");
        *backed_up = Some((latest, Instant::now()));
        // Only after a success, so that nothing is deleted while backups are failing. A
        // failure here is not a failed backup.
        match self.prune().await {
            Ok(deleted) if !deleted.is_empty() => {
                tracing::info!("Deleted {} old database backup(s)", deleted.len());
            }
            Ok(_) => {}
            Err(error) => tracing::warn!("Could not delete old database backups: {error}"),
        }
        Ok(())
    }
}

fn read_only(database: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::from_secs(5))?;
    Ok(connection)
}

fn snapshot(database: &Path, target: &Path) -> Result<(), Error> {
    let target = target
        .to_str()
        .ok_or_else(|| Error::Unusable("the temporary path is not UTF-8".into()))?;
    read_only(database)?.execute("VACUUM INTO ?1", [target])?;
    Ok(())
}

async fn private_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    options.open(path).await
}

fn verify<T>(
    database: &Path,
    check: impl FnOnce(&mut Connection) -> Result<T, BoxError>,
) -> Result<T, Error> {
    let mut connection = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(Error::Unusable(integrity));
    }
    check(&mut connection).map_err(|error| Error::Unusable(error.to_string()))
}

#[cfg(test)]
mod tests {
    use storage::MemoryStorage;

    use super::*;

    #[tokio::test]
    async fn a_snapshot_is_due_after_a_change_or_the_interval() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("app.db");
        let writer = Connection::open(&database).unwrap();
        writer
            .execute_batch("CREATE TABLE log (id INTEGER PRIMARY KEY);")
            .unwrap();
        let mut backups = Backups::new(
            Storage::from(MemoryStorage::with_buckets(&["test"])),
            "test",
            "app",
            Duration::from_secs(3600),
            Retention::default(),
        );
        let mut state = None;
        let mut count = async |backups: &Backups| {
            let marker =
                |db: &Connection| db.query_row("SELECT max(id) FROM log", [], |row| row.get(0));
            backups
                .back_up_if_due(&database, marker, &mut state)
                .await
                .unwrap();
            backups.list().await.unwrap().len()
        };
        let change = || {
            writer
                .execute("INSERT INTO log DEFAULT VALUES", [])
                .unwrap()
        };

        assert_eq!(count(&backups).await, 0, "an empty database is not kept");
        change();
        assert_eq!(count(&backups).await, 1);
        assert_eq!(count(&backups).await, 1, "nothing changed");
        change();
        assert_eq!(count(&backups).await, 2);
        backups.interval = Duration::ZERO;
        assert_eq!(count(&backups).await, 3);
    }
}
