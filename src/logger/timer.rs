use std::{
    cell::RefCell,
    fmt,
    io::Write as _,
    sync::Arc,
    time::{
        SystemTime,
        UNIX_EPOCH,
    },
};

use jiff::{
    Timestamp,
    tz::TimeZone,
};
use tracing_subscriber::fmt::{
    format::Writer,
    time::FormatTime,
};

use super::options::{
    LoggerTimeZone,
    LoggerTimestampOptions,
};

const OFFSET_LEN: usize = "+00:00".len();
const MAX_TIMESTAMP_LEN: usize = "-9999-12-31 23:59:59.999999+00:00".len();

thread_local! {
    static SECONDS_CACHE: RefCell<Option<SecondsCache>> = const { RefCell::new(None) };
}

#[derive(Debug, Clone)]
pub(super) struct LoggerTimer {
    include_offset: bool,
    time_zone: Arc<TimeZone>,
}

impl LoggerTimer {
    pub(super) fn new(options: LoggerTimestampOptions) -> Self {
        Self {
            include_offset: options.include_offset,
            // Jiff can log during system zone discovery. Resolve it before formatting any events.
            time_zone: Arc::new(match options.time_zone {
                LoggerTimeZone::Local => TimeZone::system(),
                LoggerTimeZone::Utc => TimeZone::UTC,
            }),
        }
    }
}

impl FormatTime for LoggerTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let unix_seconds = now.as_secs();

        SECONDS_CACHE.with_borrow_mut(|cache| {
            let entry = match cache {
                Some(entry) if entry.unix_seconds == unix_seconds && entry.time_zone == self.time_zone => entry,
                slot => slot.insert(SecondsCache::new(unix_seconds, &self.time_zone)?),
            };

            entry.write(w, now.subsec_micros(), self.include_offset)
        })
    }
}

struct SecondsCache {
    unix_seconds: u64,
    time_zone: Arc<TimeZone>,
    bytes: [u8; MAX_TIMESTAMP_LEN],
    fraction_start: usize,
}

impl SecondsCache {
    fn new(unix_seconds: u64, time_zone: &Arc<TimeZone>) -> anyhow::Result<Self, fmt::Error> {
        let seconds = i64::try_from(unix_seconds).map_err(|_| fmt::Error)?;
        let timestamp = Timestamp::from_second(seconds).map_err(|_| fmt::Error)?;
        let offset = time_zone.to_offset(timestamp);
        let dt = offset.to_datetime(timestamp);
        let mut bytes = [0; MAX_TIMESTAMP_LEN];
        let mut remaining = bytes.as_mut_slice();
        write!(
            remaining,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        )
        .map_err(|_| fmt::Error)?;

        let fraction_start = MAX_TIMESTAMP_LEN - remaining.len();
        let seconds = offset.seconds();
        let sign = if seconds < 0 { '-' } else { '+' };
        let minutes = seconds.unsigned_abs() / 60;
        write!(&mut remaining[6..], "{sign}{:02}:{:02}", minutes / 60, minutes % 60).map_err(|_| fmt::Error)?;

        Ok(Self {
            unix_seconds,
            time_zone: Arc::clone(time_zone),
            bytes,
            fraction_start,
        })
    }

    fn write(&mut self, w: &mut Writer<'_>, mut micros: u32, include_offset: bool) -> fmt::Result {
        let fraction = &mut self.bytes[self.fraction_start..self.fraction_start + 6];
        for digit in fraction.iter_mut().rev() {
            *digit = b'0' + (micros % 10) as u8;
            micros /= 10;
        }

        let end = self.fraction_start + 6 + if include_offset { OFFSET_LEN } else { 0 };
        w.write_str(str::from_utf8(&self.bytes[..end]).map_err(|_| fmt::Error)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIMESTAMP_SHAPE: &str = "0000-00-00 00:00:00.000000";

    fn format(options: LoggerTimestampOptions) -> anyhow::Result<String, fmt::Error> {
        let mut output = String::new();
        LoggerTimer::new(options).format_time(&mut Writer::new(&mut output))?;
        Ok(output)
    }

    fn has_timestamp_shape(value: &str) -> bool {
        value.len() == TIMESTAMP_SHAPE.len()
            && value.bytes().zip(TIMESTAMP_SHAPE.bytes()).all(|(byte, expected)| {
                if expected == b'0' {
                    byte.is_ascii_digit()
                } else {
                    byte == expected
                }
            })
    }

    fn utc_seconds_now() -> String {
        Timestamp::now().strftime("%Y-%m-%d %H:%M:%S.").to_string()
    }

    #[test]
    fn default_format_has_no_offset() -> anyhow::Result<(), fmt::Error> {
        let output = format(LoggerTimestampOptions::default())?;
        assert!(has_timestamp_shape(&output), "{output:?}");
        Ok(())
    }

    #[test]
    fn utc_formats_with_and_without_offset() -> anyhow::Result<(), fmt::Error> {
        let utc = LoggerTimestampOptions::default().with_time_zone(LoggerTimeZone::Utc);
        for (include_offset, suffix) in [(false, ""), (true, "+00:00")] {
            let before = utc_seconds_now();
            let output = format(utc.with_include_offset(include_offset))?;
            let after = utc_seconds_now();
            let (plain, actual_suffix) = output.split_at(TIMESTAMP_SHAPE.len());
            assert_eq!(actual_suffix, suffix, "{output:?}");
            assert!(has_timestamp_shape(plain), "{output:?}");
            let seconds = &plain[..before.len()];
            assert!(
                (before.as_str()..=after.as_str()).contains(&seconds),
                "{output:?} not in {before:?}..{after:?}"
            );
        }

        Ok(())
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn local_offset_follows_daylight_saving() {
        use std::{
            env,
            process,
        };

        const CHILD_ENV: &str = "KIKIUTILS_LOGGER_DST_CHILD";

        if env::var_os(CHILD_ENV).is_some() {
            let timer = LoggerTimer::new(LoggerTimestampOptions::default());
            for (instant, micros, expected) in [
                ("2026-03-08T05:29:59Z", 999_999, "2026-03-08 01:59:59.999999-03:30"),
                ("2026-03-08T05:30:00Z", 1, "2026-03-08 03:00:00.000001-02:30"),
            ] {
                let seconds = instant.parse::<Timestamp>().unwrap().as_second().try_into().unwrap();
                let mut entry = SecondsCache::new(seconds, &timer.time_zone).unwrap();
                let mut output = String::new();
                entry.write(&mut Writer::new(&mut output), micros, true).unwrap();
                assert_eq!(output, expected);
            }

            // The local timer fills the shared cache first, so the UTC timer must not reuse its entry.
            let options = LoggerTimestampOptions::default().with_include_offset(true);
            let local = format(options).unwrap();
            let before = utc_seconds_now();
            let utc = format(options.with_time_zone(LoggerTimeZone::Utc)).unwrap();
            let after = utc_seconds_now();
            assert!(local.ends_with(":30"), "{local:?}");
            assert!(utc.ends_with("+00:00"), "{utc:?}");
            let utc_seconds = &utc[..before.len()];
            assert!((before.as_str()..=after.as_str()).contains(&utc_seconds), "{utc:?}");
            return;
        }

        let output = process::Command::new(env::current_exe().unwrap())
            .args(["--exact", "logger::timer::tests::local_offset_follows_daylight_saving"])
            .env(CHILD_ENV, "1")
            // A POSIX rule string, so the test does not depend on installed time zone data.
            .env("TZ", "NST3:30NDT,M3.2.0,M11.1.0")
            .output()
            .unwrap();

        let stdout = String::from_utf8_lossy(&output.stdout);
        // Also fails if a rename makes the child run no test at all.
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
    }
}
