//! Running work off the GTK main thread.
//!
//! - Blocking work (scans, writes, undo plans) goes to GIO's thread pool through
//!   [`blocking`], and the main loop awaits the result.
//! - Async network work (MusicBrainz) runs on one small Tokio runtime ([`spawn`]). A Tokio
//!   `JoinHandle` is an ordinary future, so the GTK main loop can await it directly: no
//!   channels needed.

use std::future::Future;
use std::sync::OnceLock;

use gtk::gio;

fn tokio() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("taggertuned-net")
            .enable_all()
            .build()
            .expect("the Tokio runtime starts")
    })
}

/// Enter the Tokio runtime, for building clients that expect one.
pub(crate) fn enter() -> tokio::runtime::EnterGuard<'static> {
    tokio().enter()
}

/// Run `future` on the Tokio runtime and wait for it without blocking the main loop.
pub(crate) async fn spawn<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match tokio().spawn(future).await {
        Ok(output) => output,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Run `work` on a worker thread and wait for it without blocking the main loop.
pub(crate) async fn blocking<T, F>(work: F) -> T
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    match gio::spawn_blocking(work).await {
        Ok(output) => output,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
