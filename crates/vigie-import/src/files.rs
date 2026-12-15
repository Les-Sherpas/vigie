//! The files an import writes next to the db (spec §6.1): `config/mcp.json` from the bundle's `mcp.json`,
//! `config/channels.json` from its `scout.json`, the state files, and Mimic's key and address. A plan is made first
//! (the dry run lists it and writes nothing); it is installed only after the db's transaction committed, each file
//! written 0600 beside its place and renamed over it.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use vigie_core::config::{Config, Mimic};
use vigie_core::http::encode_uri_component;
use vigie_core::json::dumps;
use vigie_core::state::{private_dir, write_new_private};
use vigie_core::{ConfigDir, Env, Error, StateDir};

use crate::bundle::Bundle;
use crate::report::{FileCopy, ImportError};

/// The five servers of `mcp.json` that carry over; anything else in the bundle's file (the host's own server) does not.
pub const SERVERS: [&str; 5] = [
    "google-workspace",
    "google-perso",
    "whatsapp",
    "imessage",
    "slack",
];

/// Servers that register no client of their own (Slack's has no dynamic client registration), so the entry's
/// `oauth.clientId`, `clientSecret` and `scopes` are the Slack app's and carry over.
const FIXED_CLIENT_SERVERS: [&str; 1] = ["slack"];

/// What `config_only` writes: the files vigied needs before the host's preflight can pass, its MCP servers (to log in
/// to) and Mimic's key and address. A fresh `vigie init` writes none of them.
pub const CONFIG_ONLY: [&str; 3] = ["config/mcp.json", "state/mimic-key", "config/vigie.json"];

/// An `Authorization` header the host manages is a command (`!` prefix) that runs the host's `mcp-auth token`.
fn is_managed(value: &str) -> bool {
    value.starts_with('!') && value.contains(" mcp-auth token ")
}

/// Vigie's own redirect, which an `oauth.clientId` would have to list to be kept.
pub const REDIRECT: &str = "http://127.0.0.1:8790/v1/mcp-auth/callback";

/// Where the files go.
#[derive(Debug, Clone, Copy)]
pub struct Target<'a> {
    pub state: &'a StateDir,
    pub config: &'a ConfigDir,
    pub env: &'a Env,
}

/// One file to write.
#[derive(Debug)]
pub struct Planned {
    label: String,
    dest: PathBuf,
    bytes: Vec<u8>,
}

/// What an import will write, and what it says about it.
#[derive(Debug, Default)]
pub struct Plan {
    writes: Vec<Planned>,
    pub files: Vec<FileCopy>,
    pub notes: Vec<String>,
}

fn bad(why: impl Into<String>) -> ImportError {
    ImportError::Bad(why.into())
}

fn size(bytes: &[u8]) -> u64 {
    u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

impl Plan {
    /// Write `bytes` at `dest`, in place of what the plan already wrote there.
    fn write(&mut self, label: &str, dest: PathBuf, bytes: Vec<u8>) {
        self.files.retain(|f| f.path != label);
        self.writes.retain(|w| w.label != label);
        self.files.push(FileCopy {
            path: label.to_owned(),
            bytes: size(&bytes),
            action: "write".to_owned(),
        });
        self.writes.push(Planned {
            label: label.to_owned(),
            dest,
            bytes,
        });
    }

    fn keep(&mut self, label: &str, bytes: u64) {
        self.files.push(FileCopy {
            path: label.to_owned(),
            bytes,
            action: "keep".to_owned(),
        });
    }
}

/// `mcp.json` as Vigie reads it: the four servers, each with its `url`, its other keys and its `headers` less
/// The host's managed `Authorization` (Vigie fills its own); `oauth` stays as a marker for a login, but its
/// `clientId` is the host's registration and is dropped, so Vigie registers a client of its own that lists its own
/// redirect (Slack's entry keeps its own, the only client its server takes: its app must list [`REDIRECT`]). The servers
/// whose `clientId` went are answered, to put one back that does list [`REDIRECT`].
pub fn mcp_json(bytes: &[u8]) -> Result<(Vec<u8>, Vec<String>, usize), ImportError> {
    let parsed: Value =
        serde_json::from_slice(bytes).map_err(|e| bad(format!("mcp.json is not JSON: {e}")))?;
    let servers = ["mcpServers", "servers"]
        .iter()
        .filter_map(|key| parsed.get(*key)?.as_object())
        .find(|servers| !servers.is_empty());
    let mut out = Map::new();
    let mut dropped = Vec::new();
    let mut ignored = 0;
    for (name, entry) in servers.into_iter().flatten() {
        let Some(entry) = entry
            .as_object()
            .filter(|_| SERVERS.contains(&name.as_str()))
        else {
            ignored += 1;
            continue;
        };
        let mut entry = entry.clone();
        if let Some(Value::Object(headers)) = entry.get_mut("headers") {
            headers.retain(|_, value| !value.as_str().is_some_and(is_managed));
        }
        if entry
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
        {
            entry.remove("headers");
        }
        if let Some(Value::Object(oauth)) = entry.get_mut("oauth") {
            if !FIXED_CLIENT_SERVERS.contains(&name.as_str()) && oauth.remove("clientId").is_some()
            {
                dropped.push(name.clone());
            }
            oauth.remove("callbackPort");
        }
        out.insert(name.clone(), Value::Object(entry));
    }
    let text = format!("{}\n", dumps(&json!({ "mcpServers": out })));
    Ok((text.into_bytes(), dropped, ignored))
}

/// What the plan does with Mimic's key and address (spec §6.1): both written, unless `vigie.json` already sets an
/// address of its own that differs (the server case), which is kept, with the key, and reported. An address
/// `vigie.json` still holds as `vigie init` wrote it is not its own.
fn mimic(bundle: &Bundle, target: Target<'_>, plan: &mut Plan) -> Result<(), ImportError> {
    let url = bundle
        .manifest
        .mimic
        .as_ref()
        .and_then(|m| m.url.clone())
        .filter(|url| !url.is_empty());
    let file = target.config.vigie_json();
    let existing: Option<Value> = match std::fs::read_to_string(&file) {
        Ok(text) => Some(
            serde_json::from_str(&text)
                .map_err(|e| Error::refused(format!("{}: {e}", file.display())))?,
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(Error::io(&file, &e).into()),
    };
    let default = Mimic::default().url;
    let current = existing
        .as_ref()
        .and_then(|v| v.get("mimic")?.get("url")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| default.clone());
    let key_label = "state/mimic-key";
    let Some(wanted) = url else {
        if let Some(key) = &bundle.mimic_key {
            plan.write(key_label, target.state.mimic_key_file(), key.clone());
        }
        return Ok(());
    };
    if current != wanted && current != default {
        if let Some(key) = &bundle.mimic_key {
            plan.keep(key_label, size(key));
        }
        plan.keep("config/vigie.json", file_size(&file));
        plan.notes.push(
            "vigie.json sets its own mimic.url: it and Mimic's key are kept, the bundle's are not written".to_owned(),
        );
        return Ok(());
    }
    if let Some(key) = &bundle.mimic_key {
        plan.write(key_label, target.state.mimic_key_file(), key.clone());
    }
    if current == wanted {
        if file.exists() {
            plan.keep("config/vigie.json", file_size(&file));
        }
        return Ok(());
    }
    let text = if let Some(mut value) = existing {
        let root = value
            .as_object_mut()
            .ok_or_else(|| Error::refused(format!("{} is not an object", file.display())))?;
        let mimic = root.entry("mimic").or_insert_with(|| json!({}));
        if let Some(mimic) = mimic.as_object_mut() {
            mimic.insert("url".to_owned(), Value::String(wanted));
        }
        format!("{}\n", dumps(&value))
    } else {
        let mut config = Config::default();
        config.mimic.url = wanted;
        config.to_text()?
    };
    plan.write("config/vigie.json", file, text.into_bytes());
    plan.notes.push(
        "vigie.json's mimic.url changed: a running vigied reads it at its next start".to_owned(),
    );
    Ok(())
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

impl Plan {
    /// The plan cut to [`CONFIG_ONLY`], with the notes about those files.
    #[must_use]
    pub fn config_only(mut self) -> Plan {
        self.writes
            .retain(|w| CONFIG_ONLY.contains(&w.label.as_str()));
        self.files
            .retain(|f| CONFIG_ONLY.contains(&f.path.as_str()));
        self.notes
            .retain(|n| n.starts_with("config/mcp.json") || n.starts_with("vigie.json"));
        self
    }
}

/// The plan for `bundle`: nothing is written yet. A file of the bundle that is not JSON where it must be is a bad
/// bundle.
pub fn plan(bundle: &Bundle, target: Target<'_>) -> Result<Plan, ImportError> {
    let mut plan = Plan::default();
    if let Some(bytes) = &bundle.mcp_json {
        let (text, dropped, ignored) = mcp_json(bytes)?;
        plan.write("config/mcp.json", target.config.mcp_json(), text);
        if !dropped.is_empty() {
            plan.notes.push(format!(
                "config/mcp.json: oauth.clientId dropped for {}: Vigie registers its own client; put one back only if \
                 its client lists {REDIRECT}",
                dropped.join(", ")
            ));
        }
        if ignored > 0 {
            plan.notes.push(format!(
                "config/mcp.json: {ignored} server(s) not carried over"
            ));
        }
    }
    if let Some(bytes) = &bundle.scout_json {
        serde_json::from_slice::<Value>(bytes)
            .map_err(|e| bad(format!("scout.json is not JSON: {e}")))?;
        plan.write(
            "config/channels.json",
            target.config.channels_json(),
            bytes.clone(),
        );
    }
    let home = encode_uri_component(&bundle.manifest.workspace);
    let mut ignored = 0_usize;
    let mut threads_from_home = false;
    for (rel, bytes) in &bundle.state_files {
        let dest = match rel.split_once('/') {
            None => rel.clone(),
            Some(("slack-threads", file)) => {
                let own = format!("{home}.json");
                if file == own {
                    threads_from_home = true;
                } else if file != "inbox.json" || threads_from_home {
                    ignored += 1;
                    continue;
                }
                "slack-threads/inbox.json".to_owned()
            }
            Some(("scout-failing", file)) => {
                let source = file
                    .strip_prefix(&format!("{home}~"))
                    .and_then(|rest| rest.strip_suffix(".json"))
                    .filter(|source| !source.is_empty());
                let Some(source) = source else {
                    ignored += 1;
                    continue;
                };
                format!("scout-failing/{source}.json")
            }
            Some(_) => {
                ignored += 1;
                continue;
            }
        };
        // An `inbox.json` named by the home workspace's file replaces a bare one.
        plan.write(
            &format!("state/{dest}"),
            target.state.path().join(&dest),
            bytes.clone(),
        );
    }
    if ignored > 0 {
        plan.notes.push(format!(
            "state: {ignored} file(s) of other workspaces not carried over"
        ));
    }
    mimic(bundle, target, &mut plan)?;
    Ok(plan)
}

/// `bytes` at `dest`, 0600, atomically: written beside it, then renamed over it. Its directories are 0700.
fn install_file(dest: &Path, bytes: &[u8]) -> Result<(), Error> {
    let Some(parent) = dest.parent() else {
        return Err(Error::internal(format!(
            "{} has no directory",
            dest.display()
        )));
    };
    private_dir(parent)?;
    let name = dest
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let tmp = parent.join(format!(".{name}.import"));
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&tmp, &e)),
    }
    write_new_private(&tmp, bytes)?;
    std::fs::rename(&tmp, dest).map_err(|e| Error::io(dest, &e))
}

impl Plan {
    /// Write every planned file.
    pub fn install(&self) -> Result<(), Error> {
        for planned in &self.writes {
            install_file(&planned.dest, &planned.bytes)?;
        }
        Ok(())
    }
}
