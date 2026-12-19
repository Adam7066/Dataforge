//! The tokio runtime that owns every database socket.
//!
//! GPUI runs its own executors, and the database drivers need tokio. All
//! database I/O is spawned here; a GPUI task awaits the returned
//! [`tokio::task::JoinHandle`] (an ordinary future) and applies the result to
//! its entity on the UI thread. The UI thread never blocks on I/O.

use std::{future::Future, sync::OnceLock};

use tokio::runtime::Runtime;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("dataforge-io")
            .enable_all()
            .build()
            .expect("failed to start the tokio runtime")
    })
}

/// Start the I/O runtime now rather than on first use, so a failure to start
/// it surfaces at launch.
pub fn init() {
    runtime();
}

/// Run `future` on the I/O runtime.
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future)
}
