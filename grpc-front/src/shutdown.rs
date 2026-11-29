use std::future::Future;
use tokio::sync::watch;

/// Resolves once shutdown is signalled, or once its sender is gone: nobody
/// can signal it then, so waiting longer would never end.
pub async fn wait_for_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow_and_update() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

/// Runs `work` unless shutdown comes first, in which case `work` is dropped
/// and `None` is returned.
pub async fn unless_shutdown<F: Future>(
    shutdown: &mut watch::Receiver<bool>,
    work: F,
) -> Option<F::Output> {
    tokio::select! {
        biased;
        _ = wait_for_shutdown(shutdown) => None,
        output = work => Some(output),
    }
}
