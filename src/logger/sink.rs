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
    num::NonZeroU64,
};

use foldhash::HashMap;
use jiff::{
    RoundMode,
    SignedDuration,
    Timestamp,
    TimestampRound,
    Unit,
    civil::DateTime,
    tz::TimeZone,
};
use pathkit::{
    Path,
    sync_fs_ops::SyncFsOps,
};
use tracing_subscriber::fmt::writer::{
    EitherWriter,
    OptionalWriter,
};

use super::options::{
    LoggerConsoleStream,
    LoggerFileOutputOptions,
};

// Fixed width, so backup names sort chronologically. Every primary ends in `.log`, so a backup name
// `{primary}.{timestamp}` can never be another target's primary.
const BACKUP_TIMESTAMP_FORMAT: &str = "%Y%m%dT%H%M%S.%6fZ";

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
    files: Vec<LogFile>,
    max_backups: usize,
    max_file_bytes: Option<NonZeroU64>,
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
                let file = &mut self.files[index].writer;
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
                let _ = file.writer.flush();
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
    pub(super) fn new(options: &LoggerFileOutputOptions) -> anyhow::Result<Self> {
        // Targets open lazily, so a later working-directory change must not move them. An empty
        // path, which `absolute` rejects, logs into the working directory as it did before.
        let base_dir = if options.base_dir.as_os_str().is_empty() {
            Path::new(std::env::current_dir()?)
        } else {
            options.base_dir.absolute()?
        };

        base_dir.create_dir_all_sync()?;
        let fallback = LogFile::open(&base_dir / FALLBACK_FILE, options.max_file_bytes)?;

        Ok(Self {
            base_dir,
            buffered_files: Vec::new(),
            files: vec![fallback],
            max_backups: options.max_backups,
            max_file_bytes: options.max_file_bytes,
            max_targets: options.max_targets.unwrap_or(usize::MAX),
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
        if let Some(max_file_bytes) = self.max_file_bytes
            && file.remaining_bytes == 0
        {
            file.rotate(max_file_bytes, self.max_backups);
        }

        if file.writer.capacity() == 0 {
            let buffer = self
                .spare_buffers
                .pop()
                .unwrap_or_else(|| BufWriter::new(OptionalWriter::none()));

            drop(replace_buffer(&mut file.writer, buffer));
            if cfg!(any(unix, windows)) {
                self.buffered_files.push(index);
            }
        }

        if file.writer.write_all(line).is_ok() {
            file.remaining_bytes = file.remaining_bytes.saturating_sub(line.len() as u64);
        }
    }

    fn resolve_target(&mut self, target: &[u8]) -> usize {
        if self.target_indexes.len() == self.max_targets {
            return FALLBACK_FILE_INDEX;
        }

        let path = target_filename(&String::from_utf8_lossy(target));
        let index = match self.path_indexes.entry(path) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => match LogFile::open(&self.base_dir / &**entry.key(), self.max_file_bytes) {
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

struct LogFile {
    path: Path,
    // Rotation is attempted once this reaches zero. Unlimited files never reach it.
    remaining_bytes: u64,
    writer: FileWriter,
}

impl LogFile {
    fn open(path: Path, max_file_bytes: Option<NonZeroU64>) -> io::Result<Self> {
        let file = open_append(&path)?;
        let remaining_bytes = max_file_bytes.map_or(u64::MAX, |max_file_bytes| {
            max_file_bytes
                .get()
                .saturating_sub(file.metadata().map_or(0, |metadata| metadata.len()))
        });

        Ok(Self {
            path,
            remaining_bytes,
            writer: BufWriter::with_capacity(0, OptionalWriter::some(file)),
        })
    }

    // The handle stays open across the rename, so every failure keeps appending to the current file.
    // Windows allows this because std opens files with `FILE_SHARE_DELETE`.
    fn rotate(&mut self, max_file_bytes: NonZeroU64, max_backups: usize) {
        // A failed attempt retries only after another full limit, not on every line.
        self.remaining_bytes = max_file_bytes.get();
        if self.writer.flush().is_err() {
            return;
        }

        let (dir, name) = split_log_path(&self.path);
        // Without the existing backups, neither pruning nor the clock guard below can work.
        let Ok(mut backups) = backup_timestamps(dir, name) else {
            return;
        };

        // A clock set back must not reuse or sort before an existing backup name.
        let now = Timestamp::now()
            .round(TimestampRound::new().smallest(Unit::Microsecond).mode(RoundMode::Trunc))
            .expect("truncating to microseconds stays in range");

        let timestamp = match backups.last() {
            Some(&newest) if newest >= now => newest.checked_add(SignedDuration::from_micros(1)).unwrap_or(newest),
            _ => now,
        };

        match self.path.rename_to_sync(backup_path(dir, name, timestamp)) {
            Ok(_) => backups.push(timestamp),
            // A previous rotation renamed the file but could not reopen it, or something else removed it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {},
            Err(_) => return,
        }

        let Ok(file) = open_append(&self.path) else {
            return;
        };

        // Closing the old handle first lets Windows delete it when no backups are kept.
        *self.writer.get_mut() = OptionalWriter::some(file);
        let excess = backups.len().saturating_sub(max_backups);
        for &timestamp in &backups[..excess] {
            let _ = std::fs::remove_file(backup_path(dir, name, timestamp));
        }
    }
}

fn backup_path(dir: &std::path::Path, name: &str, timestamp: Timestamp) -> std::path::PathBuf {
    dir.join(format!("{name}.{}", timestamp.strftime(BACKUP_TIMESTAMP_FORMAT)))
}

// Sorted oldest first. Only names that `backup_path` would produce for this file match.
fn backup_timestamps(dir: &std::path::Path, name: &str) -> io::Result<Vec<Timestamp>> {
    let parse = |file_name: &str| {
        let suffix = file_name.strip_prefix(name)?.strip_prefix('.')?;
        let timestamp = DateTime::strptime("%Y%m%dT%H%M%S.%fZ", suffix)
            .ok()?
            .to_zoned_datetime(TimeZone::UTC)
            .ok()?
            .timestamp();

        // `%f` accepts any fraction width, so require the exact formatted name.
        (timestamp.strftime(BACKUP_TIMESTAMP_FORMAT).to_string() == suffix).then_some(timestamp)
    };

    let mut timestamps = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        if let Some(timestamp) = entry?.file_name().to_str().and_then(parse) {
            timestamps.push(timestamp);
        }
    }

    timestamps.sort_unstable();
    Ok(timestamps)
}

fn open_append(path: &Path) -> io::Result<File> {
    path.create_parent_dir_all_sync()?;
    path.open_with_options_sync(OpenOptions::new().create(true).append(true))
}

fn split_log_path(path: &std::path::Path) -> (&std::path::Path, &str) {
    let dir = path.parent().expect("log paths are under the base directory");
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .expect("log file names are sanitized ASCII");

    (dir, name)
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
        let mut sink = FileSink::new(&LoggerFileOutputOptions::new(base_dir.clone()))?;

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

    fn temp_dir(name: &str) -> anyhow::Result<Path> {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        Ok(path!(env::temp_dir()) / format!("kikiutils-logger-{name}-{nanos}"))
    }

    fn rotating_sink(base_dir: &Path, max_file_bytes: u64, max_backups: usize) -> anyhow::Result<FileSink> {
        FileSink::new(
            &LoggerFileOutputOptions::new(base_dir.clone())
                .with_max_file_bytes(NonZeroU64::new(max_file_bytes))
                .with_max_backups(max_backups),
        )
    }

    fn sorted_file_names(dir: &Path) -> anyhow::Result<Vec<String>> {
        let mut names = dir.read_dir_names_lossy_sync()?;
        names.sort_unstable();
        Ok(names)
    }

    #[test]
    fn file_sink_rotates_and_prunes_only_its_own_backups() -> anyhow::Result<()> {
        let base_dir = temp_dir("rotation")?;
        let dir = &base_dir / "app";
        dir.create_dir_all_sync()?;
        (&dir / "api.log").write_sync("preexisting\n")?;
        // A backup dated after now makes every new backup name deterministic.
        (&dir / "api.log.29990101T000000.000000Z").write_sync("future\n")?;
        for neighbor in [
            // Parses as a later time than the dated backup but is not a name this sink writes.
            "api.log.29990101T000000.1Z",
            "api.log.garbage",
            "api.log.20260101T000000.000000Z.log",
            "api.20260101T000000.000000Z.log",
        ] {
            (&dir / neighbor).write_sync("neighbor\n")?;
        }

        let mut sink = rotating_sink(&base_dir, 10, 2)?;
        // The preexisting 12 bytes exceed the limit, so the first line starts a new file.
        sink.write_event(b"app::api\0line1\n");
        sink.write_event(b"app::api\0line2\n");
        // More than `DIRECT_FLUSH_LIMIT` files, so the next rotation meets a pooled, unbuffered writer.
        for target in 0..40 {
            sink.write_event(format!("target{target}\0warm\n").as_bytes());
        }

        sink.flush();
        sink.write_event(b"app::api\0line3\n");
        sink.write_event(b"app::api\0tail\n");
        sink.flush();

        let names = sorted_file_names(&dir)?;
        let active = (&dir / "api.log").read_to_string_sync()?;
        let first = (&dir / "api.log.29990101T000000.000001Z").read_to_string_sync()?;
        let second = (&dir / "api.log.29990101T000000.000002Z").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(
            names,
            [
                "api.20260101T000000.000000Z.log",
                "api.log",
                "api.log.20260101T000000.000000Z.log",
                "api.log.29990101T000000.000001Z",
                "api.log.29990101T000000.000002Z",
                "api.log.29990101T000000.1Z",
                "api.log.garbage",
            ]
        );

        assert_eq!(active, "line3\ntail\n");
        assert_eq!(first, "preexisting\n");
        assert_eq!(second, "line1\nline2\n");

        Ok(())
    }

    #[test]
    fn file_sink_without_backups_keeps_only_the_active_file() -> anyhow::Result<()> {
        let base_dir = temp_dir("rotation-no-backups")?;
        let mut sink = rotating_sink(&base_dir, 6, 0)?;
        for line in ["one\n", "two\n", "three\n", "four\n"] {
            sink.write_event(format!("app\0{line}").as_bytes());
        }

        sink.flush();
        let names = sorted_file_names(&base_dir)?;
        let active = (&base_dir / "app.log").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(names, ["_fallback.log", "app.log"]);
        assert_eq!(active, "four\n");

        Ok(())
    }

    // Unix lets a test remove the open primary, which stands in for a rotation whose reopen failed.
    #[cfg(unix)]
    #[test]
    fn file_sink_reopens_a_missing_primary_on_rotation() -> anyhow::Result<()> {
        let base_dir = temp_dir("rotation-missing")?;
        let mut sink = rotating_sink(&base_dir, 6, 2)?;
        sink.write_event(b"app\0lost-1\n");
        (&base_dir / "app.log").remove_file_sync()?;
        sink.write_event(b"app\0kept\n");
        sink.flush();

        let names = sorted_file_names(&base_dir)?;
        let active = (&base_dir / "app.log").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(names, ["_fallback.log", "app.log"]);
        assert_eq!(active, "kept\n");

        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn file_sink_defers_rotation_while_another_handle_denies_delete_sharing() -> anyhow::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;

        let base_dir = temp_dir("rotation-locked")?;
        let mut sink = rotating_sink(&base_dir, 8, 2)?;
        sink.write_event(b"app\0one\n");
        sink.write_event(b"app\0two\n");
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&base_dir / "app.log")?;

        sink.write_event(b"app\0three\n");
        drop(reader);
        sink.write_event(b"app\0four\n");
        sink.write_event(b"app\0five\n");
        sink.flush();

        let names = sorted_file_names(&base_dir)?;
        let backups: Vec<_> = names
            .iter()
            .filter(|name| name.starts_with("app.log."))
            .map(|name| (&base_dir / name).read_to_string_sync())
            .collect::<io::Result<_>>()?;

        let active = (&base_dir / "app.log").read_to_string_sync()?;
        base_dir.remove_dir_all_sync()?;

        assert_eq!(names.len(), 3, "{names:?}");
        assert_eq!(backups, ["one\ntwo\nthree\nfour\n"]);
        assert_eq!(active, "five\n");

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
