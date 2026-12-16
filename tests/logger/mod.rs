use std::{
    env,
    num::NonZeroUsize,
    panic,
    process,
    sync::atomic::{
        AtomicUsize,
        Ordering,
    },
    time::{
        SystemTime,
        UNIX_EPOCH,
    },
};

use anyhow::Context;
use kikiutils::logger::{
    self,
    build_logger,
    init_logger,
    options::{
        LoggerAnsiMode,
        LoggerConsoleOutputOptions,
        LoggerConsoleStream,
        LoggerFileOutputOptions,
        LoggerInitOptions,
        LoggerQueueFullPolicy,
        LoggerQueueOptions,
    },
};
use pathkit::{
    Path,
    path,
    sync_fs_ops::SyncFsOps,
};
use tracing::{
    Level,
    event,
    span,
};
use tracing_subscriber::{
    Registry,
    layer::SubscriberExt,
};

const CHILD_LOG_DIR: &str = "KIKIUTILS_TEST_CHILD_LOG_DIR";

// Keep the global subscriber, panic hook and process exits out of concurrent tests.
fn run_logger_child(test: &str, dir: &Path) -> std::io::Result<process::Output> {
    process::Command::new(env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env(CHILD_LOG_DIR, dir.as_path())
        .output()
}

#[test]
fn init_logger_writes_filtered_events_to_target_files() -> anyhow::Result<()> {
    let Some(dir) = env::var_os(CHILD_LOG_DIR) else {
        let output = run_logger_child(
            "logger::init_logger_writes_filtered_events_to_target_files",
            &unique_temp_dir(),
        )?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{output:?}");
        return Ok(());
    };

    let log_dir = path!(dir);
    let invalid = init_logger(
        LoggerInitOptions::default()
            .with_console_output(LoggerConsoleOutputOptions::default().with_filter("info,[invalid"))
            .with_file_output(LoggerFileOutputOptions::new(log_dir.clone())),
    );

    assert_eq!(
        invalid.unwrap_err().to_string(),
        "invalid console log filter: info,[invalid"
    );

    assert!(!log_dir.try_exists_sync()?);

    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        tracing::warn!(target: "panic", "previous hook");
        previous(info);
    }));

    // tokio-rs/tracing#2519 needs a probe enabled on just one output before an event enabled on both.
    let logger_guard = init_logger(
        LoggerInitOptions::default()
            .with_console_output(
                LoggerConsoleOutputOptions::default()
                    .with_ansi(LoggerAnsiMode::Always)
                    .with_filter(
                        "logger_integration::span=info,logger_integration::probe=info,logger_integration::shared=info",
                    )
                    .with_stream(LoggerConsoleStream::Stderr),
            )
            .with_file_output(
                LoggerFileOutputOptions::new(log_dir.clone())
                    .with_filter("info,logger_integration::muted=off,logger_integration::probe=off"),
            )
            .with_queue(
                LoggerQueueOptions::default()
                    .with_capacity(NonZeroUsize::new(128).context("queue capacity must be non-zero")?)
                    .with_full_policy(LoggerQueueFullPolicy::Block),
            ),
    )?;

    event!(target: "logger_integration::bad/target?", Level::INFO, "first message");
    event!(target: "logger_integration::bad/target?", Level::DEBUG, "filtered message");
    event!(target: "logger_integration::bad/target?", Level::WARN, "second message");
    event!(target: "logger_integration::muted", Level::ERROR, "muted message");
    span!(target: "logger_integration::span", Level::INFO, "req", id = 1).in_scope(|| {
        event!(target: "logger_integration::bad/target?", Level::INFO, "span message");
    });

    log::warn!(target: "logger_integration::bridged", "bridged message");
    let _ = tracing::enabled!(target: "logger_integration::probe", Level::INFO);
    event!(target: "logger_integration::shared", Level::INFO, "after enabled check");

    let _ = panic::catch_unwind(|| panic!("caught panic"));
    logger::flush()?;

    let panics = (&log_dir / "panic.log").read_to_string_sync()?;
    assert_eq!(panics.matches(" ERROR panic: panicked").count(), 1, "{panics}");
    assert!(panics.contains("caught panic"), "{panics}");
    assert!(panics.ends_with(" WARN panic: previous hook\n"), "{panics}");

    let content = (&log_dir / "logger_integration" / "bad_target_.log").read_to_string_sync()?;
    let lines = content.lines().collect::<Vec<_>>();
    assert_eq!(lines.len(), 3, "unexpected log content: {content}");
    assert!(lines.iter().all(|line| has_timestamp_prefix(line)), "{content}");
    assert!(lines[0].ends_with(" INFO logger_integration::bad/target?: first message"));
    assert!(lines[1].ends_with(" WARN logger_integration::bad/target?: second message"));
    assert!(lines[2].ends_with(" INFO req{id=1}: logger_integration::bad/target?: span message"));

    assert!(
        !content.contains('\x1b'),
        "file log must not contain ANSI escapes: {content:?}"
    );

    let bridged = (&log_dir / "logger_integration" / "bridged.log").read_to_string_sync()?;
    assert!(
        bridged.ends_with(" WARN logger_integration::bridged: bridged message\n"),
        "{bridged:?}"
    );

    let shared = (&log_dir / "logger_integration" / "shared.log").read_to_string_sync()?;
    assert!(
        shared.ends_with(" INFO logger_integration::shared: after enabled check\n"),
        "{shared:?}"
    );

    assert!(!(&log_dir / "logger_integration" / "muted.log").try_exists_sync()?);

    let second_dir = unique_temp_dir();
    let second =
        init_logger(LoggerInitOptions::default().with_file_output(LoggerFileOutputOptions::new(second_dir.clone())));

    assert_eq!(
        second.unwrap_err().to_string(),
        "failed to initialize tracing subscriber: a default subscriber is already set"
    );

    assert!(!second_dir.try_exists_sync()?);

    event!(target: "logger_integration::shutdown", Level::INFO, "before shutdown");
    assert_eq!(logger_guard.dropped_count(), 0);
    logger_guard.shutdown()?;
    assert_eq!(
        logger::flush().unwrap_err().to_string(),
        "failed to send logger flush command"
    );

    let shutdown = (&log_dir / "logger_integration" / "shutdown.log").read_to_string_sync()?;
    assert!(
        shutdown.ends_with(" INFO logger_integration::shutdown: before shutdown\n"),
        "{shutdown:?}"
    );

    log_dir.remove_dir_all_sync()?;

    Ok(())
}

#[test]
fn exit_flushes_the_global_logger_without_a_panic_hook() -> anyhow::Result<()> {
    if let Some(dir) = env::var_os(CHILD_LOG_DIR) {
        let _guard = init_logger(
            LoggerInitOptions::default()
                .without_panic_hook()
                .with_file_output(LoggerFileOutputOptions::new(path!(dir))),
        )?;

        let _ = panic::catch_unwind(|| panic!("unlogged panic"));
        event!(target: "exit", Level::INFO, "last event");
        logger::exit(23);
    }

    let log_dir = unique_temp_dir();
    let output = run_logger_child("logger::exit_flushes_the_global_logger_without_a_panic_hook", &log_dir)?;

    assert_eq!(output.status.code(), Some(23), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(" INFO exit: last event"), "{stdout:?}");
    assert!(!stdout.contains('\x1b'), "{stdout:?}");
    assert!(!(&log_dir / "panic.log").try_exists_sync()?);
    let content = (&log_dir / "exit.log").read_to_string_sync()?;
    log_dir.remove_dir_all_sync()?;
    assert!(content.ends_with(" INFO exit: last event\n"), "{content:?}");
    Ok(())
}

#[test]
fn relative_file_dir_stays_put_when_the_working_directory_changes() -> anyhow::Result<()> {
    let Some(dir) = env::var_os(CHILD_LOG_DIR) else {
        let log_dir = unique_temp_dir();
        let output = run_logger_child(
            "logger::relative_file_dir_stays_put_when_the_working_directory_changes",
            &log_dir,
        )?;

        log_dir.remove_dir_all_sync()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{output:?}");
        return Ok(());
    };

    let root = path!(dir).absolute()?;
    let (start, moved) = (&root / "start", &root / "moved");
    start.create_dir_all_sync()?;
    moved.create_dir_all_sync()?;
    env::set_current_dir(start.as_path())?;
    let (layer, guard) = build_logger(
        LoggerInitOptions::default()
            .without_console_output()
            .with_file_output(LoggerFileOutputOptions::new("logs")),
    )?;

    env::set_current_dir(moved.as_path())?;
    tracing::subscriber::with_default(Registry::default().with(layer), || {
        event!(target: "later", Level::INFO, "after chdir");
    });

    guard.shutdown()?;
    let content = (&start / "logs" / "later.log").read_to_string_sync()?;
    assert!(content.ends_with(" INFO later: after chdir\n"), "{content:?}");
    assert!(!(&moved / "logs").try_exists_sync()?);
    Ok(())
}

#[test]
fn build_logger_rejects_oversized_queue_without_side_effects() -> anyhow::Result<()> {
    let log_dir = unique_temp_dir();
    let capacity = NonZeroUsize::new(LoggerQueueOptions::MAX_CAPACITY + 1).context("capacity must be non-zero")?;
    let result = build_logger::<Registry>(
        LoggerInitOptions::default()
            .with_file_output(LoggerFileOutputOptions::new(log_dir.clone()))
            .with_queue(LoggerQueueOptions::default().with_capacity(capacity)),
    );

    let error = result.err().context("oversized queue was accepted")?;
    assert_eq!(
        error.to_string(),
        format!(
            "logger queue capacity {capacity} exceeds the maximum of {}",
            LoggerQueueOptions::MAX_CAPACITY
        )
    );

    assert!(!log_dir.try_exists_sync()?);

    Ok(())
}

#[test]
fn dropping_guard_flushes_and_later_events_do_not_block() -> anyhow::Result<()> {
    let log_dir = unique_temp_dir();
    let (layer, logger_guard) = build_logger(
        LoggerInitOptions::default()
            .without_console_output()
            .with_file_output(LoggerFileOutputOptions::new(log_dir.clone()).with_max_targets(1))
            .with_queue(
                LoggerQueueOptions::default()
                    .with_capacity(NonZeroUsize::MIN)
                    .with_full_policy(LoggerQueueFullPolicy::Block),
            ),
    )?;

    let subscriber = Registry::default().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        event!(target: "scoped::drop", Level::INFO, "before drop");
        event!(target: "::scoped::drop::", Level::INFO, "overflow alias");
        event!(target: "scoped::drop", Level::INFO, "admitted again");
        drop(logger_guard);
        // The worker is gone, so a blocking queue must fail fast instead of waiting forever.
        event!(target: "scoped::drop", Level::INFO, "after drop");
        event!(target: "scoped::drop", Level::INFO, "after drop again");
    });

    let content = (&log_dir / "scoped" / "drop.log").read_to_string_sync()?;
    let fallback = (&log_dir / "_fallback.log").read_to_string_sync()?;
    log_dir.remove_dir_all_sync()?;
    assert!(content.contains(" INFO scoped::drop: before drop\n"), "{content:?}");
    assert!(content.ends_with(" INFO scoped::drop: admitted again\n"), "{content:?}");
    assert_eq!(content.lines().count(), 2, "{content:?}");
    assert!(
        fallback.ends_with(" INFO ::scoped::drop::: overflow alias\n"),
        "{fallback:?}"
    );

    assert_eq!(fallback.lines().count(), 1, "{fallback:?}");

    Ok(())
}

#[test]
fn failed_opens_and_aliases_count_toward_the_file_target_limit() -> anyhow::Result<()> {
    for (limit, fallback, one) in [
        (0, &["blocked", "retry", "first", "alias", "last"][..], &[][..]),
        (2, &["blocked", "retry", "alias", "last"][..], &["first"][..]),
        (3, &["blocked", "retry", "last"][..], &["first", "alias"][..]),
    ] {
        let log_dir = unique_temp_dir();
        let blocked = &log_dir / "blocked.log";
        blocked.create_dir_all_sync()?;
        let (layer, guard) = build_logger(
            LoggerInitOptions::default()
                .without_console_output()
                .with_file_output(LoggerFileOutputOptions::new(log_dir.clone()).with_max_targets(limit)),
        )?;

        tracing::subscriber::with_default(Registry::default().with(layer), || -> anyhow::Result<()> {
            event!(target: "blocked", Level::INFO, "blocked");
            guard.flush()?;
            blocked.remove_dir_all_sync()?;
            event!(target: "blocked", Level::INFO, "retry");
            event!(target: "one", Level::INFO, "first");
            event!(target: "::one::", Level::INFO, "alias");
            event!(target: "two", Level::INFO, "last");
            Ok(())
        })?;

        guard.shutdown()?;

        for (name, expected) in [
            ("_fallback.log", fallback),
            ("one.log", one),
            ("blocked.log", &[]),
            ("two.log", &[]),
        ] {
            let file = &log_dir / name;
            if expected.is_empty() {
                assert!(!file.try_exists_sync()?, "{name}, limit {limit}");
            } else {
                let content = file.read_to_string_sync()?;
                let messages: Vec<_> = content.lines().map(|line| line.rsplit_once(": ").unwrap().1).collect();
                assert_eq!(messages, expected, "{name}, limit {limit}");
            }
        }

        log_dir.remove_dir_all_sync()?;
    }

    Ok(())
}

#[cfg(all(feature = "signal", feature = "task"))]
#[tokio::test]
async fn incomplete_shutdown_flushes_warning_before_exit() -> anyhow::Result<()> {
    use std::{
        future::pending,
        time::Duration,
    };

    use kikiutils::task::manager::TaskManager;

    if let Some(dir) = env::var_os(CHILD_LOG_DIR) {
        let guard = init_logger(
            LoggerInitOptions::default()
                .without_console_output()
                .with_file_output(LoggerFileOutputOptions::new(path!(dir))),
        )?;

        let manager = TaskManager::new();
        manager.cancel();
        manager.shutdown_on_signal_or_exit(Duration::ZERO, &guard).await?;
        event!(target: "shutdown", Level::INFO, "empty manager completed");
        manager.spawn(pending::<()>());
        manager.shutdown_on_signal_or_exit(Duration::ZERO, &guard).await?;
        anyhow::bail!("timed-out shutdown returned");
    }

    let log_dir = unique_temp_dir();
    let output = run_logger_child("logger::incomplete_shutdown_flushes_warning_before_exit", &log_dir)?;
    assert_eq!(output.status.code(), Some(130), "{output:?}");

    let completed = (&log_dir / "shutdown.log").read_to_string_sync()?;
    let warning = (&log_dir / "kikiutils/task/manager.log").read_to_string_sync()?;
    log_dir.remove_dir_all_sync()?;
    assert!(
        completed.ends_with(" INFO shutdown: empty manager completed\n"),
        "{completed}"
    );

    assert!(
        warning.ends_with(" WARN kikiutils::task::manager: shutdown did not complete outcome=TimedOut\n"),
        "{warning}"
    );

    Ok(())
}

fn has_timestamp_prefix(line: &str) -> bool {
    let pattern = b"0000-00-00 00:00:00.000000";
    line.len() > pattern.len()
        && line.bytes().zip(pattern).all(|(byte, expected)| {
            if *expected == b'0' {
                byte.is_ascii_digit()
            } else {
                byte == *expected
            }
        })
}

fn unique_temp_dir() -> Path {
    // Tests run in parallel and the clock can be coarse (100 ns on Windows), so the time alone may repeat.
    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or_default(|duration| duration.as_nanos());

    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    path!(env::temp_dir()) / format!("kikiutils-logger-integration-{}-{nanos}-{count}", process::id())
}
