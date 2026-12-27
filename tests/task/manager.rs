use std::{
    future::pending,
    pin::pin,
    sync::Arc,
    task::{
        Context,
        Wake,
        Waker,
    },
    thread,
    time::Duration,
};

use kikiutils::task::manager::TaskManager;
use tokio_util::sync::CancellationToken;

const COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);

#[tokio::test]
async fn wait_returns_once_every_task_finished() {
    let manager = TaskManager::new();
    let release = CancellationToken::new();
    for _ in 0..8 {
        let release = release.clone();
        manager.spawn(async move { release.cancelled().await });
    }

    assert_eq!(manager.len(), 8);

    let mut wait = pin!(manager.wait());
    assert!(wait.as_mut().poll(&mut Context::from_waker(Waker::noop())).is_pending());

    release.cancel();
    tokio::time::timeout(COMPLETION_TIMEOUT, wait).await.unwrap();

    assert!(manager.is_empty());
}

#[tokio::test]
async fn shutdown_cancels_tokens_and_waits_for_tasks_spawned_during_shutdown() {
    let manager = TaskManager::new();
    let child_cancelled = CancellationToken::new();

    let spawning_manager = manager.clone();
    let reported_child_cancelled = child_cancelled.clone();
    manager.spawn_with_token(async move |cancel_token| {
        cancel_token.cancelled().await;
        spawning_manager.spawn_with_token(async move |child_token| {
            tokio::task::yield_now().await;
            if child_token.is_cancelled() {
                reported_child_cancelled.cancel();
            }
        });
    });

    tokio::time::timeout(COMPLETION_TIMEOUT, manager.shutdown())
        .await
        .unwrap();

    assert!(child_cancelled.is_cancelled());
    assert!(manager.is_empty());
}

#[tokio::test]
async fn reopen_hands_out_fresh_tokens_after_cancel() {
    let manager = TaskManager::new();
    let token_before_cancel = manager.token();
    manager.shutdown().await;
    assert!(token_before_cancel.is_cancelled());
    assert!(manager.is_cancelled());

    let cancelled_before_reopen = manager.spawn_with_token(async |cancel_token| cancel_token.is_cancelled());
    assert!(cancelled_before_reopen.await.unwrap());

    manager.reopen();
    assert!(token_before_cancel.is_cancelled());
    assert!(!manager.token().is_cancelled());
    let cancelled_after_reopen = manager.spawn_with_token(async |cancel_token| cancel_token.is_cancelled());
    assert!(!cancelled_after_reopen.await.unwrap());
}

#[test]
fn cancelling_one_child_keeps_its_sibling_linked_across_reopen() {
    let manager = TaskManager::new();
    let token = manager.token();
    manager.token().cancel();
    assert!(!manager.is_cancelled());
    assert!(!token.is_cancelled());

    manager.reopen();
    manager.cancel();
    assert!(token.is_cancelled());
}

#[test]
fn cancelling_the_parent_reaches_tokens_handed_out_after_reopen() {
    let parent = CancellationToken::new();
    let manager = TaskManager::with_parent(&parent);
    manager.cancel();
    manager.reopen();

    let token = manager.token();
    assert!(!token.is_cancelled());
    parent.cancel();
    assert!(token.is_cancelled());

    manager.reopen();
    assert!(manager.token().is_cancelled());
}

#[tokio::test]
async fn clones_share_tasks_and_tokens() {
    let manager = TaskManager::new();
    let clone = manager.clone();
    let task = clone.spawn_with_token(async |cancel_token| cancel_token.cancelled().await);

    assert_eq!(manager.len(), 1);
    manager.cancel();
    tokio::time::timeout(COMPLETION_TIMEOUT, task).await.unwrap().unwrap();
    assert!(clone.is_empty());
}

#[test]
fn cancellation_waiter_can_query_the_manager_when_woken() {
    struct CancellationObserver {
        manager: TaskManager,
        observed: std::sync::mpsc::Sender<bool>,
    }

    impl Wake for CancellationObserver {
        fn wake(self: Arc<Self>) {
            self.observed.send(self.manager.is_cancelled()).unwrap();
        }
    }

    let (observed, observation) = std::sync::mpsc::channel();
    let cancel = thread::spawn(move || {
        let manager = TaskManager::new();
        let token = manager.token();
        let waker = Waker::from(Arc::new(CancellationObserver {
            manager: manager.clone(),
            observed,
        }));

        let mut cancelled = pin!(token.cancelled());
        assert!(cancelled.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());
        manager.cancel();
    });

    assert!(observation.recv_timeout(COMPLETION_TIMEOUT).unwrap());
    cancel.join().unwrap();
}

#[tokio::test]
async fn critical_task_cancels_the_manager_on_return_panic_or_abort() {
    let manager = TaskManager::new();
    let other_task = manager.spawn_with_token(async |cancel_token| cancel_token.cancelled().await);
    manager.spawn_critical(async |_| ());

    tokio::time::timeout(COMPLETION_TIMEOUT, other_task)
        .await
        .unwrap()
        .unwrap();

    assert!(manager.is_cancelled());

    manager.reopen();
    let critical = manager.spawn_critical(async |_| panic!("critical task failed"));
    assert!(
        tokio::time::timeout(COMPLETION_TIMEOUT, critical)
            .await
            .unwrap()
            .unwrap_err()
            .is_panic()
    );

    assert!(manager.is_cancelled());

    manager.reopen();
    let critical = manager.spawn_critical(|_| pending::<()>());
    critical.abort();
    assert!(critical.await.unwrap_err().is_cancelled());
    assert!(manager.is_cancelled());
}

#[tokio::test]
async fn old_critical_task_cannot_cancel_a_reopened_manager() {
    let manager = TaskManager::new();
    let old = manager.spawn_critical(async |token| token.is_cancelled());
    manager.cancel();
    manager.reopen();
    assert!(old.await.unwrap());
    assert!(!manager.is_cancelled());
}

#[tokio::test]
async fn shutdown_with_timeout_reports_tasks_that_ignore_cancel() {
    let manager = TaskManager::new();
    manager.spawn_with_token(async |cancel_token| cancel_token.cancelled().await);
    manager.shutdown_with_timeout(COMPLETION_TIMEOUT).await.unwrap();
    assert!(manager.is_empty());

    manager.reopen();
    let stuck_task = manager.spawn(pending::<()>());
    manager.shutdown_with_timeout(Duration::ZERO).await.unwrap_err();
    assert!(manager.is_cancelled());
    assert!(!stuck_task.is_finished());
    assert_eq!(manager.len(), 1);

    stuck_task.abort();
    manager.wait().await;
    assert!(manager.is_empty());
}

#[test]
fn shutdown_with_timeout_panics_before_cancelling_without_time_driver() {
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let manager = TaskManager::new();
    let token = manager.token();
    let shutdown = runtime.spawn(async move { manager.shutdown_with_timeout(COMPLETION_TIMEOUT).await });

    let panic = runtime.block_on(shutdown).unwrap_err().into_panic();
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap();

    assert!(message.contains("timers are disabled"), "{message}");
    assert!(!token.is_cancelled());
}
