//! Replacing a local file only once its new contents are complete.

use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;

use camino::{Utf8Path, Utf8PathBuf};
use tempfile::TempPath;
use tokio::io::AsyncWriteExt;

use crate::driver::io_error_to_storage;
use crate::error::{StorageError, StorageErrorKind};

/// How many symbolic links are followed before a destination is rejected.
const MAX_SYMLINK_HOPS: usize = 40;

/// A local file which is written in place of a destination.
///
/// Contents are written to a temporary file, which [`AtomicFile::commit`] renames over the
/// destination. If the writer fails, or the `AtomicFile` is dropped before it is committed,
/// the temporary file is removed and the destination is left as it was.
///
/// This protects against failed transfers, not power loss. The contents are not synced to disk
/// before the rename, so after a crash the new file may be empty or incomplete, and the old
/// contents are gone.
///
/// Symbolic links in the destination are followed, so the file written is the one they name.
/// The temporary file goes beside that file, unless a `temp_dir` is given. A new file gets the
/// same mode as `File::create` would give it, and an existing file keeps its mode. The owner of
/// the file and any hard links to it are not kept. A file which can't be opened for writing is an
/// error, as it would be if it were written directly.
///
/// If the destination exists but is not a regular file, such as a FIFO or a device, it is
/// written directly, because renaming over it would replace it. A directory is an error.
#[derive(Debug)]
pub struct AtomicFile {
    destination: Utf8PathBuf,
    /// The temporary file, or `None` when writing directly to a non-regular file.
    temp: Option<TempPath>,
    writer: tokio::io::BufWriter<tokio::fs::File>,
}

impl AtomicFile {
    /// Open a temporary file to be renamed over `destination` by [`AtomicFile::commit`].
    ///
    /// Parent directories of the destination are created if they are missing. `temp_dir` must
    /// be on the same filesystem as the destination, and defaults to the destination's directory.
    pub async fn create(
        destination: &Utf8Path,
        temp_dir: Option<&Utf8Path>,
    ) -> Result<Self, StorageError> {
        let target = resolve_symlinks(destination)
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;

        let existing = match tokio::fs::symlink_metadata(&target).await {
            Ok(metadata) => Some(metadata),
            Err(err) if err.kind() == ErrorKind::NotFound => None,
            Err(err) => return Err(io_error_to_storage("tokio::fs", err)),
        };

        if let Some(parent) = target.parent().filter(|p| !p.as_str().is_empty()) {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| io_error_to_storage("tokio::fs", e))?;
        }

        match existing {
            Some(metadata) if !metadata.is_file() => {
                let file = tokio::fs::File::create(&target)
                    .await
                    .map_err(|e| io_error_to_storage("tokio::fs", e))?;
                Ok(Self {
                    destination: target,
                    temp: None,
                    writer: tokio::io::BufWriter::new(file),
                })
            }
            existing => {
                let dir =
                    temp_dir
                        .map(Utf8Path::to_owned)
                        .unwrap_or_else(|| match target.parent() {
                            Some(parent) if !parent.as_str().is_empty() => parent.to_owned(),
                            _ => Utf8PathBuf::from("."),
                        });
                if existing.is_some() {
                    // A rename only needs a writable directory, so check that the file itself
                    // may be written. Otherwise a read-only file would be replaced.
                    tokio::fs::OpenOptions::new()
                        .write(true)
                        .open(&target)
                        .await
                        .map_err(|e| io_error_to_storage("tokio::fs", e))?;
                }
                let mode = existing.map(|metadata| metadata.permissions());

                tokio::fs::create_dir_all(&dir)
                    .await
                    .map_err(|e| io_error_to_storage("tokio::fs", e))?;

                // `tempfile` opens the file with this mode, so the umask applies as it does
                // for `File::create`. An existing file's mode is then set exactly.
                let (file, temp) = tokio::task::spawn_blocking(move || {
                    let named = tempfile::Builder::new()
                        .prefix(".storage-")
                        .permissions(std::fs::Permissions::from_mode(0o666))
                        .tempfile_in(dir.as_std_path())?;
                    if let Some(mode) = mode {
                        std::fs::set_permissions(named.path(), mode)?;
                    }
                    Ok::<_, std::io::Error>(named.into_parts())
                })
                .await
                .map_err(|e| StorageError::new("tokio::fs", StorageErrorKind::Other, e))?
                .map_err(|e| io_error_to_storage("tokio::fs", e))?;

                Ok(Self {
                    destination: target,
                    temp: Some(temp),
                    writer: tokio::io::BufWriter::new(tokio::fs::File::from_std(file)),
                })
            }
        }
    }

    /// The writer for the contents of the file.
    pub fn writer(&mut self) -> &mut tokio::io::BufWriter<tokio::fs::File> {
        &mut self.writer
    }

    /// Flush the contents and rename the file over the destination.
    ///
    /// If this fails, the destination is left as it was.
    pub async fn commit(mut self) -> Result<(), StorageError> {
        self.writer
            .shutdown()
            .await
            .map_err(|e| io_error_to_storage("tokio::fs", e))?;

        if let Some(temp) = self.temp.take() {
            let destination = self.destination;
            // A failed rename returns the `TempPath`, which removes the file when it is dropped.
            tokio::task::spawn_blocking(move || temp.persist(destination))
                .await
                .map_err(|e| StorageError::new("tokio::fs", StorageErrorKind::Other, e))?
                .map_err(|e| io_error_to_storage("tokio::fs", e.error))?;
        }
        Ok(())
    }
}

/// Follow symbolic links from `path` to the path they name.
///
/// The final path does not need to exist, so a dangling link names the file that would be created.
async fn resolve_symlinks(path: &Utf8Path) -> std::io::Result<Utf8PathBuf> {
    let mut current = path.to_owned();
    for _ in 0..MAX_SYMLINK_HOPS {
        let metadata = match tokio::fs::symlink_metadata(&current).await {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(current),
            Err(err) => return Err(err),
        };
        if !metadata.is_symlink() {
            return Ok(current);
        }

        let link = tokio::fs::read_link(&current).await?;
        let link = Utf8PathBuf::from_path_buf(link).map_err(|_| {
            std::io::Error::new(ErrorKind::InvalidData, "symbolic link target is not UTF-8")
        })?;
        current = if link.is_absolute() {
            link
        } else {
            current.parent().unwrap_or(Utf8Path::new("")).join(link)
        };
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}
