use std::{
    fmt::Write as _,
    iter,
    sync::{
        Arc,
        atomic::{
            AtomicU64,
            Ordering,
        },
    },
    thread,
};

use anyhow::{
    Context,
    anyhow,
};
use tracing::{
    Dispatch,
    dispatcher,
};
use tracing_subscriber::fmt::{
    format::Writer,
    time::FormatTime,
};

use super::{
    options::LoggerQueueOptions,
    queue::{
        LoggerCommand,
        QueueMakeWriter,
    },
    sink::{
        DROPPED_NOTICE_TARGET,
        LogSink,
    },
    timer::LoggerTimer,
};

/// Commands handled before a forced flush, so a queue that never empties still reaches the sinks.
const MAX_BATCH_COMMANDS: usize = 1024;

#[derive(Debug)]
pub(super) struct LoggerWorkerGuard {
    dropped: Arc<AtomicU64>,
    handle: Option<thread::JoinHandle<()>>,
    sender: std::sync::mpsc::SyncSender<LoggerCommand>,
}

impl LoggerWorkerGuard {
    pub(super) fn dropped_count(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub(super) fn flush(&self) -> anyhow::Result<()> {
        flush_worker(&self.sender)
    }

    pub(super) fn sender(&self) -> &std::sync::mpsc::SyncSender<LoggerCommand> {
        &self.sender
    }

    pub(super) fn shutdown(&mut self) -> anyhow::Result<()> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };

        // A failed send means the worker already exited; joining still reports a panic.
        let _ = self.sender.send(LoggerCommand::Shutdown);
        handle.join().map_err(|_| anyhow!("logger worker thread panicked"))
    }
}

struct DroppedNotifier<'a> {
    dropped: &'a AtomicU64,
    line: String,
    reported: u64,
    timer: LoggerTimer,
}

impl DroppedNotifier<'_> {
    fn report_and_flush(&mut self, sink: &mut impl LogSink) {
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > self.reported {
            self.write_notice(sink, dropped);
        }

        sink.flush();
    }

    fn write_notice(&mut self, sink: &mut impl LogSink, dropped: u64) {
        if self.timer.format_time(&mut Writer::new(&mut self.line)).is_err() {
            self.line.clear();
        }

        let count = dropped - self.reported;
        let _ = writeln!(
            self.line,
            "  WARN {DROPPED_NOTICE_TARGET}: dropped {count} log events because the queue was full"
        );

        sink.write_notice(self.line.as_bytes());
        self.line.clear();
        self.reported = dropped;
    }
}

pub(super) fn spawn_worker(
    name: &str,
    mut sink: impl LogSink,
    options: LoggerQueueOptions,
    timer: LoggerTimer,
) -> anyhow::Result<(QueueMakeWriter, LoggerWorkerGuard)> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(options.capacity.get());
    let dropped = Arc::new(AtomicU64::new(0));
    let worker_dropped = Arc::clone(&dropped);
    let handle = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            // An event emitted here, such as by a panic hook, could block on this worker's own full queue.
            let _no_logging = dispatcher::set_default(&Dispatch::none());
            run_worker(&receiver, &mut sink, &worker_dropped, timer);
        })
        .with_context(|| format!("failed to spawn {name} worker"))?;

    Ok((
        QueueMakeWriter::new(sender.clone(), options.full_policy, Arc::clone(&dropped)),
        LoggerWorkerGuard {
            dropped,
            handle: Some(handle),
            sender,
        },
    ))
}

pub(super) fn flush_worker(sender: &std::sync::mpsc::SyncSender<LoggerCommand>) -> anyhow::Result<()> {
    let (ack_sender, ack_receiver) = std::sync::mpsc::sync_channel(0);
    sender
        .send(LoggerCommand::Flush(ack_sender))
        .context("failed to send logger flush command")?;

    ack_receiver
        .recv()
        .context("failed to receive logger flush acknowledgement")
}

fn run_worker(
    receiver: &std::sync::mpsc::Receiver<LoggerCommand>,
    sink: &mut impl LogSink,
    dropped: &AtomicU64,
    timer: LoggerTimer,
) {
    let mut dropped_notifier = DroppedNotifier {
        dropped,
        line: String::new(),
        reported: 0,
        timer,
    };

    while let Ok(command) = receiver.recv() {
        let mut unflushed = false;
        for command in iter::once(command).chain(receiver.try_iter()).take(MAX_BATCH_COMMANDS) {
            match command {
                LoggerCommand::Flush(ack_sender) => {
                    dropped_notifier.report_and_flush(sink);
                    unflushed = false;
                    let _ = ack_sender.send(());
                },
                LoggerCommand::Shutdown => {
                    dropped_notifier.report_and_flush(sink);
                    return;
                },
                LoggerCommand::Write(bytes) => {
                    sink.write_event(&bytes);
                    unflushed = true;
                },
            }
        }

        if unflushed {
            dropped_notifier.report_and_flush(sink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::options::LoggerTimestampOptions,
        *,
    };

    struct RecordingSink(Vec<Option<String>>);

    impl LogSink for RecordingSink {
        fn flush(&mut self) {
            self.0.push(None);
        }

        fn write_event(&mut self, event: &[u8]) {
            self.0.push(Some(String::from_utf8_lossy(event).into_owned()));
        }
    }

    fn run(receiver: &std::sync::mpsc::Receiver<LoggerCommand>, dropped: u64) -> Vec<Option<String>> {
        let mut sink = RecordingSink(Vec::new());
        run_worker(
            receiver,
            &mut sink,
            &AtomicU64::new(dropped),
            LoggerTimer::new(LoggerTimestampOptions::default()),
        );

        sink.0
    }

    #[test]
    fn worker_reports_newly_dropped_events_once() -> anyhow::Result<()> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let (ack_sender, ack_receiver) = std::sync::mpsc::sync_channel(4);
        sender.send(LoggerCommand::Flush(ack_sender.clone()))?;
        sender.send(LoggerCommand::Flush(ack_sender.clone()))?;
        drop(ack_sender);
        sender.send(LoggerCommand::Shutdown)?;

        let entries = run(&receiver, 3);

        assert_eq!(ack_receiver.try_iter().count(), 2);
        assert_eq!(entries.len(), 4, "{entries:?}");
        assert!(
            entries[0]
                .as_deref()
                .is_some_and(|line| line
                    .ends_with("  WARN kikiutils::logger: dropped 3 log events because the queue was full\n")),
            "{entries:?}"
        );

        assert!(entries[1..].iter().all(Option::is_none), "{entries:?}");

        Ok(())
    }

    #[test]
    fn worker_flushes_a_batch_that_reaches_the_command_limit() -> anyhow::Result<()> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(MAX_BATCH_COMMANDS + 2);
        for _ in 0..=MAX_BATCH_COMMANDS {
            sender.send(LoggerCommand::Write(b"event\n".to_vec()))?;
        }

        sender.send(LoggerCommand::Shutdown)?;

        let entries = run(&receiver, 0);

        assert_eq!(entries.iter().position(Option::is_none), Some(MAX_BATCH_COMMANDS));
        assert_eq!(entries.len(), MAX_BATCH_COMMANDS + 3);

        Ok(())
    }
}
