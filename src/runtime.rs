//! Private Tokio runtime that owns every request, so the HTTP client's
//! connections outlive any caller's runtime.

use std::future::Future;
use std::sync::OnceLock;

use crate::error::{ErrorKind, GithubError, GithubResult};

fn runtime() -> GithubResult<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, String>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .thread_name("tinysandbox-github")
                .build()
                .map_err(|err| err.to_string())
        })
        .as_ref()
        .map_err(|err| GithubError::new(ErrorKind::Transport, format!("runtime failed to start: {err}")))
}

/// Runs `future` on the private runtime and awaits it from any executor.
pub(crate) async fn spawn<F, T>(future: F) -> GithubResult<T>
where
    F: Future<Output = GithubResult<T>> + Send + 'static,
    T: Send + 'static,
{
    runtime()?
        .spawn(future)
        .await
        .map_err(|err| GithubError::new(ErrorKind::Transport, format!("mount task failed: {err}")))?
}

/// Runs `future` on the private runtime and blocks the calling thread.
#[cfg(feature = "tinysandbox")]
pub(crate) fn block_on<F, T>(future: F) -> GithubResult<T>
where
    F: Future<Output = GithubResult<T>> + Send + 'static,
    T: Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    runtime()?.spawn(async move {
        let _ = sender.send(future.await);
    });
    receiver
        .recv()
        .map_err(|_| GithubError::new(ErrorKind::Transport, "mount task stopped"))?
}
