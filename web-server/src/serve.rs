use std::time::Duration;

use axum::Router;
use hyperdriver::server::{
    Server, ServerConnectionInfoExt as _, ServerError, ServerProtocolExt as _, conn::Acceptor,
};
use hyperdriver::stream::bind::{BindAddr, BindError, BindListener};
use tokio_util::sync::CancellationToken;

/// Listen on `address`, and log where.
///
/// An address names its protocol, so that it can come from configuration:
/// `ip/127.0.0.1:3000`, `if/eth0:3000`, `unix//run/app.sock`, or `systemd/web`
/// for a socket passed by systemd. See [`hyperdriver::stream::bind`],
/// and [`deserialize_address`](crate::deserialize_address) to read one.
///
/// The [`BindError`]'s message names the address. Why it could not be bound is
/// in its [`source`](std::error::Error::source).
pub async fn bind(address: &BindAddr) -> Result<BindListener, BindError> {
    let listener = address.bind().await?;
    // `address` may leave the port, interface or socket path to be resolved.
    match listener.local_addr() {
        Ok(local) => tracing::info!(%address, %local, "listening"),
        Err(error) => tracing::info!(%address, %error, "listening, at an unknown local address"),
    }
    Ok(listener)
}

/// Serve `router` over HTTP/1.1 and HTTP/2 until `shutdown` is cancelled.
///
/// `listener` is from [`bind`], or is a Tokio TCP or Unix listener, or an
/// [`Acceptor`], which is how TLS is served. Each request has its connection's
/// `hyperdriver::info::ConnectionInfo` in its extensions.
///
/// On shutdown no more connections are accepted, and those which are open have
/// `drain` to finish before they are closed.
///
/// Errors accepting a connection are handled by `chateau`'s
/// `DefaultAcceptPolicy`, which carries on past those which should pass.
pub async fn serve(
    listener: impl Into<Acceptor>,
    router: Router,
    shutdown: CancellationToken,
    drain: Duration,
) -> Result<(), ServerError> {
    let served = Server::builder::<http::Request<hyperdriver::Body>>()
        .with_acceptor(listener.into())
        .with_shared_service(router)
        .with_connection_info()
        .with_auto_http()
        .with_tokio()
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .with_timeout(drain)
        .await;

    match served {
        // The connections were closed, as asked, so this is not a failure to serve.
        Err(ServerError::ShutdownTimeout) => {
            tracing::warn!(?drain, "closed connections which had not finished");
            Ok(())
        }
        served => served,
    }
}
