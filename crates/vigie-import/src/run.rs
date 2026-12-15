//! The import itself (spec §6.1, §6.2): the bundle checked, then one `BEGIN IMMEDIATE` transaction that clears what a
//! `replace` replaces, copies every table by its rule, runs the dry run's checks (counts, integrity, the 12 reads) and
//! commits only when every one passes. The dry run is the same code on a temporary database that is deleted after;
//! a real import is the same code on `vigie.db`. Its files are written after the commit.

use std::path::Path;

use rusqlite::OptionalExtension as _;
use serde_json::{Map, Value};
use vigie_core::Error;
use vigie_core::json::js_number;
use vigie_db::Db;
use vigie_hooks::events::IMPORTED_TS;
use vigie_store::generation;
use vigie_store::reset::backup_path;

use crate::bundle::Bundle;
use crate::files::{self, Target};
use crate::report::{FileCopy, ImportError, Report, SourceFacts};
use crate::{checks, reads, shape, source, tables};

/// A bundle unpacked and checked against the importer's expectations: ready to be run on a database.
#[derive(Debug)]
pub struct Prepared {
    bundle: Bundle,
    source: rusqlite::Connection,
    report: Report,
}

/// Unpack the tar at `tar_path`, check its manifest, its snapshot's schema shape and that no other workspace holds
/// rows: a bad bundle is [`ImportError::Bad`], the others [`ImportError::Refused`] with what they found.
pub fn prepare(tar_path: &Path, target: Target<'_>) -> Result<Prepared, ImportError> {
    let bundle = Bundle::open(tar_path, target.state.path())?;
    let (source, version) = source::open(&bundle.db)?;
    if version != bundle.manifest.user_version {
        return Err(ImportError::Bad(format!(
            "state.db is at user_version {version}, manifest.json says {}",
            bundle.manifest.user_version
        )));
    }
    let mut report = Report {
        workspace: bundle.manifest.workspace.clone(),
        source: SourceFacts {
            user_version: version,
            sha256: bundle.sha256(),
            taken_ts: bundle.manifest.taken_ts,
        },
        ..Report::default()
    };
    let mismatches = shape::check(&source)?;
    if !mismatches.is_empty() {
        let why = shape::describe(&mismatches);
        report.schema = mismatches;
        return Err(ImportError::Refused(Box::new(report.refused(why))));
    }
    let foreign = source::foreign_rows(&source, &bundle.manifest.workspace)?;
    if !foreign.is_empty() {
        let tables: Vec<String> = foreign
            .iter()
            .map(|f| format!("{} {} {}", f.workspace, f.table, f.rows))
            .collect();
        let why = format!(
            "workspaces other than {} hold rows ({}): merging two inboxes is not supported",
            bundle.manifest.workspace,
            tables.join("; ")
        );
        report.workspaces = foreign;
        return Err(ImportError::Refused(Box::new(report.refused(why))));
    }
    Ok(Prepared {
        bundle,
        source,
        report,
    })
}

/// How a run ends inside the transaction: a check failed (rolled back, the report kept) or a real error.
enum Abort {
    Failed(Box<Report>),
    Error(Error),
}

impl From<rusqlite::Error> for Abort {
    fn from(e: rusqlite::Error) -> Abort {
        Abort::Error(Error::from(e))
    }
}

impl From<Error> for Abort {
    fn from(e: Error) -> Abort {
        Abort::Error(e)
    }
}

fn set_meta(conn: &rusqlite::Connection, key: &str, value: &str) -> Result<(), Error> {
    conn.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2",
        [key, value],
    )?;
    Ok(())
}

impl Prepared {
    /// The bundle's workspace.
    pub fn workspace(&self) -> &str {
        &self.bundle.manifest.workspace
    }

    /// Write only the files the host's preflight needs ([`files::CONFIG_ONLY`]), now; `vigie.db` and every other
    /// file are untouched, so the host's own import later runs as on a fresh Vigie. The bundle is checked as for an
    /// import.
    pub fn config_only(&self, target: Target<'_>) -> Result<Report, ImportError> {
        let mut report = self.report.clone();
        report.config_only = true;
        let plan = files::plan(&self.bundle, target)?.config_only();
        report.files.clone_from(&plan.files);
        report.notes.extend(plan.notes.iter().cloned());
        plan.install()?;
        report.passed();
        Ok(report)
    }

    /// Run into a temporary database under the state dir, check, and delete it: nothing of Vigie is touched. 200
    /// ([`Ok`]) only when every check passes.
    pub fn dry_run(&self, target: Target<'_>, now: f64) -> Result<Report, ImportError> {
        let dir = tempfile::Builder::new()
            .prefix("vigie-dry-run-")
            .tempdir_in(target.state.path())
            .map_err(|e| Error::io(target.state.path(), &e))?;
        let db = Db::open(&dir.path().join("vigie.db"), target.env)?;
        self.apply(&db, true, false, target, now)
    }

    /// Import into `db`, Vigie's own: refused (409) when it holds rows and `replace` is not set; with it, `vigie.db`
    /// is backed up first and the tables the import owns are cleared. Every check runs before the commit.
    pub fn import(
        &self,
        db: &Db,
        replace: bool,
        target: Target<'_>,
        now: f64,
    ) -> Result<Report, ImportError> {
        self.apply(db, false, replace, target, now)
    }

    fn apply(
        &self,
        db: &Db,
        dry_run: bool,
        replace: bool,
        target: Target<'_>,
        now: f64,
    ) -> Result<Report, ImportError> {
        let mut report = self.report.clone();
        report.dry_run = dry_run;
        report.replace = replace;
        let plan = files::plan(&self.bundle, target)?;
        report.files.clone_from(&plan.files);
        report.notes.extend(plan.notes.iter().cloned());
        if !dry_run {
            if replace {
                let backup = back_up(db, target)?;
                report.files.push(backup);
            } else {
                let held = tables::non_empty(db.conn())?;
                if !held.is_empty() {
                    let listed: Vec<String> =
                        held.iter().map(|(t, n)| format!("{t} {n}")).collect();
                    let why = format!(
                        "vigie.db is not empty ({}): import with replace to back it up and start over",
                        listed.join(", ")
                    );
                    report.non_empty = held
                        .into_iter()
                        .map(|(table, rows)| crate::report::NonEmpty { table, rows })
                        .collect();
                    return Err(ImportError::Refused(Box::new(report.refused(why))));
                }
            }
            let paused: i64 =
                db.conn()
                    .query_row("SELECT count(*) FROM scout_pauses", [], |row| row.get(0))?;
            if paused == 0 {
                report.notes.push(
                    "no scout pause was held during the import: a scan may have run beside it"
                        .to_owned(),
                );
            }
        }
        let home = self.workspace();
        if self
            .source
            .query_row(
                "SELECT 1 FROM workspaces WHERE key = ?1",
                [home],
                |_| Ok(()),
            )
            .optional()?
            .is_none()
        {
            report.notes.push(format!(
                "the snapshot has no workspaces row for {home}: models.default and replies.model are not written"
            ));
        }
        let outcome = db.tx(|conn| -> Result<Report, Abort> {
            if replace {
                tables::clear(conn)?;
            }
            conn.pragma_update(None, "defer_foreign_keys", true)?;
            report.tables = tables::copy_all(&self.source, conn, home, now)?;
            report.behaviour =
                reads::compare(db, &self.bundle.expected, self.bundle.manifest.taken_ts)?;
            report
                .tables
                .push(tables::record_proposals(&self.source, conn, home, now)?);
            for t in report.tables.iter().filter(|t| t.skipped > 0) {
                report.notes.push(if t.table == "todo_proposals" {
                    format!(
                        "todo_proposals: {} row(s) not recorded: a to-do already holds their id or their text",
                        t.skipped
                    )
                } else {
                    format!(
                        "{}: {} row(s) point at a to-do the snapshot does not hold: skipped",
                        t.table, t.skipped
                    )
                });
            }
            report.integrity = checks::run(conn)?;
            let passed = report.tables.iter().all(|t| t.ok)
                && report.integrity.iter().all(|c| c.ok)
                && report.behaviour.iter().all(|r| r.ok);
            if !passed {
                let why = report
                    .first_failure()
                    .unwrap_or_else(|| "a check failed".to_owned());
                return Err(Abort::Failed(Box::new(
                    report.clone().refused(format!("a check failed: {why}")),
                )));
            }
            report.passed();
            let mut counts = Map::new();
            for t in &report.tables {
                counts.insert(t.table.clone(), Value::from(t.imported));
            }
            set_meta(conn, tables::WORKSPACE_KEY, home)?;
            set_meta(conn, tables::SHA256_KEY, &self.bundle.sha256())?;
            set_meta(
                conn,
                tables::USER_VERSION_KEY,
                &self.bundle.manifest.user_version.to_string(),
            )?;
            set_meta(
                conn,
                tables::COUNTS_KEY,
                &vigie_core::json::stringify(&Value::Object(counts)),
            )?;
            set_meta(conn, IMPORTED_TS, &js_number(now))?;
            generation::bump(conn)?;
            Ok(report)
        });
        match outcome {
            Ok(report) => {
                if !dry_run {
                    plan.install().map_err(|e| {
                        ImportError::Core(Error::internal(format!(
                            "the database was imported, but a file could not be written: {}",
                            e.message()
                        )))
                    })?;
                }
                Ok(report)
            }
            Err(Abort::Failed(report)) => Err(ImportError::Refused(report)),
            Err(Abort::Error(e)) => Err(ImportError::Core(e)),
        }
    }
}

/// `vigie.db.backup` (then `-2`, …) beside the db: a snapshot of the whole database, 0600 from its first byte. SQLite
/// writes it inside a fresh 0700 directory beside the db; it is made 0600 there, then linked into place, which never
/// overwrites.
fn back_up(db: &Db, target: Target<'_>) -> Result<FileCopy, Error> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = backup_path(&target.state.db_file());
    let parent = target.state.path();
    let staging = tempfile::Builder::new()
        .prefix(".vacuum.")
        .tempdir_in(parent)
        .map_err(|e| Error::io(parent, &e))?;
    let staged = staging.path().join("copy.db");
    db.conn()
        .execute("VACUUM INTO ?", [staged.display().to_string()])?;
    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| Error::io(&staged, &e))?;
    std::fs::hard_link(&staged, &path).map_err(|e| Error::io(&path, &e))?;
    let bytes = std::fs::metadata(&path)
        .map_err(|e| Error::io(&path, &e))?
        .len();
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    Ok(FileCopy {
        path: format!("state/{name}"),
        bytes,
        action: "write".to_owned(),
    })
}

/// The dry run of the bundle at `tar_path`: [`prepare`], then [`Prepared::dry_run`].
pub fn dry_run(tar_path: &Path, target: Target<'_>, now: f64) -> Result<Report, ImportError> {
    prepare(tar_path, target)?.dry_run(target, now)
}

/// The config-only import of the bundle at `tar_path`: [`prepare`], then [`Prepared::config_only`].
pub fn config_only(tar_path: &Path, target: Target<'_>) -> Result<Report, ImportError> {
    prepare(tar_path, target)?.config_only(target)
}

/// The import of the bundle at `tar_path` into `db`: [`prepare`], then [`Prepared::import`].
pub fn import(
    db: &Db,
    tar_path: &Path,
    replace: bool,
    target: Target<'_>,
    now: f64,
) -> Result<Report, ImportError> {
    prepare(tar_path, target)?.import(db, replace, target, now)
}
