//! `vigied`'s log lines (spec §1.2): `tracing` events written to stderr (which launchd or systemd captures) and to
//! `state/logs/vigied.log`. The file turns over daily on the workspace's wall clock (`Europe/Paris`): yesterday's
//! becomes `vigied.log.<YYYY-MM-DD>`, and the oldest go so that 14 files stay, today's included.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::UNIX_EPOCH;

use jiff::tz::TimeZone;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;
use vigie_core::iso::{TZ, timestamp};
use vigie_core::state::FILE_MODE;
use vigie_core::{Clock, Error};

/// The current log file's name in the logs dir.
pub const LOG_FILE: &str = "vigied.log";

/// How many log files stay: today's and the 13 days before it.
pub const KEPT: usize = 14;

/// The workspace's timezone; UTC on a host without a tz database.
fn workspace_tz() -> TimeZone {
    TimeZone::get(TZ).unwrap_or(TimeZone::UTC)
}

/// The day `ts` falls on in `tz`: `YYYY-MM-DD`.
fn day_of(ts: f64, tz: &TimeZone) -> String {
    timestamp(ts).map_or_else(
        || "unknown".to_owned(),
        |stamp| {
            stamp
                .to_zoned_datetime(tz.clone())
                .strftime("%Y-%m-%d")
                .to_string()
        },
    )
}

/// The open file and the day its lines belong to.
#[derive(Debug)]
struct Current {
    day: String,
    file: Option<File>,
}

/// The daily-rotated log file, as a `tracing` writer.
#[derive(Debug)]
pub struct DailyLog {
    dir: PathBuf,
    clock: Arc<dyn Clock>,
    tz: TimeZone,
    current: Mutex<Current>,
}

impl DailyLog {
    /// The log in `dir`. An existing `vigied.log` belongs to the day it was last written, so a file left from an
    /// earlier day turns over at the first line written today.
    pub fn new(dir: &Path, clock: Arc<dyn Clock>) -> DailyLog {
        let path = dir.join(LOG_FILE);
        let tz = workspace_tz();
        let day = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map_or_else(
                || day_of(clock.now(), &tz),
                |since| day_of(since.as_secs_f64(), &tz),
            );
        DailyLog {
            dir: dir.to_path_buf(),
            clock,
            tz,
            current: Mutex::new(Current { day, file: None }),
        }
    }

    fn open(&self) -> std::io::Result<File> {
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(FILE_MODE)
            .open(self.dir.join(LOG_FILE))
    }

    /// `vigied.log` renamed to `vigied.log.<day>`, then every dated file but the newest `KEPT - 1` removed.
    fn turn_over(&self, day: &str) -> std::io::Result<()> {
        let path = self.dir.join(LOG_FILE);
        if path.exists() {
            std::fs::rename(&path, self.dir.join(format!("{LOG_FILE}.{day}")))?;
        }
        let prefix = format!("{LOG_FILE}.");
        let mut dated: Vec<String> = std::fs::read_dir(&self.dir)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix))
            .collect();
        dated.sort();
        let excess = dated.len().saturating_sub(KEPT - 1);
        for name in dated.into_iter().take(excess) {
            std::fs::remove_file(self.dir.join(name))?;
        }
        Ok(())
    }

    fn write_line(&self, buf: &[u8]) -> std::io::Result<usize> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let today = day_of(self.clock.now(), &self.tz);
        if today != current.day {
            current.file = None;
            let ended = std::mem::replace(&mut current.day, today);
            self.turn_over(&ended)?;
        }
        if current.file.is_none() {
            current.file = Some(self.open()?);
        }
        match current.file.as_mut() {
            Some(file) => file.write_all(buf).map(|()| buf.len()),
            None => Ok(0),
        }
    }
}

/// One write to the log, as `tracing`'s formatter makes one per event.
#[derive(Debug)]
pub struct DailyWriter<'a>(&'a DailyLog);

impl Write for DailyWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write_line(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for DailyLog {
    type Writer = DailyWriter<'a>;

    fn make_writer(&'a self) -> DailyWriter<'a> {
        DailyWriter(self)
    }
}

/// Install the process's subscriber: info and above, to stderr and to the daily log in `dir` (created 0700).
pub fn init(dir: &Path, clock: Arc<dyn Clock>) -> Result<(), Error> {
    vigie_core::state::private_dir(dir)?;
    tracing_subscriber::registry()
        .with(LevelFilter::INFO)
        .with(vigie_api::verb::sink::SinkLayer)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(tracing_subscriber::fmt::layer().with_writer(DailyLog::new(dir, clock)))
        .try_init()
        .map_err(Error::internal)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    use tracing_subscriber::fmt::MakeWriter as _;
    use vigie_core::FakeClock;

    use super::{DailyLog, KEPT, LOG_FILE, day_of, workspace_tz};

    const DAY: Duration = Duration::from_hours(24);

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_day_is_the_paris_wall_clock() {
        // 2027-01-15T23:30:00Z is already the 16th in Paris.
        let tz = workspace_tz();
        assert_eq!(day_of(1_800_055_800.0, &tz), "2027-01-16");
        assert_eq!(day_of(1_800_000_000.0, &tz), "2027-01-15");
    }

    #[test]
    fn the_log_turns_over_daily_and_keeps_fourteen_files() {
        let dir = tempfile::tempdir().unwrap();
        let clock = FakeClock::new(1_800_000_000.0);
        let log = DailyLog::new(dir.path(), Arc::new(clock.clone()));
        log.make_writer().write_all(b"one\n").unwrap();
        log.make_writer().write_all(b"two\n").unwrap();
        assert_eq!(names(dir.path()), [LOG_FILE]);
        let mode = std::fs::metadata(dir.path().join(LOG_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        clock.advance(DAY);
        log.make_writer().write_all(b"three\n").unwrap();
        assert_eq!(names(dir.path()), [LOG_FILE, "vigied.log.2027-01-15"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("vigied.log.2027-01-15")).unwrap(),
            "one\ntwo\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOG_FILE)).unwrap(),
            "three\n"
        );
        for _ in 0..20 {
            clock.advance(DAY);
            log.make_writer().write_all(b"x\n").unwrap();
        }
        let kept = names(dir.path());
        assert_eq!(kept.len(), KEPT);
        assert_eq!(kept[0], LOG_FILE);
        assert_eq!(kept[1], "vigied.log.2027-01-23");
        assert_eq!(kept[KEPT - 1], "vigied.log.2027-02-04");
    }

    #[test]
    fn a_file_left_from_an_earlier_day_turns_over_at_the_first_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(LOG_FILE), "old\n").unwrap();
        let modified = std::fs::metadata(dir.path().join(LOG_FILE))
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let clock = FakeClock::new(modified + 3.0 * 86_400.0);
        let log = DailyLog::new(dir.path(), Arc::new(clock));
        log.make_writer().write_all(b"new\n").unwrap();
        let rotated = format!("{LOG_FILE}.{}", day_of(modified, &workspace_tz()));
        assert_eq!(names(dir.path()), [LOG_FILE.to_owned(), rotated.clone()]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(rotated)).unwrap(),
            "old\n"
        );
    }

    #[test]
    fn an_instant_that_is_not_a_time_has_the_day_unknown() {
        assert_eq!(day_of(f64::NAN, &workspace_tz()), "unknown");
    }

    #[test]
    fn a_restart_on_the_same_day_appends_to_the_file_instead_of_turning_it_over() {
        let dir = tempfile::tempdir().unwrap();
        // The file's own modification time is the real now, so the clock must be there too.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let clock = FakeClock::new(now);
        let first = DailyLog::new(dir.path(), Arc::new(clock.clone()));
        first.make_writer().write_all(b"before\n").unwrap();
        let restarted = DailyLog::new(dir.path(), Arc::new(clock));
        restarted.make_writer().write_all(b"after\n").unwrap();
        assert_eq!(names(dir.path()), [LOG_FILE]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOG_FILE)).unwrap(),
            "before\nafter\n"
        );
    }

    #[test]
    fn a_write_reports_the_bytes_taken_and_flush_has_nothing_to_hold_back() {
        let dir = tempfile::tempdir().unwrap();
        let log = DailyLog::new(dir.path(), Arc::new(FakeClock::new(1_800_000_000.0)));
        let mut writer = log.make_writer();
        assert_eq!(writer.write(b"abc\n").unwrap(), 4);
        writer.flush().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join(LOG_FILE)).unwrap(),
            "abc\n"
        );
    }

    #[test]
    fn a_log_that_cannot_be_opened_fails_the_write_instead_of_dropping_the_line() {
        let dir = tempfile::tempdir().unwrap();
        let log = DailyLog::new(
            &dir.path().join("missing"),
            Arc::new(FakeClock::new(1_800_000_000.0)),
        );
        assert!(log.make_writer().write_all(b"lost?\n").is_err());
    }
}
