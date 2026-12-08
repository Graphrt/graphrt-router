//! Graceful shutdown: on SIGTERM stop accepting connections, let running requests finish
//! (up to a limit), and make `/healthz` fail meanwhile.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use tokio::net::TcpListener;

/// Set once the process was told to stop.
#[derive(Clone, Debug, Default)]
pub struct Drain(Arc<AtomicBool>);

impl Drain {
    pub fn start(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Resolves on SIGTERM (what ECS sends) or SIGINT (Ctrl-C).
pub async fn termination_signal() -> anyhow::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term =
        signal(SignalKind::terminate()).context("could not install the SIGTERM handler")?;
    let mut int =
        signal(SignalKind::interrupt()).context("could not install the SIGINT handler")?;
    tokio::select! {
        _ = term.recv() => tracing::info!("SIGTERM received, draining"),
        _ = int.recv() => tracing::info!("SIGINT received, draining"),
    }
    Ok(())
}

/// Serve until `stop` resolves, then stop accepting, mark `drain`, and wait up to
/// `drain_for` for running requests. Returns `Ok` also when the limit cut the wait short.
pub async fn serve_until(
    listener: TcpListener,
    app: Router,
    drain: Drain,
    stop: impl Future<Output = ()> + Send + 'static,
    drain_for: Duration,
) -> anyhow::Result<()> {
    let (begin_tx, begin_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = begin_rx.await;
        })
        .await
    });
    tokio::pin!(server);
    tokio::select! {
        done = &mut server => {
            return done.context("server task failed")?.context("server error");
        }
        () = stop => {}
    }
    drain.start();
    let _ = begin_tx.send(());
    match tokio::time::timeout(drain_for, &mut server).await {
        Ok(done) => done.context("server task failed")?.context("server error"),
        Err(_) => {
            tracing::warn!(
                drain_secs = drain_for.as_secs(),
                "drain limit reached, exiting with requests still running"
            );
            Ok(())
        }
    }
}
