use std::{
    fmt,
    future::Future,
    sync::{
        Arc,
        MutexGuard,
        PoisonError,
    },
    time::Duration,
};

use tokio::time::error::Elapsed;
use tokio_util::{
    sync::CancellationToken,
    task::TaskTracker,
};

#[cfg(feature = "signal")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShutdownOutcome {
    Completed,
    TimedOut,
    Forced(crate::signal::ShutdownSignal),
}

#[cfg(feature = "signal")]
impl ShutdownOutcome {
    /// [`std::process::exit`] runs no destructors, so `before_exit` has to flush queued work such as logs.
    /// 130 is the shell's SIGINT status (128 + 2), used whatever the outcome.
    pub fn exit_unless_completed(self, before_exit: impl FnOnce(Self)) {
        if self != Self::Completed {
            before_exit(self);
            std::process::exit(130);
        }
    }
}

/// Tracks spawned tasks and hands each [`spawn_with_token`](Self::spawn_with_token) task a child of
/// one root token, so [`cancel`](Self::cancel) also reaches tasks spawned afterwards until
/// [`reopen`](Self::reopen).
///
/// Clones share the same tasks and tokens. Waiting from a task spawned by this manager never
/// completes, because the manager waits for that task too.
#[derive(Clone)]
pub struct TaskManager {
    inner: Arc<TaskManagerInner>,
}

struct TaskManagerInner {
    // Keep reopened roots linked to the original parent.
    parent: Option<CancellationToken>,
    root: std::sync::Mutex<CancellationToken>,
    tracker: TaskTracker,
}

impl fmt::Debug for TaskManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskManager")
            .field("parent", &self.inner.parent)
            .field("root", &self.inner.root)
            .field("tracker", &self.inner.tracker)
            .finish()
    }
}

impl Default for TaskManager {
    fn default() -> Self {
        Self::from_parent(None)
    }
}

impl TaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancelling `parent` cancels every task token, including tokens handed out after a
    /// [`reopen`](Self::reopen).
    pub fn with_parent(parent: &CancellationToken) -> Self {
        Self::from_parent(Some(parent))
    }

    pub fn cancel(&self) {
        // Cancellation can synchronously wake waiters that call back into the manager.
        let root = self.root().clone();
        root.cancel();
    }

    /// Waits until the manager is cancelled or the process receives a shutdown signal, and cancels it
    /// on a signal. Returns the signal, or `None` if the manager was cancelled otherwise. See
    /// [`wait_for_shutdown_signal`](crate::signal::wait_for_shutdown_signal) for how the handlers
    /// behave afterwards.
    #[cfg(feature = "signal")]
    pub async fn cancel_on_shutdown_signal(&self) -> std::io::Result<Option<crate::signal::ShutdownSignal>> {
        let root = self.root().clone();
        tokio::select! {
            biased;
            () = root.cancelled() => Ok(None),
            result = crate::signal::wait_for_shutdown_signal() => {
                let signal = result?;
                root.cancel();
                Ok(Some(signal))
            },
        }
    }

    /// Waits like [`cancel_on_shutdown_signal`](Self::cancel_on_shutdown_signal), then cancels the
    /// manager and waits up to `grace` for its tasks. The second shutdown signal overall returns
    /// [`ShutdownOutcome::Forced`] at once, so when the manager was cancelled without a signal, the first
    /// signal during the grace period only requests the shutdown already in progress. That signal does
    /// not terminate the process by itself, so the caller should exit. Only failing to register the first
    /// wait is an error; failing to listen for later signals is ignored. Remaining tasks keep running and
    /// stay tracked.
    ///
    /// On Windows, the system still ends the process a few seconds after
    /// [`CtrlClose`](crate::signal::ShutdownSignal::CtrlClose) or
    /// [`CtrlShutdown`](crate::signal::ShutdownSignal::CtrlShutdown), whatever `grace` is.
    ///
    /// # Panics
    ///
    /// See [`shutdown_with_timeout`](Self::shutdown_with_timeout) for the grace timeout. On Unix,
    /// listening for signals requires Tokio's I/O driver.
    #[cfg(feature = "signal")]
    pub async fn shutdown_on_signal(&self, grace: Duration) -> std::io::Result<ShutdownOutcome> {
        let signalled = self.cancel_on_shutdown_signal().await?.is_some();
        let forced = async {
            if !signalled {
                crate::signal::wait_for_shutdown_signal().await?;
            }

            crate::signal::wait_for_shutdown_signal().await
        };

        tokio::select! {
            // A signal that arrived before the deadline wins over a timeout seen in the same poll.
            biased;
            Ok(signal) = forced => Ok(ShutdownOutcome::Forced(signal)),
            result = self.shutdown_with_timeout(grace) => Ok(match result {
                Ok(()) => ShutdownOutcome::Completed,
                Err(_) => ShutdownOutcome::TimedOut,
            }),
        }
    }

    #[cfg(all(feature = "logger", feature = "signal"))]
    pub async fn shutdown_on_signal_or_exit(
        &self,
        grace: Duration,
        logger_guard: &crate::logger::LoggerGuard,
    ) -> std::io::Result<()> {
        self.shutdown_on_signal(grace).await?.exit_unless_completed(|outcome| {
            tracing::warn!(?outcome, "shutdown did not complete");
            let _ = logger_guard.flush();
        });

        Ok(())
    }

    pub fn is_cancelled(&self) -> bool {
        self.root().is_cancelled()
    }

    pub fn is_empty(&self) -> bool {
        self.inner.tracker.is_empty()
    }

    pub fn len(&self) -> usize {
        self.inner.tracker.len()
    }

    /// Hands out fresh tokens again after [`cancel`](Self::cancel); does nothing if the root token is
    /// not cancelled. Calling it while a shutdown is still waiting lets new tasks keep that shutdown
    /// waiting.
    pub fn reopen(&self) {
        let mut root = self.root();
        if root.is_cancelled() {
            *root = Self::new_root(self.inner.parent.as_ref());
        }
    }

    pub async fn shutdown(&self) {
        self.cancel();
        self.inner.tracker.wait().await;
    }

    /// On timeout the remaining tasks keep running and stay tracked.
    ///
    /// # Panics
    ///
    /// Creating the [`timeout`](tokio::time::timeout) can panic before cancellation if the runtime
    /// has no time driver.
    pub async fn shutdown_with_timeout(&self, timeout: Duration) -> anyhow::Result<(), Elapsed> {
        // Defer observing the tracker until after cancellation, which can wake code that spawns tasks.
        let wait = tokio::time::timeout(timeout, self.wait());
        self.cancel();
        wait.await
    }

    /// The task gets no cancel signal, but [`wait`](Self::wait) and [`shutdown`](Self::shutdown) still
    /// wait for it.
    pub fn spawn<F>(&self, future: F) -> tokio::task::JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.inner.tracker.spawn(future)
    }

    /// Like [`spawn_with_token`](Self::spawn_with_token), but cancels the manager once the task ends
    /// for any reason, including returning early, panicking or being aborted. Tasks that ignore their
    /// token, or were spawned without one, keep running.
    pub fn spawn_critical<F, Fut>(&self, f: F) -> tokio::task::JoinHandle<Fut::Output>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        let root = self.root().clone();
        let future = f(root.child_token());
        let cancel_on_exit = root.drop_guard();
        self.spawn(async move {
            let _cancel_on_exit = cancel_on_exit;
            future.await
        })
    }

    pub fn spawn_with_token<F, Fut>(&self, f: F) -> tokio::task::JoinHandle<Fut::Output>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future + Send + 'static,
        Fut::Output: Send + 'static,
    {
        self.spawn(f(self.token()))
    }

    /// Returns a child of the current root, cancelled by [`cancel`](Self::cancel) or the parent; a later
    /// [`reopen`](Self::reopen) does not revive it.
    pub fn token(&self) -> CancellationToken {
        self.root().child_token()
    }

    /// Includes tasks spawned while waiting, but returns as soon as the manager is empty, even if a task
    /// is spawned right after.
    pub async fn wait(&self) {
        self.inner.tracker.wait().await;
    }

    fn from_parent(parent: Option<&CancellationToken>) -> Self {
        let root = Self::new_root(parent);
        // A closed tracker still accepts spawns; staying closed makes `wait` mean "until empty".
        let tracker = TaskTracker::new();
        tracker.close();

        Self {
            inner: Arc::new(TaskManagerInner {
                parent: parent.cloned(),
                root: std::sync::Mutex::new(root),
                tracker,
            }),
        }
    }

    fn new_root(parent: Option<&CancellationToken>) -> CancellationToken {
        parent.map_or_else(CancellationToken::new, CancellationToken::child_token)
    }

    fn root(&self) -> MutexGuard<'_, CancellationToken> {
        // The guarded token stays valid even if a holder panicked.
        self.inner.root.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
