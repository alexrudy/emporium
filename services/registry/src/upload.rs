//! In-progress blob uploads
//!
//! Clients send a blob in any number of requests before they say what its digest is, so
//! each upload is spooled to a temporary file and hashed as it arrives. Uploads live in
//! this process: a restart loses them, and the client has to start again.

use std::collections::HashMap;
use std::io::SeekFrom;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::Body;
use camino::Utf8Path;
use futures::StreamExt as _;
use sha2::{Digest as _, Sha256};
use tempfile::TempPath;
use tokio::fs::File;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};
use uuid::Uuid;

use crate::error::{RegistryError, RegistryResult};

/// How long an upload may sit idle before it is discarded.
const IDLE_LIMIT: Duration = Duration::from_secs(60 * 60);

/// The uploads in progress
#[derive(Debug, Clone, Default)]
pub(crate) struct Uploads {
    sessions: Arc<Mutex<HashMap<Uuid, Session>>>,
}

#[derive(Debug, Clone)]
struct Session {
    repository: String,
    upload: Arc<tokio::sync::Mutex<Upload>>,
}

impl Uploads {
    /// Start an upload, first discarding any which have been idle for too long.
    pub(crate) fn start(&self, repository: String) -> RegistryResult<Uuid> {
        let id = Uuid::new_v4();
        let session = Session {
            repository,
            upload: Arc::new(tokio::sync::Mutex::new(Upload::new()?)),
        };

        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        // An upload that is locked is in use.
        sessions.retain(|_, session| {
            session
                .upload
                .try_lock()
                .map_or(true, |upload| upload.last_used.elapsed() < IDLE_LIMIT)
        });
        sessions.insert(id, session);
        Ok(id)
    }

    /// Find an upload which was started for this repository.
    pub(crate) fn get(
        &self,
        repository: &str,
        id: Uuid,
    ) -> RegistryResult<Arc<tokio::sync::Mutex<Upload>>> {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .filter(|session| session.repository == repository)
            .map(|session| session.upload.clone())
            .ok_or_else(|| RegistryError::BlobUploadUnknown(id.to_string()))
    }

    /// Forget an upload. Its file is deleted once nothing else is using it.
    pub(crate) fn remove(
        &self,
        repository: &str,
        id: Uuid,
    ) -> RegistryResult<Arc<tokio::sync::Mutex<Upload>>> {
        let upload = self.get(repository, id)?;
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        Ok(upload)
    }
}

/// The part of a blob received so far
#[derive(Debug)]
pub(crate) struct Upload {
    file: File,
    path: TempPath,
    hasher: Sha256,
    size: u64,
    last_used: Instant,
}

impl Upload {
    fn new() -> RegistryResult<Self> {
        let (file, path) = tempfile::NamedTempFile::new()?.into_parts();
        Ok(Self {
            file: File::from_std(file),
            path,
            hasher: Sha256::new(),
            size: 0,
            last_used: Instant::now(),
        })
    }

    /// The number of bytes received
    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    /// Add a request's body to the end of the blob.
    ///
    /// If the request is cut short, what arrived is kept, and the client can resume from
    /// [`Upload::size`].
    pub(crate) async fn append(&mut self, body: Body) -> RegistryResult<()> {
        self.last_used = Instant::now();
        // An interrupted request may have written more than was counted.
        self.file.seek(SeekFrom::Start(self.size)).await?;

        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(std::io::Error::other)?;
            self.file.write_all(&chunk).await?;
            self.hasher.update(&chunk);
            self.size += chunk.len() as u64;
        }

        self.file.flush().await?;
        self.last_used = Instant::now();
        Ok(())
    }

    /// Check the blob against the digest the client gave, and return the file holding it.
    pub(crate) async fn finish(&mut self, digest: &str) -> RegistryResult<&Utf8Path> {
        let actual = format!("sha256:{}", hex::encode(self.hasher.clone().finalize()));
        if actual != digest {
            return Err(RegistryError::DigestMismatch {
                expected: digest.to_string(),
                actual,
            });
        }

        self.file.set_len(self.size).await?;
        Utf8Path::from_path(&self.path).ok_or_else(|| {
            std::io::Error::other("the temporary directory's path is not UTF-8").into()
        })
    }
}
