use std::io;

use tokio_util::sync::CancellationToken;

/// A token which is cancelled when the process is asked to stop, by SIGTERM
/// (as from systemd) or Ctrl-C.
///
/// Give clones of it to background tasks and long-lived responses, so that they
/// end along with the server. Must be called within a Tokio runtime.
pub fn shutdown_on_signal() -> io::Result<CancellationToken> {
    let token = CancellationToken::new();
    let signalled = signals()?;
    let cancel = token.clone();
    tokio::spawn(async move {
        signalled.await;
        tracing::info!("shutting down");
        cancel.cancel();
    });
    Ok(token)
}

/// Listen for the signals now, so that failing to is reported to the caller.
#[cfg(unix)]
fn signals() -> io::Result<impl Future<Output = ()> + Send> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

#[cfg(not(unix))]
fn signals() -> io::Result<impl Future<Output = ()> + Send> {
    Ok(async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    })
}
