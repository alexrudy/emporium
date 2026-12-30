//! Backblaze B2 Storage Driver

mod application;
mod bucket;
mod client;
mod download;
mod errors;
mod file;
mod multi;
mod retry;
mod upload;

/// The name of the storage driver.
const B2_STORAGE_NAME: &str = "B2";

/// URL Scheme which should be registered for this storage driver.
const B2_STORAGE_SCHEME: &str = "b2";

/// The largest file which B2 accepts in a single upload.
const B2_MAX_SINGLE_UPLOAD: usize = 5_000_000_000;

/// Number of file parts to simultaneously upload.
const B2_DEFAULT_CONCURRENCY: usize = 4;

/// Default timeout for regular requests
const B2_DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Default connect timeout
const B2_DEFAULT_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub use crate::application::B2ApplicationKey;
pub use crate::client::B2Client;
pub use crate::errors::{B2Error, B2RequestError};
pub use crate::multi::{B2MultiClient, B2MultiConfig};
