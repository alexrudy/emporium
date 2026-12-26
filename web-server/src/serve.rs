use std::{io, net::SocketAddr, time::Duration};

use axum::Router;
use hyperdriver::server::{
    Server, ServerConnectionInfoExt as _, ServerError, ServerProtocolExt as _, conn::Acceptor,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Listen on `address`, and log where.
pub async fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    let listener = TcpListener::bind(address)
        .await
        .map_err(|error| io::Error::new(error.kind(), format!("binding {address}: {error}")))?;
    tracing::info!(address = %listener.local_addr()?, "listening");
    Ok(listener)
}

/// Serve `router` over HTTP/1.1 and HTTP/2 until `shutdown` is cancelled.
///
/// `listener` is a [`TcpListener`], a Unix listener, or an [`Acceptor`], which
/// is how TLS is served. Each request has its connection's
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
