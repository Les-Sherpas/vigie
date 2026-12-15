//! The daily sealed backup (spec §1.6): `vigie-<date>.tar.age` in `backup.dir` (default `state/backups`), the newest
//! `backup.keep` (14) kept. The tar holds a `VACUUM INTO` snapshot of the db as `state/vigie.db` (integrity-checked
//! before it is archived), the config files as `config/…` and the state files as `state/…`; it is sealed to
//! `age.recipient`, so only the identity file opens it. Nothing is written to its final name until the sealed file is
//! whole: a failed run leaves the earlier backups and no partial one.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use vigie_channels::BoxFuture;
use vigie_core::config::Config;
use vigie_core::iso::timestamp;
use vigie_core::state::{FILE_MODE, private_dir};
use vigie_core::{ConfigDir, Env, Error, StateDir};
use vigie_scout::row::ScheduleRow;
use vigie_scout::scheduler::{Action, ActionCtx};

/// A backup's name is `vigie-<UTC date>.tar.age`.
pub const PREFIX: &str = "vigie-";
pub const SUFFIX: &str = ".tar.age";

/// Where `backup.dir` puts the backups when it is null, under the state dir.
pub const DEFAULT_DIR: &str = "backups";

/// The config files a backup holds, by name in the config dir.
pub const CONFIG_FILES: [&str; 3] = ["vigie.json", "channels.json", "mcp.json"];

/// The state files a backup holds, by name in the state dir: the tokens and keys, the MCP logins, the scouts' pacing
/// and logs, the notification log and its cursor.
pub const STATE_FILES: [&str; 9] = [
    "service-token.sha256",
    "cli-token",
    "webhook-key",
    "mimic-key",
    "mcp-auth.json",
    "slack-pace.json",
    "slack-prefilter.jsonl",
    "ntfy-log.jsonl",
    "ntfy-cursor",
];

/// The state directories a backup holds, whole: the Slack thread cache and the judge failure counters.
pub const STATE_DIRS: [&str; 2] = ["slack-threads", "scout-failing"];

/// What one run left.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backup {
    pub file: PathBuf,
    pub bytes: u64,
    /// What the archive holds, by its path in the tar.
    pub parts: Vec<String>,
    /// The names of the older backups the run removed.
    pub pruned: Vec<String>,
}

impl Backup {
    /// `{file, bytes, parts, pruned}`: the route's answer.
    pub fn json(&self) -> Value {
        json!({
            "file": self.file.to_string_lossy(),
            "bytes": self.bytes,
            "parts": self.parts,
            "pruned": self.pruned,
        })
    }

    /// The one line a firing records as its row's last result.
    pub fn line(&self) -> String {
        format!(
            "ok {} {} B, pruned {}",
            self.file
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
            self.bytes,
            self.pruned.len()
        )
    }
}

/// `vigie-2026-12-06.tar.age`: the UTC date of `now`.
pub fn backup_name(now: f64) -> Result<String, Error> {
    let at = timestamp(now.floor())
        .ok_or_else(|| Error::internal(format!("backup: {now} is no point in time")))?;
    Ok(format!("{PREFIX}{}{SUFFIX}", at.strftime("%Y-%m-%d")))
}

/// Whether `name` is a backup's: `vigie-` and a `YYYY-MM-DD` date and `.tar.age`.
fn is_backup_name(name: &str) -> bool {
    let Some(date) = name
        .strip_prefix(PREFIX)
        .and_then(|rest| rest.strip_suffix(SUFFIX))
    else {
        return false;
    };
    date.len() == 10
        && date.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// The directory the backups go to: `backup.dir` (a relative one is under the state dir), else `state/backups`.
pub fn backup_dir(state: &StateDir, config: &Config) -> PathBuf {
    match config.backup.dir.as_deref().filter(|dir| !dir.is_empty()) {
        Some(dir) => state.path().join(dir),
        None => state.path().join(DEFAULT_DIR),
    }
}

/// The backups in `dir` beyond the newest `keep` removed (at least one stays: a run never prunes the backup it just
/// wrote); their names, newest first. Names that are not a backup's are left alone.
pub fn prune(dir: &Path, keep: u32) -> Result<Vec<String>, Error> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map_err(|e| Error::io(dir, &e))?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_backup_name(name))
        .collect();
    names.sort_unstable_by(|a, b| b.cmp(a));
    let keep = usize::try_from(keep.max(1)).unwrap_or(usize::MAX);
    let old = names.split_off(keep.min(names.len()));
    for name in &old {
        let path = dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            // A concurrent run (`vigie backup` beside the schedule) pruned it first.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&path, &e)),
        }
    }
    Ok(old)
}

/// `PRAGMA integrity_check` on a file, read-only: `ok` when sound.
fn integrity(path: &Path) -> Result<String, Error> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    Ok(conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?)
}

/// An online copy of the live (WAL) db into one self-contained file, integrity-checked: `VACUUM INTO` reads the source's
/// committed snapshot, waiting out a writer's brief lock.
fn sqlite_copy(src: &Path, dst: &Path) -> Result<(), Error> {
    {
        let conn = Connection::open_with_flags(
            src,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute("VACUUM INTO ?1", [dst.to_string_lossy()])?;
    }
    {
        // No -wal/-shm beside the copy once it is opened.
        let conn = Connection::open(dst)?;
        conn.query_row("PRAGMA journal_mode=DELETE", [], |_| Ok(()))?;
    }
    let result = integrity(dst)?;
    if result != "ok" {
        return Err(Error::internal(format!(
            "backup: integrity_check on the copy of {}: {result}",
            src.display()
        )));
    }
    Ok(())
}

/// `from` as one file `to`: sealed to `to_recipient`, binary age v1, streamed.
fn seal_file(to_recipient: &str, from: &Path, to: &Path) -> Result<(), Error> {
    #[expect(
        deprecated,
        reason = "the host recipient is an existing X25519 key shared with sops and age-encryption; an age::pq recipient would not open its files"
    )]
    let parsed = age::x25519::Recipient::from_str(to_recipient)
        .map_err(|e| Error::refused(format!("{to_recipient} is no age recipient: {e}")))?;
    let parsed: &dyn age::Recipient = &parsed;
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(parsed)).map_err(Error::internal)?;
    let mut source = BufReader::new(File::open(from).map_err(|e| Error::io(from, &e))?);
    let sink = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(to)
        .map_err(|e| Error::io(to, &e))?;
    let mut writer = encryptor
        .wrap_output(BufWriter::new(sink))
        .map_err(|e| Error::io(to, &e))?;
    std::io::copy(&mut source, &mut writer).map_err(|e| Error::io(to, &e))?;
    // On disk before the rename: a crash then never leaves a truncated backup under its final name.
    writer
        .finish()
        .and_then(|inner| {
            inner
                .into_inner()
                .map_err(std::io::IntoInnerError::into_error)
        })
        .and_then(|file| file.sync_all())
        .map_err(|e| Error::io(to, &e))
}

/// A `.scratch.*` dir untouched this long is a run that died (killed, power lost) before it could remove its plaintext;
/// a younger one may be a concurrent run's.
const SCRATCH_STALE: std::time::Duration = std::time::Duration::from_secs(3600);

/// Remove the scratch dirs runs that died left in `dir`: their tar and db copy are plaintext. A failure is logged.
fn remove_stale_scratch(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(".scratch.") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= SCRATCH_STALE);
        if stale && let Err(e) = std::fs::remove_dir_all(entry.path()) {
            tracing::warn!("backup: {} not removed: {e}", entry.path().display());
        }
    }
}

/// The archive of the snapshot `db_copy`, the config files and the state files, at `plain`: what it holds.
fn tar_parts(
    plain: &Path,
    db_copy: &Path,
    state: &StateDir,
    config_dir: &ConfigDir,
) -> Result<Vec<String>, Error> {
    let file = File::create(plain).map_err(|e| Error::io(plain, &e))?;
    let mut tar = tar::Builder::new(BufWriter::new(file));
    tar.follow_symlinks(false);
    let at = |e: std::io::Error| Error::io(plain, &e);
    let mut parts = vec!["state/vigie.db".to_owned()];
    tar.append_path_with_name(db_copy, "state/vigie.db")
        .map_err(at)?;
    for name in CONFIG_FILES {
        let path = config_dir.path().join(name);
        if path.is_file() {
            tar.append_path_with_name(&path, format!("config/{name}"))
                .map_err(at)?;
            parts.push(format!("config/{name}"));
        }
    }
    for name in STATE_FILES {
        let path = state.path().join(name);
        if path.is_file() {
            tar.append_path_with_name(&path, format!("state/{name}"))
                .map_err(at)?;
            parts.push(format!("state/{name}"));
        }
    }
    for name in STATE_DIRS {
        let path = state.path().join(name);
        if path.is_dir() {
            tar.append_dir_all(format!("state/{name}"), &path)
                .map_err(at)?;
            parts.push(format!("state/{name}"));
        }
    }
    tar.into_inner()
        .and_then(|mut inner| inner.flush())
        .map_err(at)?;
    Ok(parts)
}

/// One backup, stamped `now`: snapshot `db_file`, archive it with the config and state files, seal the archive to
/// `config.age.recipient`, write it into the backup dir under its date's name (a second run the same day replaces the
/// first), then prune. All of it is sync I/O.
pub fn run_backup(
    db_file: &Path,
    state: &StateDir,
    config_dir: &ConfigDir,
    config: &Config,
    now: f64,
) -> Result<Backup, Error> {
    let dir = backup_dir(state, config);
    if !dir.exists() {
        private_dir(&dir)?;
    }
    remove_stale_scratch(&dir);
    let name = backup_name(now)?;
    let scratch = tempfile::Builder::new()
        .prefix(".scratch.")
        .tempdir_in(&dir)
        .map_err(|e| Error::io(&dir, &e))?;
    let db_copy = scratch.path().join("vigie.db");
    sqlite_copy(db_file, &db_copy)?;
    let plain = scratch.path().join("archive.tar");
    let parts = tar_parts(&plain, &db_copy, state, config_dir)?;
    let sealed = scratch.path().join("archive.tar.age");
    seal_file(&config.age.recipient, &plain, &sealed)?;
    let file = dir.join(&name);
    std::fs::rename(&sealed, &file).map_err(|e| Error::io(&file, &e))?;
    let bytes = std::fs::metadata(&file)
        .map_err(|e| Error::io(&file, &e))?
        .len();
    let pruned = prune(&dir, config.backup.keep)?;
    Ok(Backup {
        file,
        bytes,
        parts,
        pruned,
    })
}

/// [`run_backup`] on the blocking pool, with the state dir, config dir and settings `env` names.
pub async fn backup_now(env: &Env, db_file: PathBuf, now: f64) -> Result<Backup, Error> {
    let state = StateDir::resolve(env)?;
    let config_dir = ConfigDir::resolve(env)?;
    let config = Config::load(&config_dir, env)?;
    let ran = tokio::task::spawn_blocking(move || {
        run_backup(&db_file, &state, &config_dir, &config, now)
    })
    .await
    .map_err(Error::internal)?;
    match &ran {
        Ok(out) => tracing::info!("backup: {}", out.line()),
        Err(e) => tracing::warn!("backup: FAILED: {}", e.message()),
    }
    ran
}

/// The `vigie.backup` schedule action.
#[derive(Debug, Clone, Copy, Default)]
pub struct VigieBackup;

impl Action for VigieBackup {
    fn run<'a>(&'a self, ctx: &'a ActionCtx, _row: &'a ScheduleRow) -> BoxFuture<'a, String> {
        Box::pin(async move {
            let db_file = ctx
                .db
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .path()
                .to_path_buf();
            Ok(backup_now(&ctx.env, db_file, ctx.clock.now()).await?.line())
        })
    }
}
