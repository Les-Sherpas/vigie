//! What an import answers (spec §6.2): per-table counts, the copied files with their sizes, the integrity and
//! behaviour checks, and, when it is refused, why. Only counts and names: never a row's content (titles and message
//! text are private).

use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;
use vigie_core::Error;

/// The snapshot the bundle carries, as its manifest and its own file say.
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
pub struct SourceFacts {
    /// The snapshot's `PRAGMA user_version`.
    pub user_version: i64,
    /// The SHA-256 of `state.db`, hex.
    pub sha256: String,
    /// When the snapshot was taken, epoch seconds: the `now` of the 12 reads.
    pub taken_ts: f64,
}

/// One table's counts: the workspace's rows in the snapshot, the rows now in Vigie, the rows skipped.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct TableCount {
    pub table: String,
    /// The home workspace's rows in the snapshot (what the rule picks).
    pub source: i64,
    /// What Vigie's table holds of them after the import.
    pub imported: i64,
    /// Rows left out because they point at a to-do the snapshot does not hold: `imported + skipped = source`.
    pub skipped: i64,
    pub ok: bool,
}

/// One file the import writes (or would write, in a dry run) and its size.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct FileCopy {
    /// Where it goes: `config/mcp.json`, `state/ntfy-cursor`, …
    pub path: String,
    pub bytes: u64,
    /// `write`, or `keep` for a file the import leaves as it is (and says why in the notes).
    pub action: String,
}

/// One integrity check's outcome.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Check {
    pub check: String,
    pub ok: bool,
    /// What it counted: a number or a word, never a row.
    pub detail: String,
}

/// One of the 12 Inbox reads: equal to the snapshot's own, or the fields that differ.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReadResult {
    pub read: String,
    pub ok: bool,
    /// Which of `total`, `counts`, `summary`, `ids` differ.
    pub differs: Vec<String>,
}

/// A source table's column that is not what the importer expects (the shapes at `user_version` 37).
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Mismatch {
    pub table: String,
    /// Empty when the whole table is missing.
    pub column: String,
    /// `table missing`, `missing`, `unexpected` or `type`.
    pub problem: String,
    pub expected: Option<String>,
    pub found: Option<String>,
}

/// Rows of a workspace other than the home one in a to-do or scout table.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct Foreign {
    pub workspace: String,
    pub table: String,
    pub rows: i64,
}

/// A table that already holds rows: why the database is not empty.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct NonEmpty {
    pub table: String,
    pub rows: i64,
}

/// The answer of `POST /v1/import`: 200 when `ok`, else the same body under 409 (with `error`).
#[derive(Debug, Clone, Default, Serialize, ToSchema)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire report's JSON flags, which the host reads by name"
)]
pub struct Report {
    pub ok: bool,
    /// Why it was refused, one line; absent when `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub dry_run: bool,
    pub replace: bool,
    /// Only the files the host's preflight needs were written ([`crate::files::CONFIG_ONLY`]): no row, no other file.
    pub config_only: bool,
    /// The home workspace the to-dos come from (`vigie.home`).
    pub workspace: String,
    pub source: SourceFacts,
    pub tables: Vec<TableCount>,
    pub files: Vec<FileCopy>,
    pub integrity: Vec<Check>,
    pub behaviour: Vec<ReadResult>,
    pub schema: Vec<Mismatch>,
    pub workspaces: Vec<Foreign>,
    pub non_empty: Vec<NonEmpty>,
    pub notes: Vec<String>,
}

impl Report {
    /// The report of a run that passed every check.
    pub fn passed(&mut self) {
        self.ok = true;
        self.error = None;
    }

    /// The report as a refusal, `why` its one line.
    #[must_use]
    pub fn refused(mut self, why: impl Into<String>) -> Report {
        self.ok = false;
        self.error = Some(why.into());
        self
    }

    /// The first failed part's words: what a refusal's `error` says when a check, not a precondition, failed.
    pub fn first_failure(&self) -> Option<String> {
        let counts = self.tables.iter().find(|t| !t.ok).map(|t| {
            format!(
                "{}: the snapshot has {} row(s), {} imported, {} skipped",
                t.table, t.source, t.imported, t.skipped
            )
        });
        let integrity = self
            .integrity
            .iter()
            .find(|c| !c.ok)
            .map(|c| format!("{}: {}", c.check, c.detail));
        let read = self
            .behaviour
            .iter()
            .find(|r| !r.ok)
            .map(|r| format!("read {} differs in {}", r.read, r.differs.join(", ")));
        counts.or(integrity).or(read)
    }

    /// The JSON the API answers and the CLI prints.
    pub fn to_json(&self) -> Result<Value, Error> {
        serde_json::to_value(self).map_err(Error::internal)
    }
}

/// Why an import did not run to its end.
#[derive(Debug)]
pub enum ImportError {
    /// The bundle is not a bundle (not a tar, a file missing, JSON that does not parse, a size or hash that does
    /// not match its manifest): 400.
    Bad(String),
    /// Refused with its report: the schema, other workspaces' rows, a non-empty database, a failed check: 409.
    Refused(Box<Report>),
    /// Anything else the core reports.
    Core(Error),
}

impl From<Error> for ImportError {
    fn from(e: Error) -> ImportError {
        ImportError::Core(e)
    }
}

impl From<rusqlite::Error> for ImportError {
    fn from(e: rusqlite::Error) -> ImportError {
        ImportError::Core(Error::from(e))
    }
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Bad(why) => write!(f, "bad bundle: {why}"),
            ImportError::Refused(report) => {
                f.write_str(report.error.as_deref().unwrap_or("refused"))
            }
            ImportError::Core(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ImportError {}
