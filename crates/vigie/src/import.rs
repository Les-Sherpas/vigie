//! `vigie import --bundle <tar> [--dry-run] [--replace] [--config-only]` (spec §1.3, §6.1, §6.2): the bundle posted to `vigied`'s
//! `POST /v1/import`, and the report printed: counts, files and table names, never a row's content. A refusal (409)
//! prints its report too and exits 1. The bundle holds sealed secrets, Mimic's key and private messages: a real import
//! deletes it once it is in.

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;
use vigie_core::http::HttpClient;
use vigie_core::json::dumps;
use vigie_core::{Env, Error};

use crate::mcp_auth::{base_url, token};

/// What the command line asks of an import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub bundle: PathBuf,
    pub dry_run: bool,
    pub replace: bool,
    /// Only the files the host's preflight needs (`config/mcp.json`, `state/mimic-key`, `mimic.url`), no row.
    pub config_only: bool,
}

/// `POST /v1/import` takes up to ten minutes (spec §3.1).
const TIMEOUT: Duration = Duration::from_secs(600);

fn query(cmd: &Cmd) -> String {
    let mut flags = Vec::new();
    if cmd.dry_run {
        flags.push("dry_run=1");
    }
    if cmd.replace {
        flags.push("replace=1");
    }
    if cmd.config_only {
        flags.push("config_only=1");
    }
    if flags.is_empty() {
        String::new()
    } else {
        format!("?{}", flags.join("&"))
    }
}

async fn run_async(
    cmd: &Cmd,
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Error> {
    let bytes = std::fs::read(&cmd.bundle).map_err(|e| {
        Error::refused(format!(
            "the bundle {} cannot be read: {e}",
            cmd.bundle.display()
        ))
    })?;
    let path = format!("/v1/import{}", query(cmd));
    let url = format!("{}{path}", base_url(env)?);
    let bearer = format!("Bearer {}", token(env)?);
    let headers = [
        ("authorization", bearer.as_str()),
        ("content-type", "application/x-tar"),
        ("vigie-caller", "user"),
    ];
    let reply = HttpClient::new(env)?
        .raw_bytes("POST", &url, &headers, bytes, Some(TIMEOUT))
        .await
        .map_err(|e| Error::Unavailable(format!("vigied is not reachable at {url}: {e}")))?;
    let body: Option<Value> = serde_json::from_str(&reply.body).ok();
    match (reply.status, body) {
        (200, Some(report)) => {
            writeln!(out, "{}", dumps(&report))?;
            if !cmd.dry_run
                && let Err(e) = std::fs::remove_file(&cmd.bundle)
            {
                writeln!(
                    err,
                    "vigie: the import is done, but the bundle {} could not be deleted: {e}",
                    cmd.bundle.display()
                )?;
            }
            Ok(0)
        }
        (409, Some(report)) => {
            writeln!(out, "{}", dumps(&report))?;
            Ok(1)
        }
        (status, body) => {
            let said = body
                .as_ref()
                .and_then(|b| b.get("error").and_then(Value::as_str))
                .map_or_else(|| reply.body.trim().to_owned(), str::to_owned);
            Err(Error::refused(format!("POST /v1/import: {status} {said}")))
        }
    }
}

/// Run `vigie import`: the report on `out`; the exit code is 0 for an import that passed, 1 for a refusal.
pub fn run(cmd: &Cmd, env: &Env, out: &mut dyn Write, err: &mut dyn Write) -> Result<i32, Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::internal)?
        .block_on(run_async(cmd, env, out, err))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::path::PathBuf;

    use serde_json::Value;

    use super::{Cmd, query, run};
    use crate::mcp_auth::tests::{fake_vigied, reply};

    fn cmd(bundle: PathBuf) -> Cmd {
        Cmd {
            bundle,
            dry_run: false,
            replace: false,
            config_only: false,
        }
    }

    #[test]
    fn the_query_lists_the_flags_set_in_a_fixed_order() {
        let mut c = cmd(PathBuf::new());
        assert_eq!(query(&c), "");
        c.config_only = true;
        assert_eq!(query(&c), "?config_only=1");
        c.replace = true;
        c.dry_run = true;
        assert_eq!(query(&c), "?dry_run=1&replace=1&config_only=1");
    }

    #[test]
    fn a_missing_bundle_is_refused_naming_the_file() {
        let (env, seen) = fake_vigied("import-missing.fake", |_| reply(200, "{}"));
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("nope.tar");
        let err = run(&cmd(bundle.clone()), &env, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(
            err.message()
                .starts_with(&format!("the bundle {} cannot be read", bundle.display()))
        );
        assert!(seen.lock().unwrap().is_empty());
    }

    #[test]
    fn a_passed_import_prints_its_report_posts_the_tar_and_deletes_the_bundle() {
        let (env, seen) = fake_vigied("import-ok.fake", |_| {
            reply(200, r#"{"imported":{"todos":2}}"#)
        });
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("b.tar");
        std::fs::write(&bundle, b"tar-bytes").unwrap();
        let mut c = cmd(bundle.clone());
        c.replace = true;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run(&c, &env, &mut out, &mut err).unwrap(), 0);
        let report: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(report["imported"]["todos"], 2);
        assert_eq!(String::from_utf8(err).unwrap(), "");
        assert!(!bundle.exists());
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url.query(), Some("replace=1"));
        assert_eq!(seen[0].body, b"tar-bytes");
        assert_eq!(seen[0].header("content-type"), Some("application/x-tar"));
        assert_eq!(seen[0].header("authorization"), Some("Bearer cli-secret"));
    }

    #[test]
    fn a_dry_run_keeps_the_bundle() {
        let (env, _) = fake_vigied("import-dry.fake", |_| reply(200, r#"{"ok":true}"#));
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("b.tar");
        std::fs::write(&bundle, b"x").unwrap();
        let mut c = cmd(bundle.clone());
        c.dry_run = true;
        assert_eq!(run(&c, &env, &mut Vec::new(), &mut Vec::new()).unwrap(), 0);
        assert!(bundle.exists());
    }

    #[test]
    fn a_bundle_gone_before_its_deletion_is_said_on_stderr_and_the_import_still_passes() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("b.tar");
        std::fs::write(&bundle, b"x").unwrap();
        let taken = bundle.clone();
        let (env, _) = fake_vigied("import-undeletable.fake", move |_| {
            std::fs::remove_file(&taken).unwrap();
            reply(200, r#"{"ok":true}"#)
        });
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(
            run(&cmd(bundle.clone()), &env, &mut out, &mut err).unwrap(),
            0
        );
        let said = String::from_utf8(err).unwrap();
        assert!(
            said.starts_with(&format!(
                "vigie: the import is done, but the bundle {} could not be deleted: ",
                bundle.display()
            )),
            "{said}"
        );
    }

    #[test]
    fn a_refused_import_prints_the_report_and_exits_one_and_keeps_the_bundle() {
        let (env, _) = fake_vigied("import-409.fake", |_| {
            reply(409, r#"{"refused":"db not empty"}"#)
        });
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("b.tar");
        std::fs::write(&bundle, b"x").unwrap();
        let mut out = Vec::new();
        assert_eq!(
            run(&cmd(bundle.clone()), &env, &mut out, &mut Vec::new()).unwrap(),
            1
        );
        let report: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(report["refused"], "db not empty");
        assert!(bundle.exists());
    }

    #[test]
    fn any_other_answer_is_a_refusal_with_its_status_and_words() {
        let (env, _) = fake_vigied("import-500.fake", |request| {
            if request.header("authorization").is_some() && request.url.query() == Some("dry_run=1")
            {
                reply(401, r#"{"error":"bad token"}"#)
            } else {
                reply(502, "upstream down\n")
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let bundle = dir.path().join("b.tar");
        std::fs::write(&bundle, b"x").unwrap();
        let mut c = cmd(bundle);
        c.dry_run = true;
        let err = run(&c, &env, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert_eq!(err.message(), "POST /v1/import: 401 bad token");
        c.dry_run = false;
        let err = run(&c, &env, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert_eq!(err.message(), "POST /v1/import: 502 upstream down");
    }
}
