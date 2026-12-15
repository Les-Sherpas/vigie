//! The import bundle (spec §6.1): a tar holding `state.db` (a consistent snapshot), `mcp.json`, `scout.json`, the
//! files of `state/`, `mimic-key`, `expected.json` (the 12 reference reads computed by the host's own query code on the
//! snapshot) and `manifest.json`. The tar is unpacked into a private temp dir that goes away with the [`Bundle`]; a
//! path outside the bundle's names, a link or a device is refused, and the snapshot's SHA-256 and every size the
//! manifest lists must match.
//!
//! `manifest.json`:
//! `{"workspace": "<W>", "user_version": 37, "sha256": "<hex of state.db>", "taken_ts": <epoch seconds>,
//!   "files": {"state.db": <bytes>, "mcp.json": <bytes>, "state/ntfy-cursor": <bytes>, …},
//!   "mimic": {"url": "http://localhost:8787"}}`.
//!
//! `expected.json`: `{"reads": [{"name": <one of reads::NAMES>, "query": {"q": "<words>"}, "total": <n>,
//!   "counts": {…}, "summary": {…}, "ids": ["<id>", …]}, …]}`, one entry per name of [`crate::reads::NAMES`]; `query.q`
//! carries the words of the `q-*` reads and nothing else of `query` is read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use vigie_core::Error;

use crate::reads::{NAMES, takes_words};
use crate::report::ImportError;

/// The most one unpacked bundle may hold: the same cap the request body is read under.
pub const BUNDLE_MAX: u64 = 1 << 30;

/// `manifest.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    /// The home workspace W (`vigie.home`) whose rows are imported.
    pub workspace: String,
    /// The snapshot's `user_version`.
    pub user_version: i64,
    /// The SHA-256 of `state.db`, hex.
    pub sha256: String,
    /// When the snapshot was taken, epoch seconds.
    pub taken_ts: f64,
    /// The size of each file of the bundle, by its path in the tar.
    #[serde(default)]
    pub files: BTreeMap<String, u64>,
    #[serde(default)]
    pub mimic: Option<MimicManifest>,
}

/// Where Mimic answers for the snapshot's host.
#[derive(Debug, Clone, Deserialize)]
pub struct MimicManifest {
    pub url: Option<String>,
}

/// One entry of `expected.json`: what the host's query code read on the snapshot.
#[derive(Debug, Clone)]
pub struct ExpectedRead {
    pub name: String,
    /// The words of a `q-*` read.
    pub q: Option<String>,
    pub total: Value,
    pub counts: Value,
    pub summary: Value,
    pub ids: Value,
}

/// An unpacked bundle.
#[derive(Debug)]
pub struct Bundle {
    pub manifest: Manifest,
    /// `state.db`, in the bundle's temp dir.
    pub db: PathBuf,
    pub expected: Vec<ExpectedRead>,
    pub mcp_json: Option<Vec<u8>>,
    pub scout_json: Option<Vec<u8>>,
    pub mimic_key: Option<Vec<u8>>,
    /// The files of `state/`, by their path under it (`ntfy-cursor`, `scout-failing/<W-key>~slack.json`, …).
    pub state_files: Vec<(String, Vec<u8>)>,
    /// Entries of the tar the import does not read.
    pub ignored: usize,
    _dir: TempDir,
}

fn bad(why: impl Into<String>) -> ImportError {
    ImportError::Bad(why.into())
}

/// The entry's path as the bundle writes it (`state/ntfy-cursor`): only plain names, never `..` or a root.
fn name_of(path: &Path) -> Result<String, ImportError> {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(
                part.to_str()
                    .ok_or_else(|| bad("an entry's name is not UTF-8"))?
                    .to_owned(),
            ),
            _ => {
                return Err(bad(format!(
                    "unsafe path in the bundle: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Whether the file of `state/` is one the import carries over: the named files, `slack-threads/` and
/// `scout-failing/` (the files there are picked by their name later).
fn carried(rel: &str) -> bool {
    match rel.split_once('/') {
        None => matches!(
            rel,
            "slack-pace.json" | "slack-prefilter.jsonl" | "ntfy-log.jsonl" | "ntfy-cursor"
        ),
        Some(("slack-threads" | "scout-failing", file)) => !file.is_empty() && !file.contains('/'),
        Some(_) => false,
    }
}

fn parse<T: for<'de> Deserialize<'de>>(bytes: &[u8], what: &str) -> Result<T, ImportError> {
    serde_json::from_slice(bytes).map_err(|e| bad(format!("{what} is not what it should be: {e}")))
}

impl Bundle {
    /// Unpack the tar at `tar_path` into a temp dir under `parent`, check it against its manifest.
    pub fn open(tar_path: &Path, parent: &Path) -> Result<Bundle, ImportError> {
        let dir = tempfile::Builder::new()
            .prefix("vigie-import-")
            .tempdir_in(parent)
            .map_err(|e| Error::io(parent, &e))?;
        let file = std::fs::File::open(tar_path).map_err(|e| Error::io(tar_path, &e))?;
        let mut archive = tar::Archive::new(file);
        let entries = archive
            .entries()
            .map_err(|e| bad(format!("not a tar archive: {e}")))?;
        let db = dir.path().join("state.db");
        let mut sha = None;
        let mut seen = BTreeSet::new();
        let mut manifest = None;
        let mut expected = None;
        let mut mcp_json = None;
        let mut scout_json = None;
        let mut mimic_key = None;
        let mut state_files = Vec::new();
        let mut ignored = 0_usize;
        let mut total = 0_u64;
        let mut sizes: BTreeMap<String, u64> = BTreeMap::new();
        for entry in entries {
            let mut entry = entry.map_err(|e| bad(format!("not a tar archive: {e}")))?;
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                continue;
            }
            if !kind.is_file() {
                return Err(bad("the bundle holds an entry that is not a plain file"));
            }
            let name = name_of(
                &entry
                    .path()
                    .map_err(|e| bad(format!("an entry's path: {e}")))?,
            )?;
            total = total.saturating_add(entry.size());
            if total > BUNDLE_MAX {
                return Err(bad("the bundle is larger than it may be"));
            }
            sizes.insert(name.clone(), entry.size());
            let rel = name.strip_prefix("state/").filter(|rel| carried(rel));
            let known = matches!(
                name.as_str(),
                "state.db"
                    | "manifest.json"
                    | "expected.json"
                    | "mcp.json"
                    | "scout.json"
                    | "mimic-key"
            ) || rel.is_some();
            if !known {
                ignored += 1;
                continue;
            }
            if !seen.insert(name.clone()) {
                return Err(bad(format!("{name} is in the bundle twice")));
            }
            if name == "state.db" {
                let mut out = std::fs::File::create(&db).map_err(|e| Error::io(&db, &e))?;
                let mut hasher = Sha256::new();
                let mut buf = vec![0_u8; 64 * 1024];
                loop {
                    let n = entry
                        .read(&mut buf)
                        .map_err(|e| bad(format!("state.db could not be read: {e}")))?;
                    if n == 0 {
                        break;
                    }
                    let chunk = buf.get(..n).unwrap_or_default();
                    hasher.update(chunk);
                    out.write_all(chunk).map_err(|e| Error::io(&db, &e))?;
                }
                out.sync_all().map_err(|e| Error::io(&db, &e))?;
                sha = Some(hasher.finalize().iter().fold(String::new(), |mut hex, b| {
                    use std::fmt::Write as _;
                    let _ = write!(hex, "{b:02x}");
                    hex
                }));
                continue;
            }
            let mut bytes = Vec::new();
            entry
                .read_to_end(&mut bytes)
                .map_err(|e| bad(format!("{name} could not be read: {e}")))?;
            match (name.as_str(), rel) {
                ("manifest.json", _) => {
                    manifest = Some(parse::<Manifest>(&bytes, "manifest.json")?);
                }
                ("expected.json", _) => expected = Some(expected_reads(&bytes)?),
                ("mcp.json", _) => mcp_json = Some(bytes),
                ("scout.json", _) => scout_json = Some(bytes),
                ("mimic-key", _) => mimic_key = Some(bytes),
                (_, Some(rel)) => state_files.push((rel.to_owned(), bytes)),
                _ => {}
            }
        }
        let manifest = manifest.ok_or_else(|| bad("manifest.json is not in the bundle"))?;
        let expected = expected.ok_or_else(|| bad("expected.json is not in the bundle"))?;
        let sha = sha.ok_or_else(|| bad("state.db is not in the bundle"))?;
        if manifest.workspace.is_empty() {
            return Err(bad("manifest.json names no workspace"));
        }
        if !manifest.sha256.eq_ignore_ascii_case(&sha) {
            return Err(bad("state.db is not the snapshot manifest.json hashes"));
        }
        // Every file the manifest lists is in the tar at that size (a manifest cannot list its own).
        for (path, size) in manifest
            .files
            .iter()
            .filter(|(path, _)| *path != "manifest.json")
        {
            if sizes.get(path) != Some(size) {
                return Err(bad(format!(
                    "{path} is not the size manifest.json lists ({size} bytes)"
                )));
            }
        }
        Ok(Bundle {
            manifest,
            db,
            expected,
            mcp_json,
            scout_json,
            mimic_key,
            state_files,
            ignored,
            _dir: dir,
        })
    }

    /// The tar's snapshot hash, as the manifest gives it, lower-cased.
    pub fn sha256(&self) -> String {
        self.manifest.sha256.to_ascii_lowercase()
    }
}

/// `expected.json`'s reads: exactly one per name of [`NAMES`], the `q-*` ones with their words.
fn expected_reads(bytes: &[u8]) -> Result<Vec<ExpectedRead>, ImportError> {
    let value: Value = parse(bytes, "expected.json")?;
    let reads = value
        .get("reads")
        .and_then(Value::as_array)
        .ok_or_else(|| bad("expected.json has no reads"))?;
    let mut out: Vec<ExpectedRead> = Vec::new();
    for read in reads {
        let name = read
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("expected.json: a read has no name"))?;
        if !NAMES.contains(&name) {
            return Err(bad(format!(
                "expected.json: {name} is not one of the reads"
            )));
        }
        if out.iter().any(|r| r.name == name) {
            return Err(bad(format!("expected.json: read {name} is there twice")));
        }
        let q = read
            .get("query")
            .and_then(|query| query.get("q"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        if takes_words(name) && q.as_deref().is_none_or(|words| words.trim().is_empty()) {
            return Err(bad(format!("expected.json: read {name} names no words")));
        }
        let field = |key: &str| {
            read.get(key)
                .cloned()
                .ok_or_else(|| bad(format!("expected.json: read {name} has no {key}")))
        };
        out.push(ExpectedRead {
            name: name.to_owned(),
            q,
            total: field("total")?,
            counts: field("counts")?,
            summary: field("summary")?,
            ids: field("ids")?,
        });
    }
    if let Some(missing) = NAMES
        .iter()
        .find(|name| !out.iter().any(|r| r.name == **name))
    {
        return Err(bad(format!("expected.json: read {missing} is missing")));
    }
    Ok(out)
}
