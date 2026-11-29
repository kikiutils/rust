use std::{
    fmt::Write as _,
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
        let (ack_sender, ack_receiver) = std::sync::mpsc::sync_channel(0);
        self.sender
            .send(LoggerCommand::Flush(ack_sender))
            .context("failed to send logger flush command")?;

        ack_receiver
            .recv()
            .context("failed to receive logger flush acknowledgement")
    }

    #[expect(
        clippy::let_underscore_must_use,
        clippy::map_err_ignore,
        reason = "A failed send means the worker already exited, and the panic hook has already reported the panic payload."
    )]
    pub(super) fn shutdown(&mut self) -> anyhow::Result<()> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };

        let _ = self.sender.send(LoggerCommand::Shutdown);
        handle.join().map_err(|_| anyhow!("logger worker thread panicked"))
    }
}

struct DroppedNotifier {
    dropped: Arc<AtomicU64>,
    reported: u64,
    timer: LoggerTimer,
}

impl DroppedNotifier {
    fn report_and_flush(&mut self, sink: &mut impl LogSink) {
        let dropped = self.dropped.load(Ordering::Relaxed);
        if dropped > self.reported {
            self.write_notice(sink, dropped);
        }

        sink.flush();
    }

    fn write_notice(&mut self, sink: &mut impl LogSink, dropped: u64) {
        let mut line = String::new();
        if self.timer.format_time(&mut Writer::new(&mut line)).is_err() {
            line.clear();
        }

        let count = dropped - self.reported;
        #[expect(clippy::let_underscore_must_use, reason = "Writing to a `String` cannot fail.")]
        let _ = writeln!(
            line,
            "  WARN {DROPPED_NOTICE_TARGET}: dropped {count} log events because the queue was full"
        );

        sink.write_notice(line.as_bytes());
        self.reported = dropped;
    }
}

pub(super) fn spawn_worker(
    name: &str,
    sink: impl LogSink,
    options: LoggerQueueOptions,
    timer: LoggerTimer,
) -> anyhow::Result<(QueueMakeWriter, LoggerWorkerGuard)> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(options.capacity.get());
    let dropped = Arc::new(AtomicU64::new(0));
    let worker_dropped = Arc::clone(&dropped);
    let handle = thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            run_worker(
                &receiver,
                sink,
                DroppedNotifier {
                    dropped: worker_dropped,
                    reported: 0,
                    timer,
                },
            );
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

/// Drains queued commands before flushing, so bursts are written in batches while an idle queue still
/// flushes each line immediately.
fn run_worker(
    receiver: &std::sync::mpsc::Receiver<LoggerCommand>,
    mut sink: impl LogSink,
    mut dropped_notifier: DroppedNotifier,
) {
    while let Ok(command) = receiver.recv() {
        let mut next_command = Some(command);
        let mut handled = 0;
        let mut unflushed = false;
        while let Some(command) = next_command.take() {
            match command {
                LoggerCommand::Flush(ack_sender) => {
                    dropped_notifier.report_and_flush(&mut sink);
                    unflushed = false;
                    #[expect(
                        clippy::let_underscore_must_use,
                        reason = "The flush requester may have stopped waiting for the acknowledgement."
                    )]
                    let _ = ack_sender.send(());
                },
                LoggerCommand::Shutdown => {
                    dropped_notifier.report_and_flush(&mut sink);
                    return;
                },
                LoggerCommand::Write(bytes) => {
                    sink.write_event(&bytes);
                    unflushed = true;
                },
            }

            handled += 1;
            if handled < MAX_BATCH_COMMANDS {
                next_command = receiver.try_recv().ok();
            }
        }

        if unflushed {
            dropped_notifier.report_and_flush(&mut sink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::options::LoggerTimestampOptions,
        *,
    };

    /// Records each event, and each flush as `None`.
    struct RecordingSink(Arc<std::sync::Mutex<Vec<Option<String>>>>);

    impl LogSink for RecordingSink {
        fn flush(&mut self) {
            if let Ok(mut entries) = self.0.lock() {
                entries.push(None);
            }
        }

        fn write_event(&mut self, event: &[u8]) {
            if let Ok(mut entries) = self.0.lock() {
                entries.push(Some(String::from_utf8_lossy(event).into_owned()));
            }
        }
    }

    fn run(receiver: &std::sync::mpsc::Receiver<LoggerCommand>, dropped: u64) -> anyhow::Result<Vec<Option<String>>> {
        let entries = Arc::new(std::sync::Mutex::new(Vec::new()));
        run_worker(
            receiver,
            RecordingSink(Arc::clone(&entries)),
            DroppedNotifier {
                dropped: Arc::new(AtomicU64::new(dropped)),
                reported: 0,
                timer: LoggerTimer::new(LoggerTimestampOptions::default()),
            },
        );

        let entries = entries
            .lock()
            .map_err(|error| anyhow!("recording sink lock poisoned: {error}"))?;

        Ok(entries.clone())
    }

    #[test]
    fn worker_reports_newly_dropped_events_once() -> anyhow::Result<()> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        let (ack_sender, ack_receiver) = std::sync::mpsc::sync_channel(4);
        sender.send(LoggerCommand::Flush(ack_sender.clone()))?;
        sender.send(LoggerCommand::Flush(ack_sender.clone()))?;
        drop(ack_sender);
        sender.send(LoggerCommand::Shutdown)?;

        let entries = run(&receiver, 3)?;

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

        let entries = run(&receiver, 0)?;

        assert_eq!(entries.iter().position(Option::is_none), Some(MAX_BATCH_COMMANDS));
        assert_eq!(entries.len(), MAX_BATCH_COMMANDS + 3);

        Ok(())
    }
}
