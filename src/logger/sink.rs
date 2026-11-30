use std::{
    collections::hash_map::Entry,
    fs::{
        File,
        OpenOptions,
    },
    io,
    io::{
        BufWriter,
        Write,
    },
};

use foldhash::HashMap;
use pathkit::{
    Path,
    sync_fs_ops::SyncFsOps,
};
use tracing_subscriber::fmt::writer::EitherWriter;

use super::options::LoggerConsoleStream;

/// One buffer serves every console event, so it is sized for full batches: compared with std's 8 KiB default
/// it cuts write syscalls about eightfold and is faster for long lines.
const CONSOLE_BUFFER_CAPACITY: usize = 64 * 1024;
const DEFAULT_LOG_KEY: &str = "_default";
pub(super) const DROPPED_NOTICE_TARGET: &str = "kikiutils::logger";
const FALLBACK_FILE_INDEX: usize = 0;
const FALLBACK_LOG_KEY: &str = "_fallback";
pub(super) const TARGET_SEPARATOR: u8 = 0;

pub(super) trait LogSink: Send + 'static {
    fn flush(&mut self);

    fn write_event(&mut self, event: &[u8]);

    fn write_notice(&mut self, line: &[u8]) {
        self.write_event(line);
    }
}

pub(super) struct ConsoleSink {
    writer: BufWriter<EitherWriter<io::Stdout, io::Stderr>>,
}

impl LogSink for ConsoleSink {
    fn flush(&mut self) {
        let _ = self.writer.flush();
    }

    fn write_event(&mut self, event: &[u8]) {
        let _ = self.writer.write_all(event);
    }
}

impl ConsoleSink {
    pub(super) fn new(stream: LoggerConsoleStream) -> Self {
        let writer = match stream {
            LoggerConsoleStream::Stdout => EitherWriter::A(io::stdout()),
            LoggerConsoleStream::Stderr => EitherWriter::B(io::stderr()),
        };

        Self {
            writer: BufWriter::with_capacity(CONSOLE_BUFFER_CAPACITY, writer),
        }
    }
}

pub(super) struct FileSink {
    base_dir: Path,
    files: Vec<BufWriter<File>>,
    path_indexes: HashMap<Path, usize>,
    target_indexes: HashMap<Box<[u8]>, usize>,
}

impl LogSink for FileSink {
    fn flush(&mut self) {
        for file in &mut self.files {
            let _ = file.flush();
        }
    }

    fn write_event(&mut self, event: &[u8]) {
        let separator = memchr::memchr(TARGET_SEPARATOR, event);
        debug_assert!(
            separator.is_some(),
            "file events must be prefixed by TargetPrefixedFormat"
        );

        match separator {
            Some(separator) => self.write_line(&event[..separator], &event[separator + 1..]),
            None => self.write_line(b"", event),
        }
    }

    fn write_notice(&mut self, line: &[u8]) {
        self.write_line(DROPPED_NOTICE_TARGET.as_bytes(), line);
    }
}

impl FileSink {
    pub(super) fn new(base_dir: Path) -> anyhow::Result<Self> {
        base_dir.create_dir_all_sync()?;
        let fallback_key = Path::from(FALLBACK_LOG_KEY);
        let fallback = open_file(&base_dir, &fallback_key)?;

        Ok(Self {
            base_dir,
            files: vec![fallback],
            // A target named `_fallback` must share the fallback handle.
            path_indexes: [(fallback_key, FALLBACK_FILE_INDEX)].into_iter().collect(),
            target_indexes: HashMap::default(),
        })
    }

    fn write_line(&mut self, target: &[u8], line: &[u8]) {
        let index = match self.target_indexes.get(target) {
            Some(&index) => index,
            None => self.resolve_target(target),
        };

        let _ = self.files[index].write_all(line);
    }

    /// Open failures are cached as the fallback file.
    fn resolve_target(&mut self, target: &[u8]) -> usize {
        let path = target_key(&String::from_utf8_lossy(target));
        let index = match self.path_indexes.entry(path) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => match open_file(&self.base_dir, entry.key()) {
                Ok(file) => {
                    let index = self.files.len();
                    self.files.push(file);
                    *entry.insert(index)
                },
                Err(_) => FALLBACK_FILE_INDEX,
            },
        };

        self.target_indexes.insert(target.into(), index);
        index
    }
}

fn open_file(base_dir: &Path, key: &Path) -> io::Result<BufWriter<File>> {
    let path = base_dir / key.with_added_extension("log");
    path.create_parent_dir_all_sync()?;
    path.open_with_options_sync(OpenOptions::new().create(true).append(true))
        .map(BufWriter::new)
}

fn target_key(target: &str) -> Path {
    let mut key = String::new();
    for segment in target.split("::") {
        let segment = segment.trim_matches('.');
        if segment.is_empty() {
            continue;
        }

        if !key.is_empty() {
            key.push('/');
        }

        key.extend(segment.chars().map(|value| {
            if value.is_ascii_alphanumeric() || matches!(value, '-' | '_' | '.') {
                value
            } else {
                '_'
            }
        }));
    }

    if key.is_empty() {
        key.push_str(DEFAULT_LOG_KEY);
    }

    Path::from(key)
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        time::{
            SystemTime,
            UNIX_EPOCH,
        },
    };

    use pathkit::path;

    use super::*;

    #[test]
    fn file_sink_routes_events_by_target() -> anyhow::Result<()> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let base_dir = path!(env::temp_dir()) / format!("kikiutils-logger-file-sink-{nanos}");
        let mut sink = FileSink::new(base_dir.clone())?;

        sink.write_event(b"x\0first\n");
        // `x.log` is a file, so `x.log/y.log` cannot be created under it.
        sink.write_event(b"x.log::y\0second\n");
        // Maps to the same key as `x`, so it must append through the same handle in order.
        sink.write_event(b"::x::\0third\n");
        sink.write_notice(b"notice\n");
        sink.flush();

        let routed = (&base_dir / "x.log").read_to_string_sync()?;
        let fallback = (&base_dir / "_fallback.log").read_to_string_sync()?;
        let notice = (&base_dir / "kikiutils" / "logger.log").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(routed, "first\nthird\n");
        assert_eq!(fallback, "second\n");
        assert_eq!(notice, "notice\n");

        Ok(())
    }

    #[test]
    fn target_key_sanitizes_and_preserves_module_hierarchy() {
        assert_eq!(target_key("app::endpoint::status"), path!("app/endpoint/status"));
        assert_eq!(target_key("../bad::target?"), path!("_bad/target_"));
        // Windows separators and drive prefixes must not escape the segment either.
        assert_eq!(target_key("..\\x::C:"), path!("_x/C_"));
        assert_eq!(target_key("...::"), path!("_default"));
        assert_eq!(target_key(""), path!("_default"));
        assert_eq!(target_key("日誌::é"), path!("__/_"));
    }
}
