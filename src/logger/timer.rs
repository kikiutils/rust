use std::{
    cell::RefCell,
    fmt,
    time::{
        SystemTime,
        UNIX_EPOCH,
    },
};

use time::{
    OffsetDateTime,
    UtcOffset,
    format_description::BorrowedFormatItem,
    macros::format_description,
};
use tracing_subscriber::fmt::{
    format::Writer,
    time::FormatTime,
};

use super::options::{
    LoggerTimeZone,
    LoggerTimestampOptions,
};

const OFFSET_FORMAT: &[BorrowedFormatItem<'static>] =
    format_description!("[offset_hour sign:mandatory]:[offset_minute]");

const OFFSET_LEN: usize = "+00:00".len();
const SECONDS_FORMAT: &[BorrowedFormatItem<'static>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second].");

// The longest year supported by time's large-dates feature includes a sign and six digits.
const MAX_TIMESTAMP_LEN: usize = "+999999-12-31 23:59:59.999999+00:00".len();

thread_local! {
    static SECONDS_CACHE: RefCell<Option<SecondsCache>> = const { RefCell::new(None) };
}

/// Formats `YYYY-MM-DD HH:MM:SS.ffffff`, optionally followed by the UTC offset.
///
/// Each thread caches the formatted second and its offset. Local timers resolve the offset for that
/// second so timestamps follow daylight-saving transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LoggerTimer {
    include_offset: bool,
    local_fallback: Option<UtcOffset>,
}

impl LoggerTimer {
    pub(super) fn new(options: LoggerTimestampOptions) -> Self {
        Self {
            include_offset: options.include_offset,
            local_fallback: (options.time_zone == LoggerTimeZone::Local)
                .then(|| UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC)),
        }
    }

    fn offset_at(self, utc: OffsetDateTime) -> UtcOffset {
        self.local_fallback.map_or(UtcOffset::UTC, |fallback| {
            UtcOffset::local_offset_at(utc).unwrap_or(fallback)
        })
    }
}

impl FormatTime for LoggerTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let unix_seconds = now.as_secs();
        // Switching local formats picks up a process time zone reload even within the same second.
        let key = (
            unix_seconds,
            Self {
                include_offset: self.include_offset || self.local_fallback.is_none(),
                ..*self
            },
        );

        SECONDS_CACHE.with_borrow_mut(|cache| {
            let entry = match cache {
                Some(entry) if entry.key == key => entry,
                slot => slot.insert(SecondsCache::new(key)?),
            };

            let mut micros = now.subsec_micros();
            let fraction = &mut entry.bytes[entry.fraction_start..entry.fraction_start + 6];
            for digit in fraction.iter_mut().rev() {
                *digit = b'0' + (micros % 10) as u8;
                micros /= 10;
            }

            let end = entry.fraction_start + 6 + if self.include_offset { OFFSET_LEN } else { 0 };
            w.write_str(str::from_utf8(&entry.bytes[..end]).map_err(|_| fmt::Error)?)
        })
    }
}

struct SecondsCache {
    key: (u64, LoggerTimer),
    bytes: [u8; MAX_TIMESTAMP_LEN],
    fraction_start: usize,
}

impl SecondsCache {
    fn new(key: (u64, LoggerTimer)) -> anyhow::Result<Self, fmt::Error> {
        let (unix_seconds, timer) = key;
        let timestamp = i64::try_from(unix_seconds).map_err(|_| fmt::Error)?;
        let utc = OffsetDateTime::from_unix_timestamp(timestamp).map_err(|_| fmt::Error)?;
        let offset = timer.offset_at(utc);
        let mut bytes = [0; MAX_TIMESTAMP_LEN];
        let mut remaining = bytes.as_mut_slice();
        let fraction_start = utc
            .to_offset(offset)
            .format_into(&mut remaining, SECONDS_FORMAT)
            .map_err(|_| fmt::Error)?;

        if timer.include_offset {
            let mut suffix = &mut remaining[6..];
            offset.format_into(&mut suffix, OFFSET_FORMAT).map_err(|_| fmt::Error)?;
        }

        Ok(Self {
            key,
            bytes,
            fraction_start,
        })
    }
}

#[cfg(test)]
mod tests {

    use super::*;

    fn format(options: LoggerTimestampOptions) -> anyhow::Result<String, fmt::Error> {
        let mut output = String::new();
        LoggerTimer::new(options).format_time(&mut Writer::new(&mut output))?;
        Ok(output)
    }

    fn has_shape(value: &str, pattern: &str) -> bool {
        value.len() == pattern.len()
            && value.bytes().zip(pattern.bytes()).all(|(byte, expected)| {
                if expected == b'0' {
                    byte.is_ascii_digit()
                } else {
                    byte == expected
                }
            })
    }

    fn utc_seconds_now() -> anyhow::Result<String, time::error::Format> {
        OffsetDateTime::now_utc().format(SECONDS_FORMAT)
    }

    #[test]
    fn default_format_has_no_offset() -> anyhow::Result<(), fmt::Error> {
        let output = format(LoggerTimestampOptions::default())?;
        assert!(has_shape(&output, "0000-00-00 00:00:00.000000"), "{output:?}");
        Ok(())
    }

    #[test]
    fn utc_formats_with_and_without_offset() -> anyhow::Result<(), Box<dyn std::error::Error>> {
        let utc = LoggerTimestampOptions::default().with_time_zone(LoggerTimeZone::Utc);
        let before = utc_seconds_now()?;
        let plain = format(utc)?;
        let with_offset = format(utc.with_include_offset(true))?;
        let after = utc_seconds_now()?;

        assert!(has_shape(&plain, "0000-00-00 00:00:00.000000"), "{plain:?}");
        assert!(
            has_shape(&with_offset, "0000-00-00 00:00:00.000000+00:00"),
            "{with_offset:?}"
        );

        for output in [&plain, &with_offset] {
            let seconds = &output[..before.len()];
            assert!(
                seconds == before || seconds == after,
                "{output:?} not in {before:?}..{after:?}"
            );
        }

        Ok(())
    }

    /// Sets `TZ` in a child process so other tests keep their own time zone.
    #[cfg(unix)]
    #[test]
    fn local_offset_follows_daylight_saving() {
        use std::{
            env,
            process,
        };

        use time::macros::{
            datetime,
            offset,
        };

        const CHILD_ENV: &str = "KIKIUTILS_LOGGER_DST_CHILD";

        if env::var_os(CHILD_ENV).is_some() {
            let timer = LoggerTimer::new(LoggerTimestampOptions::default());
            assert_eq!(timer.offset_at(datetime!(2026-01-15 12:00 UTC)), offset!(-5));
            assert_eq!(timer.offset_at(datetime!(2026-07-15 12:00 UTC)), offset!(-4));

            // The local timer fills the shared cache first, so the UTC timer must not reuse its entry.
            let before = utc_seconds_now().unwrap();
            let local = format(LoggerTimestampOptions::default()).unwrap();
            let utc = format(LoggerTimestampOptions::default().with_time_zone(LoggerTimeZone::Utc)).unwrap();
            let after = utc_seconds_now().unwrap();
            assert_ne!(local[..before.len()], utc[..before.len()]);
            assert!(utc.starts_with(&before) || utc.starts_with(&after), "{utc:?}");
            return;
        }

        let output = process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "logger::timer::tests::local_offset_follows_daylight_saving"])
            .env(CHILD_ENV, "1")
            // A POSIX rule string, so the test does not depend on installed time zone data.
            .env("TZ", "EST5EDT,M3.2.0,M11.1.0")
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        // Also fails if a rename makes the child run no test at all.
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
    }
}
