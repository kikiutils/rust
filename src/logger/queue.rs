use std::{
    io,
    io::Write,
    mem,
    sync::{
        Arc,
        atomic::{
            AtomicU64,
            Ordering,
        },
    },
};

use tracing_subscriber::fmt::MakeWriter;

use super::options::LoggerQueueFullPolicy;

#[derive(Debug)]
pub(super) enum LoggerCommand {
    Flush(std::sync::mpsc::SyncSender<()>),
    Shutdown,
    Write(Vec<u8>),
}

#[derive(Debug)]
pub(super) struct QueueMakeWriter {
    dropped: Arc<AtomicU64>,
    full_policy: LoggerQueueFullPolicy,
    sender: std::sync::mpsc::SyncSender<LoggerCommand>,
}

impl<'a> MakeWriter<'a> for QueueMakeWriter {
    type Writer = QueueWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        QueueWriter {
            bytes: Vec::new(),
            queue: self,
        }
    }
}

impl QueueMakeWriter {
    pub(super) fn new(
        sender: std::sync::mpsc::SyncSender<LoggerCommand>,
        full_policy: LoggerQueueFullPolicy,
        dropped: Arc<AtomicU64>,
    ) -> Self {
        Self {
            dropped,
            full_policy,
            sender,
        }
    }

    fn enqueue_event(&self, bytes: Vec<u8>) {
        let command = LoggerCommand::Write(bytes);
        let sent = match self.full_policy {
            LoggerQueueFullPolicy::Block => self.sender.send(command).is_ok(),
            LoggerQueueFullPolicy::DropNewest => self.sender.try_send(command).is_ok(),
        };

        if !sent {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Dropping a nonempty writer submits its writes together as one queue entry.
#[derive(Debug)]
#[must_use]
pub(super) struct QueueWriter<'a> {
    bytes: Vec<u8>,
    queue: &'a QueueMakeWriter,
}

impl Drop for QueueWriter<'_> {
    fn drop(&mut self) {
        if !self.bytes.is_empty() {
            self.queue.enqueue_event(mem::take(&mut self.bytes));
        }
    }
}

impl Write for QueueWriter<'_> {
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }
}

#[cfg(test)]
mod tests {
    use anyhow::bail;

    use super::*;

    #[test]
    fn drop_newest_counts_dropped_events_without_blocking() -> anyhow::Result<()> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let dropped = Arc::new(AtomicU64::new(0));
        let queue = QueueMakeWriter::new(sender, LoggerQueueFullPolicy::DropNewest, Arc::clone(&dropped));

        let mut first = queue.make_writer();
        first.write_all(b"first")?;
        first.flush()?;
        std::assert_matches!(receiver.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));
        first.write_all(b"\n")?;
        drop(first);
        queue.make_writer().write_all(b"second\n")?;
        drop(queue.make_writer());

        assert_eq!(dropped.load(Ordering::Relaxed), 1);
        let LoggerCommand::Write(bytes) = receiver.try_recv()? else {
            bail!("expected a write command");
        };

        assert_eq!(bytes, b"first\n");
        std::assert_matches!(receiver.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty));

        drop(receiver);
        queue.make_writer().write_all(b"after disconnect\n")?;
        assert_eq!(dropped.load(Ordering::Relaxed), 2);

        Ok(())
    }
}
