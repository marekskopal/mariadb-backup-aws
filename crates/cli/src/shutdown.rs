//! SIGINT/SIGTERM, shared by everything that has to stop on them.

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

/// Resolves when a shutdown signal arrived; cheap to clone.
#[derive(Clone)]
pub struct Shutdown(watch::Receiver<Option<&'static str>>);

impl Shutdown {
    /// Installs the signal handlers. Must be called inside the runtime.
    pub fn listen() -> Self {
        let (sender, receiver) = watch::channel(None);
        if let (Ok(mut interrupt), Ok(mut terminate)) = (
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        ) {
            tokio::spawn(async move {
                let name = tokio::select! {
                    _ = interrupt.recv() => "SIGINT",
                    _ = terminate.recv() => "SIGTERM",
                };
                let _ = sender.send(Some(name));
            });
        } else {
            tracing::warn!(
                "cannot install signal handlers; SIGINT and SIGTERM will not stop cleanly"
            );
        }
        Self(receiver)
    }

    /// Waits for a signal and returns its name.
    pub async fn requested(mut self) -> &'static str {
        loop {
            if let Some(name) = *self.0.borrow_and_update() {
                return name;
            }
            if self.0.changed().await.is_err() {
                return std::future::pending().await;
            }
        }
    }
}
