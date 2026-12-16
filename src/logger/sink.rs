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
    mem,
};

use foldhash::HashMap;
use pathkit::{
    Path,
    sync_fs_ops::SyncFsOps,
};
use tracing_subscriber::fmt::writer::{
    EitherWriter,
    OptionalWriter,
};

use super::options::LoggerConsoleStream;

// A full console batch shares this buffer to reduce write syscalls for long lines.
const CONSOLE_BUFFER_CAPACITY: usize = 64 * 1024;
// Small file sets keep their buffers across batches to avoid recycling them on every flush.
const DIRECT_FLUSH_LIMIT: usize = 32;
pub(super) const DROPPED_NOTICE_TARGET: &str = "kikiutils::logger";
const FALLBACK_FILE_INDEX: usize = 0;
const FALLBACK_FILE: &str = "_fallback.log";
pub(super) const TARGET_SEPARATOR: u8 = 0;

pub(super) trait LogSink: Send + 'static {
    fn flush(&mut self);

    fn write_event(&mut self, event: &[u8]);

    fn write_notice(&mut self, line: &[u8]) {
        self.write_event(line);
    }
}

impl LogSink for BufWriter<EitherWriter<io::Stdout, io::Stderr>> {
    fn flush(&mut self) {
        let _ = Write::flush(self);
    }

    fn write_event(&mut self, event: &[u8]) {
        let _ = self.write_all(event);
    }
}

pub(super) fn console_sink(stream: LoggerConsoleStream) -> impl LogSink {
    let writer = match stream {
        LoggerConsoleStream::Stdout => EitherWriter::A(io::stdout()),
        LoggerConsoleStream::Stderr => EitherWriter::B(io::stderr()),
    };

    BufWriter::with_capacity(CONSOLE_BUFFER_CAPACITY, writer)
}

// A zero-capacity writer keeps its file open between batches. A pooled buffer has no file attached.
type FileWriter = BufWriter<OptionalWriter<File>>;

// Both buffers are empty. Keep the open file at its index while exchanging only its buffer.
fn replace_buffer(file: &mut FileWriter, mut replacement: FileWriter) -> FileWriter {
    mem::swap(file.get_mut(), replacement.get_mut());
    mem::replace(file, replacement)
}

pub(super) struct FileSink {
    base_dir: Path,
    // A small flush keeps these buffers attached. They must still be visited when the file set grows.
    buffered_files: Vec<usize>,
    files: Vec<FileWriter>,
    max_targets: usize,
    path_indexes: HashMap<Box<str>, usize>,
    spare_buffers: Vec<FileWriter>,
    target_indexes: HashMap<Box<[u8]>, usize>,
}

impl LogSink for FileSink {
    fn flush(&mut self) {
        // File::flush is a no-op on Unix and Windows. Flush buffered files in open order for
        // aliased paths, and keep failed writes pending even if that target receives no more events.
        if cfg!(any(unix, windows)) && self.files.len() > DIRECT_FLUSH_LIMIT {
            self.buffered_files.sort_unstable();
            self.buffered_files.retain(|&index| {
                let file = &mut self.files[index];
                if file.flush().is_err() {
                    return true;
                }

                self.spare_buffers.push(replace_buffer(
                    file,
                    BufWriter::with_capacity(0, OptionalWriter::none()),
                ));

                false
            });
        } else {
            for file in &mut self.files {
                let _ = file.flush();
            }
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
    pub(super) fn new(base_dir: &Path, max_targets: Option<usize>) -> anyhow::Result<Self> {
        // Targets open lazily, so a later working-directory change must not move them. An empty
        // path, which `absolute` rejects, logs into the working directory as it did before.
        let base_dir = if base_dir.as_os_str().is_empty() {
            Path::new(std::env::current_dir()?)
        } else {
            base_dir.absolute()?
        };

        base_dir.create_dir_all_sync()?;
        let fallback = open_file(&base_dir, FALLBACK_FILE)?;

        Ok(Self {
            base_dir,
            buffered_files: Vec::new(),
            files: vec![fallback],
            max_targets: max_targets.unwrap_or(usize::MAX),
            // A target named `_fallback` must share the fallback handle.
            path_indexes: [(FALLBACK_FILE.into(), FALLBACK_FILE_INDEX)].into_iter().collect(),
            spare_buffers: Vec::new(),
            target_indexes: HashMap::default(),
        })
    }

    fn write_line(&mut self, target: &[u8], line: &[u8]) {
        let index = match self.target_indexes.get(target) {
            Some(&index) => index,
            None => self.resolve_target(target),
        };

        let file = &mut self.files[index];
        if file.capacity() == 0 {
            let buffer = self
                .spare_buffers
                .pop()
                .unwrap_or_else(|| BufWriter::new(OptionalWriter::none()));

            drop(replace_buffer(file, buffer));
            if cfg!(any(unix, windows)) {
                self.buffered_files.push(index);
            }
        }

        let _ = file.write_all(line);
    }

    fn resolve_target(&mut self, target: &[u8]) -> usize {
        if self.target_indexes.len() == self.max_targets {
            return FALLBACK_FILE_INDEX;
        }

        let path = target_filename(&String::from_utf8_lossy(target));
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

fn open_file(base_dir: &Path, name: &str) -> io::Result<FileWriter> {
    let path = base_dir / name;
    path.create_parent_dir_all_sync()?;
    path.open_with_options_sync(OpenOptions::new().create(true).append(true))
        .map(|file| BufWriter::with_capacity(0, OptionalWriter::some(file)))
}

fn target_filename(target: &str) -> Box<str> {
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
        return "_default.log".into();
    }

    key.push_str(".log");
    key.into_boxed_str()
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
        let mut sink = FileSink::new(&base_dir, None)?;

        sink.write_event(b"x\0first\n");
        // `x.log` is a file, so `x.log/y.log` cannot be created under it.
        sink.write_event(b"x.log::y\0second\n");
        // Maps to the same key as `x`, so it must append through the same handle in order.
        sink.write_event(b"::x::\0third\n");
        sink.flush();
        for target in 0..40 {
            sink.write_event(format!("target{target}\0warm\n").as_bytes());
        }

        sink.write_notice(b"notice\n");
        sink.flush();

        sink.write_event(b"new\0fourth\n");
        sink.write_event(b"x\0fifth\0tail\n");
        sink.flush();

        let new_target = (&base_dir / "new.log").read_to_string_sync()?;
        let routed = (&base_dir / "x.log").read_to_string_sync()?;
        let fallback = (&base_dir / "_fallback.log").read_to_string_sync()?;
        let notice = (&base_dir / "kikiutils" / "logger.log").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(new_target, "fourth\n");
        assert_eq!(routed, "first\nthird\nfifth\0tail\n");
        assert_eq!(fallback, "second\n");
        assert_eq!(notice, "notice\n");

        Ok(())
    }

    #[test]
    fn target_filename_sanitizes_and_preserves_module_hierarchy() {
        for (target, name) in [
            ("app::endpoint::status", "app/endpoint/status.log"),
            ("..app-v1.2..::::api_2", "app-v1.2/api_2.log"),
            ("../bad::target?", "_bad/target_.log"),
            // Windows separators and drive prefixes must stay inside the segment.
            ("..\\x::C:", "_x/C_.log"),
            ("...::", "_default.log"),
            ("", "_default.log"),
            ("日誌::é", "__/_.log"),
        ] {
            assert_eq!(&*target_filename(target), name);
        }
    }
}
