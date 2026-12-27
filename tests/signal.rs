//! A single test in its own binary keeps process-wide signals from reaching unrelated listeners.
#![cfg(all(unix, feature = "signal", feature = "task"))]
use std::{
    future::poll_fn,
    pin::{
        Pin,
        pin,
    },
    process,
    task::Poll,
    time::Duration,
};

use kikiutils::{
    signal::{
        ShutdownSignal,
        wait_for_shutdown_signal,
    },
    task::manager::{
        ShutdownOutcome,
        TaskManager,
    },
};
use tokio_util::sync::CancellationToken;

const COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);

fn send_signal(signal: &str) {
    let pid = process::id().to_string();
    assert!(
        process::Command::new("kill")
            .args([signal, &pid])
            .status()
            .unwrap()
            .success()
    );
}

async fn poll_pending(mut future: Pin<&mut impl Future>) {
    assert!(poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await);
}

#[tokio::test]
async fn shutdown_signal_waits_end_on_cancel_or_signal() {
    let manager = TaskManager::new();
    let mut wait = pin!(manager.cancel_on_shutdown_signal());
    // The first poll registers the handlers, so the signal below cannot terminate the process.
    poll_pending(wait.as_mut()).await;
    manager.cancel();
    assert_eq!(
        tokio::time::timeout(COMPLETION_TIMEOUT, wait).await.unwrap().unwrap(),
        None
    );

    for (arg, expected, label) in [
        ("-TERM", ShutdownSignal::Terminate, "SIGTERM"),
        ("-INT", ShutdownSignal::Interrupt, "SIGINT"),
    ] {
        manager.reopen();
        let mut wait = pin!(manager.cancel_on_shutdown_signal());
        poll_pending(wait.as_mut()).await;
        send_signal(arg);
        let signal = tokio::time::timeout(COMPLETION_TIMEOUT, wait)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(signal, expected);
        assert_eq!(signal.to_string(), label);
        assert!(manager.is_cancelled());
    }

    let manager = TaskManager::new();
    manager.spawn_with_token(async |token| token.cancelled().await);
    let mut shutdown = pin!(manager.shutdown_on_signal(COMPLETION_TIMEOUT));
    poll_pending(shutdown.as_mut()).await;
    manager.cancel();
    let outcome = tokio::time::timeout(COMPLETION_TIMEOUT, shutdown)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(outcome, ShutdownOutcome::Completed);
    assert!(manager.is_empty());

    // A reopen after the cancellation the shutdown waits for leaves the new root running.
    let manager = TaskManager::new();
    let mut shutdown = pin!(manager.shutdown_on_signal(COMPLETION_TIMEOUT));
    poll_pending(shutdown.as_mut()).await;
    manager.cancel();
    manager.reopen();
    let outcome = tokio::time::timeout(COMPLETION_TIMEOUT, shutdown)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(outcome, ShutdownOutcome::Completed);
    assert!(!manager.is_cancelled());

    let manager = TaskManager::new();
    let stuck = manager.spawn(std::future::pending::<()>());
    manager.cancel();
    let outcome = tokio::time::timeout(
        COMPLETION_TIMEOUT,
        manager.shutdown_on_signal(Duration::from_millis(20)),
    )
    .await
    .unwrap()
    .unwrap();

    assert_eq!(outcome, ShutdownOutcome::TimedOut);
    assert_eq!(manager.len(), 1);
    stuck.abort();

    // Without a signal starting the shutdown, the first signal during the grace period is not forced.
    let manager = TaskManager::new();
    let listening = CancellationToken::new();
    let listening_token = listening.clone();
    manager.spawn(async move {
        let mut wait = pin!(wait_for_shutdown_signal());
        poll_pending(wait.as_mut()).await;
        listening.cancel();
        wait.await
    });

    manager.cancel();
    let mut shutdown = pin!(manager.shutdown_on_signal(COMPLETION_TIMEOUT));
    poll_pending(shutdown.as_mut()).await;
    tokio::time::timeout(COMPLETION_TIMEOUT, listening_token.cancelled())
        .await
        .unwrap();

    send_signal("-TERM");
    let outcome = tokio::time::timeout(COMPLETION_TIMEOUT, shutdown)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(outcome, ShutdownOutcome::Completed);

    // Without a signal starting the shutdown, the second signal ends the wait at once.
    let manager = TaskManager::new();
    let stuck = manager.spawn(std::future::pending::<()>());
    let mut witness = pin!(wait_for_shutdown_signal());
    poll_pending(witness.as_mut()).await;

    manager.cancel();
    let mut shutdown = pin!(manager.shutdown_on_signal(Duration::from_secs(60)));
    poll_pending(shutdown.as_mut()).await;
    send_signal("-TERM");
    assert_eq!(
        tokio::time::timeout(COMPLETION_TIMEOUT, witness)
            .await
            .unwrap()
            .unwrap(),
        ShutdownSignal::Terminate
    );

    // The poll that sees the first signal also registers the listener for the second one.
    poll_pending(shutdown.as_mut()).await;
    send_signal("-TERM");
    let outcome = tokio::time::timeout(COMPLETION_TIMEOUT, shutdown)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(outcome, ShutdownOutcome::Forced(ShutdownSignal::Terminate));
    stuck.abort();

    // A second signal during the grace period ends the wait at once.
    let manager = TaskManager::new();
    let stuck = manager.spawn(std::future::pending::<()>());
    let mut shutdown = pin!(manager.shutdown_on_signal(Duration::from_secs(60)));
    poll_pending(shutdown.as_mut()).await;
    send_signal("-TERM");
    tokio::time::timeout(COMPLETION_TIMEOUT, async {
        while !manager.is_cancelled() {
            poll_pending(shutdown.as_mut()).await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();

    send_signal("-TERM");
    let outcome = tokio::time::timeout(COMPLETION_TIMEOUT, shutdown)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(outcome, ShutdownOutcome::Forced(ShutdownSignal::Terminate));
    stuck.abort();
}
