//! Serve an [`axum::Router`] with [`hyperdriver`].
//!
//! ```no_run
//! # use std::time::Duration;
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let shutdown = web_server::shutdown_on_signal()?;
//! let router = web_server::StandardLayers::new().apply(axum::Router::new());
//! let listener = web_server::bind(&"ip/127.0.0.1:3000".parse()?).await?;
//! web_server::serve(listener, router, shutdown, Duration::from_secs(30)).await?;
//! # Ok(())
//! # }
//! ```

mod address;
mod layers;
mod serve;
mod shutdown;

pub use address::{deserialize_address, parse_address};
pub use layers::StandardLayers;
pub use serve::{bind, serve};
pub use shutdown::shutdown_on_signal;

pub use hyperdriver::server::ServerError;
pub use hyperdriver::server::conn::Acceptor;
pub use hyperdriver::stream::bind::{
    BindAddr, BindError, BindListener, BindStreamAddr, ParseBindAddrError,
};
pub use tokio_util::sync::CancellationToken;
