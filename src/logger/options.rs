use std::{
    borrow::Cow,
    env,
    ffi::OsString,
    fmt,
    num::{
        NonZeroU64,
        NonZeroUsize,
    },
    str::FromStr,
};

use anyhow::{
    anyhow,
    bail,
};
use pathkit::Path;

const DEFAULT_QUEUE_CAPACITY: NonZeroUsize = NonZeroUsize::new(8192).expect("default queue capacity must be non-zero");

const DEFAULT_FILTER: &str = "info";
const DEFAULT_MAX_BACKUPS: usize = 4;
const DEFAULT_MAX_FILE_BYTES: NonZeroU64 =
    NonZeroU64::new(10 * 1024 * 1024).expect("default max file bytes must be non-zero");

const ENV_LOG_FILTER: &str = "RUST_LOG";
const ENV_LOGGER_CONSOLE_ANSI: &str = "LOGGER_CONSOLE_ANSI";
const ENV_LOGGER_CONSOLE_ENABLED: &str = "LOGGER_CONSOLE_ENABLED";
const ENV_LOGGER_CONSOLE_FILTER: &str = "LOGGER_CONSOLE_FILTER";
const ENV_LOGGER_CONSOLE_STREAM: &str = "LOGGER_CONSOLE_STREAM";
const ENV_LOGGER_CONSOLE_TARGET: &str = "LOGGER_CONSOLE_TARGET";
const ENV_LOGGER_FILE_DIR: &str = "LOGGER_FILE_DIR";
const ENV_LOGGER_FILE_ENABLED: &str = "LOGGER_FILE_ENABLED";
const ENV_LOGGER_FILE_FILTER: &str = "LOGGER_FILE_FILTER";
const ENV_LOGGER_FILE_MAX_BACKUPS: &str = "LOGGER_FILE_MAX_BACKUPS";
const ENV_LOGGER_FILE_MAX_BYTES: &str = "LOGGER_FILE_MAX_BYTES";
const ENV_LOGGER_FILE_MAX_TARGETS: &str = "LOGGER_FILE_MAX_TARGETS";
const ENV_LOGGER_PANIC_HOOK: &str = "LOGGER_PANIC_HOOK";
const ENV_LOGGER_QUEUE_CAPACITY: &str = "LOGGER_QUEUE_CAPACITY";
const ENV_LOGGER_QUEUE_FULL_POLICY: &str = "LOGGER_QUEUE_FULL_POLICY";
const ENV_LOGGER_TIMESTAMP_OFFSET: &str = "LOGGER_TIMESTAMP_OFFSET";
const ENV_LOGGER_TIMESTAMP_TIME_ZONE: &str = "LOGGER_TIMESTAMP_TIME_ZONE";

macro_rules! setter {
    ($method:ident, $field:ident : $ty:ty) => {
        setter!($method, $field: $ty => $field);
    };
    ($method:ident, $field:ident : $ty:ty => $value:expr) => {
        #[must_use]
        pub fn $method(mut self, $field: $ty) -> Self {
            self.$field = $value;
            self
        }
    };
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoggerAnsiMode {
    Always,
    /// Requires a terminal and an unset or empty `NO_COLOR`.
    /// On Windows, enabling virtual terminal processing must also succeed.
    #[default]
    Auto,
    Never,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoggerConsoleStream {
    #[default]
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoggerQueueFullPolicy {
    /// The thread emitting the event waits for queue space, which also stalls an async runtime worker
    /// thread that logs. Holding a lock on the console stream while waiting deadlocks, because the
    /// console worker needs that lock to drain the queue.
    Block,
    /// Dropped events are counted in [`LoggerGuard::dropped_count`](super::LoggerGuard::dropped_count).
    /// While the worker runs, it also reports them after its next batch with a `WARN kikiutils::logger`
    /// line, routed as the `kikiutils::logger` target on each output.
    #[default]
    DropNewest,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum LoggerTimeZone {
    /// Uses the system time zone selected at logger creation, including its daylight-saving transitions.
    #[default]
    Local,
    Utc,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LoggerConsoleOutputOptions {
    pub ansi: LoggerAnsiMode,
    /// Directives for [`EnvFilter`](tracing_subscriber::EnvFilter).
    pub filter: String,
    pub include_target: bool,
    pub stream: LoggerConsoleStream,
}

impl Default for LoggerConsoleOutputOptions {
    fn default() -> Self {
        Self {
            ansi: LoggerAnsiMode::default(),
            filter: DEFAULT_FILTER.to_owned(),
            include_target: true,
            stream: LoggerConsoleStream::default(),
        }
    }
}

impl LoggerConsoleOutputOptions {
    setter!(with_ansi, ansi: LoggerAnsiMode);

    setter!(with_filter, filter: impl Into<String> => filter.into());

    setter!(with_include_target, include_target: bool);

    setter!(with_stream, stream: LoggerConsoleStream);
}

/// Each `::`-separated target segment becomes a path component. Leading and trailing dots are
/// stripped, empty components are skipped, and characters outside ASCII letters, digits, `-_.`
/// become underscores. The resulting path gets a `.log` suffix under `base_dir`. An empty path
/// maps to `_default.log`. A NUL ends the routing prefix. A relative `base_dir` resolves against
/// the working directory at logger creation.
/// The worker retains open files and remembers failed opens as routes to `_fallback.log`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LoggerFileOutputOptions {
    pub base_dir: Path,
    /// Directives for [`EnvFilter`](tracing_subscriber::EnvFilter).
    pub filter: String,
    /// Rotated backups kept per log file, 4 by default. Zero keeps only the active file.
    pub max_backups: usize,
    /// Size at which a log file, including `_fallback.log`, rotates before its next line,
    /// 10 MiB by default. `None` disables rotation. A file can exceed it by one line.
    ///
    /// Rotation renames `{name}.log` to `{name}.log.{UTC %Y%m%dT%H%M%S.%6fZ}` while it stays open,
    /// reopens `{name}.log`, and tries to delete that file's oldest backups beyond
    /// [`max_backups`](Self::max_backups). If listing the directory, flushing, renaming, or
    /// reopening fails, the worker keeps appending to the current file and retries after another
    /// `max_file_bytes`. On Windows, another process holding the file without delete sharing makes
    /// the rename fail.
    /// Rotation assumes this worker is the only writer in `base_dir`.
    pub max_file_bytes: Option<NonZeroU64>,
    /// Maximum distinct routing prefixes admitted during the worker's lifetime, unlimited by default.
    /// Aliases and failed opens each count. Once full, new prefixes go directly to `_fallback.log`
    /// without being cached. Zero sends every event there.
    pub max_targets: Option<usize>,
}

impl LoggerFileOutputOptions {
    pub fn new(base_dir: impl Into<Path>) -> Self {
        Self {
            base_dir: base_dir.into(),
            filter: DEFAULT_FILTER.to_owned(),
            max_backups: DEFAULT_MAX_BACKUPS,
            max_file_bytes: Some(DEFAULT_MAX_FILE_BYTES),
            max_targets: None,
        }
    }

    setter!(with_filter, filter: impl Into<String> => filter.into());

    setter!(with_max_backups, max_backups: usize);

    setter!(with_max_file_bytes, max_file_bytes: Option<NonZeroU64>);

    setter!(with_max_targets, max_targets: usize => Some(max_targets));
}

/// Each output gets its own queue.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct LoggerQueueOptions {
    /// The queue preallocates every slot, so building the logger rejects values above
    /// [`MAX_CAPACITY`](Self::MAX_CAPACITY).
    pub capacity: NonZeroUsize,
    pub full_policy: LoggerQueueFullPolicy,
}

impl Default for LoggerQueueOptions {
    fn default() -> Self {
        Self {
            capacity: DEFAULT_QUEUE_CAPACITY,
            full_policy: LoggerQueueFullPolicy::default(),
        }
    }
}

impl LoggerQueueOptions {
    pub const MAX_CAPACITY: usize = 1_048_576;

    setter!(with_capacity, capacity: NonZeroUsize);

    setter!(with_full_policy, full_policy: LoggerQueueFullPolicy);
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct LoggerInitOptions {
    pub console_output: Option<LoggerConsoleOutputOptions>,
    pub file_output: Option<LoggerFileOutputOptions>,
    /// [`init_logger`](super::init_logger) installs the panic hook by default.
    pub panic_hook: bool,
    pub queue: LoggerQueueOptions,
    pub timestamp: LoggerTimestampOptions,
}

impl Default for LoggerInitOptions {
    fn default() -> Self {
        Self {
            console_output: Some(LoggerConsoleOutputOptions::default()),
            file_output: None,
            panic_hook: true,
            queue: LoggerQueueOptions::default(),
            timestamp: LoggerTimestampOptions::default(),
        }
    }
}

impl LoggerInitOptions {
    setter!(with_console_output, console_output: LoggerConsoleOutputOptions => Some(console_output));

    setter!(with_file_output, file_output: LoggerFileOutputOptions => Some(file_output));

    setter!(with_queue, queue: LoggerQueueOptions);

    setter!(with_timestamp, timestamp: LoggerTimestampOptions);

    #[must_use]
    pub fn without_console_output(mut self) -> Self {
        self.console_output = None;
        self
    }

    #[must_use]
    pub fn without_file_output(mut self) -> Self {
        self.file_output = None;
        self
    }

    #[must_use]
    pub fn without_panic_hook(mut self) -> Self {
        self.panic_hook = false;
        self
    }

    /// Reads `RUST_LOG`, `LOGGER_CONSOLE_{ANSI,ENABLED,FILTER,STREAM,TARGET}`,
    /// `LOGGER_FILE_{DIR,ENABLED,FILTER,MAX_BACKUPS,MAX_BYTES,MAX_TARGETS}`, `LOGGER_PANIC_HOOK`,
    /// `LOGGER_QUEUE_{CAPACITY,FULL_POLICY}`, and `LOGGER_TIMESTAMP_{OFFSET,TIME_ZONE}`.
    /// Booleans accept `1/true/yes/y/on` and `0/false/no/n/off`. `ANSI` also accepts
    /// `auto/always/never`, `STREAM` accepts `stdout/stderr`, `FULL_POLICY` accepts
    /// `block/drop_newest`, and `TIME_ZONE` accepts `local/utc`.
    ///
    /// Blank values count as unset. Non-Unicode values do too, except that file logging rejects
    /// non-Unicode `LOGGER_FILE_MAX_*` values. Only boolean and enum options ignore ASCII case.
    /// `LOGGER_FILE_MAX_BYTES=0` disables rotation.
    /// Setting `LOGGER_FILE_DIR` enables file output unless explicitly disabled.
    /// Output-specific filters override `RUST_LOG`, which defaults to `info`.
    /// Filter validation is deferred until [`build_logger`](super::build_logger).
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_env_with_default_filter(DEFAULT_FILTER)
    }

    /// Uses `default_filter` as the fallback for [`from_env`](Self::from_env)'s filter precedence.
    pub fn from_env_with_default_filter(default_filter: &str) -> anyhow::Result<Self> {
        Self::from_lookup(|key| env::var_os(key), default_filter)
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>, default_filter: &str) -> anyhow::Result<Self> {
        let env = EnvReader(lookup);
        let default_filter = env
            .value(ENV_LOG_FILTER)
            .map_or(Cow::Borrowed(default_filter), Cow::Owned);

        let console_output = if env.bool(ENV_LOGGER_CONSOLE_ENABLED, true)? {
            Some(LoggerConsoleOutputOptions {
                ansi: env.parse(
                    ENV_LOGGER_CONSOLE_ANSI,
                    "one of auto, always, never, or a boolean value",
                    LoggerAnsiMode::default(),
                    parse_ansi_mode,
                )?,
                filter: env
                    .value(ENV_LOGGER_CONSOLE_FILTER)
                    .unwrap_or_else(|| default_filter.to_string()),
                include_target: env.bool(ENV_LOGGER_CONSOLE_TARGET, true)?,
                stream: env.parse(
                    ENV_LOGGER_CONSOLE_STREAM,
                    "one of stdout, stderr",
                    LoggerConsoleStream::default(),
                    parse_console_stream,
                )?,
            })
        } else {
            None
        };

        let file_dir = env.value(ENV_LOGGER_FILE_DIR);
        let file_output = if env.bool(ENV_LOGGER_FILE_ENABLED, file_dir.is_some())? {
            let Some(base_dir) = file_dir else {
                bail!("{ENV_LOGGER_FILE_DIR} is required when file logging is enabled");
            };

            Some(LoggerFileOutputOptions {
                base_dir: Path::from(base_dir),
                filter: env
                    .value(ENV_LOGGER_FILE_FILTER)
                    .unwrap_or_else(|| default_filter.into_owned()),
                max_backups: env
                    .optional_number(ENV_LOGGER_FILE_MAX_BACKUPS)?
                    .unwrap_or(DEFAULT_MAX_BACKUPS),
                max_file_bytes: env
                    .optional_number(ENV_LOGGER_FILE_MAX_BYTES)?
                    .map_or(Some(DEFAULT_MAX_FILE_BYTES), NonZeroU64::new),
                max_targets: env.optional_number(ENV_LOGGER_FILE_MAX_TARGETS)?,
            })
        } else {
            None
        };

        Ok(Self {
            console_output,
            file_output,
            panic_hook: env.bool(ENV_LOGGER_PANIC_HOOK, true)?,
            queue: LoggerQueueOptions {
                capacity: env.parse(
                    ENV_LOGGER_QUEUE_CAPACITY,
                    format_args!("a positive integer up to {}", LoggerQueueOptions::MAX_CAPACITY),
                    DEFAULT_QUEUE_CAPACITY,
                    parse_queue_capacity,
                )?,
                full_policy: env.parse(
                    ENV_LOGGER_QUEUE_FULL_POLICY,
                    "one of block, drop_newest",
                    LoggerQueueFullPolicy::default(),
                    parse_queue_full_policy,
                )?,
            },
            timestamp: LoggerTimestampOptions {
                include_offset: env.bool(ENV_LOGGER_TIMESTAMP_OFFSET, false)?,
                time_zone: env.parse(
                    ENV_LOGGER_TIMESTAMP_TIME_ZONE,
                    "one of local, utc",
                    LoggerTimeZone::default(),
                    parse_time_zone,
                )?,
            },
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LoggerTimestampOptions {
    /// Appends the UTC offset, e.g. `+08:00`, right after the microseconds.
    pub include_offset: bool,
    pub time_zone: LoggerTimeZone,
}

impl LoggerTimestampOptions {
    setter!(with_include_offset, include_offset: bool);

    setter!(with_time_zone, time_zone: LoggerTimeZone);
}

struct EnvReader<F>(F);

impl<F: Fn(&str) -> Option<OsString>> EnvReader<F> {
    fn bool(&self, key: &str, default: bool) -> anyhow::Result<bool> {
        self.parse(key, "a boolean value", default, parse_bool)
    }

    fn optional_number<T: FromStr>(&self, key: &str) -> anyhow::Result<Option<T>> {
        let raw = (self.0)(key).unwrap_or_default();
        let value = raw
            .to_str()
            .ok_or_else(|| anyhow!("{key} is not valid Unicode"))?
            .trim();

        if value.is_empty() {
            return Ok(None);
        }

        value
            .parse()
            .map(Some)
            .map_err(|_| anyhow!("{key} must be a non-negative integer"))
    }

    fn parse<T>(
        &self,
        key: &str,
        expected: impl fmt::Display,
        default: T,
        parse: fn(&str) -> Option<T>,
    ) -> anyhow::Result<T> {
        let Some(mut value) = self.value(key) else {
            return Ok(default);
        };

        value.make_ascii_lowercase();
        parse(&value).ok_or_else(|| anyhow!("{key} must be {expected}"))
    }

    fn value(&self, key: &str) -> Option<String> {
        let value = (self.0)(key)?.into_string().ok()?;
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else if trimmed.len() == value.len() {
            Some(value)
        } else {
            Some(trimmed.to_owned())
        }
    }
}

fn parse_ansi_mode(value: &str) -> Option<LoggerAnsiMode> {
    match value {
        "always" => Some(LoggerAnsiMode::Always),
        "auto" => Some(LoggerAnsiMode::Auto),
        "never" => Some(LoggerAnsiMode::Never),
        _ => parse_bool(value).map(|enabled| {
            if enabled {
                LoggerAnsiMode::Always
            } else {
                LoggerAnsiMode::Never
            }
        }),
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "true" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

fn parse_console_stream(value: &str) -> Option<LoggerConsoleStream> {
    match value {
        "stdout" => Some(LoggerConsoleStream::Stdout),
        "stderr" => Some(LoggerConsoleStream::Stderr),
        _ => None,
    }
}

fn parse_queue_capacity(value: &str) -> Option<NonZeroUsize> {
    value
        .parse()
        .ok()
        .filter(|capacity: &NonZeroUsize| capacity.get() <= LoggerQueueOptions::MAX_CAPACITY)
}

fn parse_queue_full_policy(value: &str) -> Option<LoggerQueueFullPolicy> {
    match value {
        "block" => Some(LoggerQueueFullPolicy::Block),
        "drop_newest" => Some(LoggerQueueFullPolicy::DropNewest),
        _ => None,
    }
}

fn parse_time_zone(value: &str) -> Option<LoggerTimeZone> {
    match value {
        "local" => Some(LoggerTimeZone::Local),
        "utc" => Some(LoggerTimeZone::Utc),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use pathkit::path;

    use super::*;

    fn from_pairs(pairs: &[(&str, &str)]) -> anyhow::Result<LoggerInitOptions> {
        from_pairs_with_default_filter(pairs, DEFAULT_FILTER)
    }

    fn from_pairs_with_default_filter(
        pairs: &[(&str, &str)],
        default_filter: &str,
    ) -> anyhow::Result<LoggerInitOptions> {
        LoggerInitOptions::from_lookup(
            |key| {
                pairs
                    .iter()
                    .find(|(pair_key, _)| *pair_key == key)
                    .map(|(_, value)| (*value).into())
            },
            default_filter,
        )
    }

    #[test]
    fn from_env_applies_filter_fallbacks() -> anyhow::Result<()> {
        let defaults = from_pairs(&[])?;
        let console = defaults.console_output.unwrap();
        assert_eq!(console.filter, "info");
        assert!(defaults.file_output.is_none());

        let custom_default = "warn,app=info";
        for (global, console, file, expected_console, expected_file) in [
            ("  ", "", "", custom_default, custom_default),
            ("debug", "", "", "debug", "debug"),
            ("warn,App=debug", "", "trace", "warn,App=debug", "trace"),
            ("debug", "trace", "", "trace", "debug"),
        ] {
            let options = from_pairs_with_default_filter(
                &[
                    (ENV_LOG_FILTER, global),
                    (ENV_LOGGER_CONSOLE_FILTER, console),
                    (ENV_LOGGER_FILE_FILTER, file),
                    (ENV_LOGGER_FILE_DIR, "env-logs"),
                ],
                custom_default,
            )?;

            assert_eq!(options.console_output.unwrap().filter, expected_console);
            assert_eq!(options.file_output.unwrap().filter, expected_file);
        }

        Ok(())
    }

    #[test]
    fn from_env_parses_enum_aliases_and_defaults() -> anyhow::Result<()> {
        for (value, expected) in [
            ("  StDoUt  ", LoggerConsoleStream::Stdout),
            ("  StDeRr  ", LoggerConsoleStream::Stderr),
            ("  ", LoggerConsoleStream::Stdout),
        ] {
            let options = from_pairs(&[(ENV_LOGGER_CONSOLE_STREAM, value)])?;
            assert_eq!(
                options.console_output.map(|console| console.stream),
                Some(expected),
                "{value:?}"
            );
        }

        for (value, expected) in [
            ("  AuTo  ", LoggerAnsiMode::Auto),
            ("always", LoggerAnsiMode::Always),
            ("never", LoggerAnsiMode::Never),
            ("true", LoggerAnsiMode::Always),
            ("off", LoggerAnsiMode::Never),
            ("  ", LoggerAnsiMode::Auto),
        ] {
            let options = from_pairs(&[(ENV_LOGGER_CONSOLE_ANSI, value)])?;
            assert_eq!(
                options.console_output.map(|console| console.ansi),
                Some(expected),
                "{value:?}"
            );
        }

        for (value, expected) in [
            ("block", LoggerQueueFullPolicy::Block),
            ("  DrOp_NeWeSt  ", LoggerQueueFullPolicy::DropNewest),
            ("  ", LoggerQueueFullPolicy::DropNewest),
        ] {
            let options = from_pairs(&[(ENV_LOGGER_QUEUE_FULL_POLICY, value)])?;
            assert_eq!(options.queue.full_policy, expected, "{value:?}");
        }

        for (value, expected) in [
            ("local", LoggerTimeZone::Local),
            ("  UtC  ", LoggerTimeZone::Utc),
            ("  ", LoggerTimeZone::Local),
        ] {
            let options = from_pairs(&[(ENV_LOGGER_TIMESTAMP_TIME_ZONE, value)])?;
            assert_eq!(options.timestamp.time_zone, expected, "{value:?}");
        }

        Ok(())
    }

    #[test]
    fn from_env_parses_toggles_and_queue_capacity() -> anyhow::Result<()> {
        let options = from_pairs(&[
            (ENV_LOGGER_CONSOLE_ENABLED, "false"),
            (ENV_LOGGER_CONSOLE_STREAM, "invalid"),
        ])?;

        assert!(options.console_output.is_none());

        let options = from_pairs(&[(ENV_LOGGER_CONSOLE_TARGET, "false")])?;
        assert_eq!(
            options.console_output.map(|console| console.include_target),
            Some(false)
        );

        for (raw, expected) in [("1", 1), (" 256 ", 256), ("1048576", LoggerQueueOptions::MAX_CAPACITY)] {
            let options = from_pairs(&[(ENV_LOGGER_QUEUE_CAPACITY, raw)])?;
            assert_eq!(options.queue.capacity.get(), expected);
        }

        let options = from_pairs(&[(ENV_LOGGER_TIMESTAMP_OFFSET, "yes"), (ENV_LOGGER_PANIC_HOOK, " nO ")])?;
        assert!(!options.panic_hook);
        assert!(options.timestamp.include_offset);

        let options = from_pairs(&[])?;
        assert!(options.panic_hook);
        assert!(!options.timestamp.include_offset);

        Ok(())
    }

    #[test]
    fn from_env_enables_file_output_when_dir_is_set() -> anyhow::Result<()> {
        let options = from_pairs(&[(ENV_LOGGER_FILE_DIR, "AppLogs")])?;
        assert_eq!(options.file_output.unwrap().max_targets, None);

        for (dir, enabled, limit, expected) in [
            ("AppLogs", "", "", Some((path!("AppLogs"), None))),
            ("AppLogs", "true", " 64 ", Some((path!("AppLogs"), Some(64)))),
            ("AppLogs", "", "0", Some((path!("AppLogs"), Some(0)))),
            ("AppLogs", "false", "invalid", None),
            ("  ", "", "", None),
        ] {
            let options = from_pairs(&[
                (ENV_LOGGER_FILE_DIR, dir),
                (ENV_LOGGER_FILE_ENABLED, enabled),
                (ENV_LOGGER_FILE_MAX_TARGETS, limit),
            ])?;

            assert_eq!(
                options.file_output.map(|file| (file.base_dir, file.max_targets)),
                expected
            );
        }

        Ok(())
    }

    #[test]
    fn from_env_parses_file_rotation() -> anyhow::Result<()> {
        for (bytes, backups, expected) in [
            ("", "", (Some(DEFAULT_MAX_FILE_BYTES.get()), DEFAULT_MAX_BACKUPS)),
            (" 1024 ", "0", (Some(1024), 0)),
            ("0", "7", (None, 7)),
            ("18446744073709551615", "", (Some(u64::MAX), DEFAULT_MAX_BACKUPS)),
        ] {
            let options = from_pairs(&[
                (ENV_LOGGER_FILE_DIR, "env-logs"),
                (ENV_LOGGER_FILE_MAX_BYTES, bytes),
                (ENV_LOGGER_FILE_MAX_BACKUPS, backups),
            ])?;

            assert_eq!(
                options
                    .file_output
                    .map(|file| (file.max_file_bytes.map(NonZeroU64::get), file.max_backups)),
                Some(expected),
                "{bytes:?} {backups:?}"
            );
        }

        Ok(())
    }

    #[test]
    fn from_env_rejects_invalid_values() {
        let missing_dir = from_pairs(&[(ENV_LOGGER_FILE_ENABLED, "true")]).unwrap_err();
        assert_eq!(
            missing_dir.to_string(),
            "LOGGER_FILE_DIR is required when file logging is enabled"
        );

        let capacity_error = format!("a positive integer up to {}", LoggerQueueOptions::MAX_CAPACITY);
        let overflow = (usize::MAX as u128 + 1).to_string();
        for (key, value, expected) in [
            (ENV_LOGGER_FILE_MAX_TARGETS, "-1", "a non-negative integer"),
            (ENV_LOGGER_FILE_MAX_TARGETS, &overflow, "a non-negative integer"),
            (ENV_LOGGER_FILE_MAX_BYTES, "-1", "a non-negative integer"),
            (
                ENV_LOGGER_FILE_MAX_BYTES,
                "18446744073709551616",
                "a non-negative integer",
            ),
            (ENV_LOGGER_FILE_MAX_BACKUPS, "1.5", "a non-negative integer"),
            (ENV_LOGGER_CONSOLE_STREAM, "stdin", "one of stdout, stderr"),
            (ENV_LOGGER_CONSOLE_ENABLED, "maybe", "a boolean value"),
            (ENV_LOGGER_PANIC_HOOK, "maybe", "a boolean value"),
            (ENV_LOGGER_QUEUE_CAPACITY, "-1", &capacity_error),
            (ENV_LOGGER_QUEUE_CAPACITY, "0", &capacity_error),
            (ENV_LOGGER_QUEUE_CAPACITY, "1048577", &capacity_error),
            (ENV_LOGGER_QUEUE_FULL_POLICY, "wait", "one of block, drop_newest"),
            (
                ENV_LOGGER_CONSOLE_ANSI,
                "sometimes",
                "one of auto, always, never, or a boolean value",
            ),
            (ENV_LOGGER_TIMESTAMP_TIME_ZONE, "gmt", "one of local, utc"),
            (ENV_LOGGER_TIMESTAMP_OFFSET, "maybe", "a boolean value"),
        ] {
            let error = from_pairs(&[(ENV_LOGGER_FILE_DIR, "env-logs"), (key, value)]).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("{key} must be {expected}"),
                "{key}={value:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_file_limit_fails_configuration() {
        use std::os::unix::ffi::OsStringExt;

        let result = LoggerInitOptions::from_lookup(
            |key| match key {
                ENV_LOGGER_FILE_DIR => Some("env-logs".into()),
                ENV_LOGGER_FILE_MAX_TARGETS => Some(OsString::from_vec(vec![b'1', 0xa0])),
                _ => None,
            },
            DEFAULT_FILTER,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{ENV_LOGGER_FILE_MAX_TARGETS} is not valid Unicode")
        );
    }
}
