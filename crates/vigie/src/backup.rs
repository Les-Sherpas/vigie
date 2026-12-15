//! `vigie backup` (spec §1.3, §1.6): one sealed backup now, through `vigied`: the db is `vigied`'s, and the same run
//! writes the nightly one. Prints where it went: `{file, bytes, parts, pruned}`.

use std::io::Write;

use vigie_core::json::dumps;
use vigie_core::{Env, Error};

use crate::mcp_auth::{body_of, call};

async fn run_async(env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    let path = "/v1/backup";
    let answer = call(env, "POST", path, None, true).await?;
    writeln!(out, "{}", dumps(&body_of(path, "POST", answer)?))?;
    Ok(())
}

/// Run `vigie backup`: the backup's answer on `out`.
pub fn run(env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::internal)?
        .block_on(run_async(env, out))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use serde_json::{Value, json};

    use super::run;
    use crate::mcp_auth::tests::{fake_vigied, reply};

    #[test]
    fn backup_posts_with_the_cli_token_and_prints_where_the_backup_went() {
        let (env, seen) = fake_vigied("backup-ok.fake", |_| {
            reply(
                200,
                r#"{"file":"vigie-2026-12-07.tar.age","bytes":10,"parts":3,"pruned":[]}"#,
            )
        });
        let mut out = Vec::new();
        run(&env, &mut out).unwrap();
        let printed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(printed["file"], json!("vigie-2026-12-07.tar.age"));
        let seen = seen.lock().unwrap();
        assert_eq!(
            (seen[0].method.as_str(), seen[0].url.path()),
            ("POST", "/v1/backup")
        );
        assert_eq!(seen[0].header("authorization"), Some("Bearer cli-secret"));
    }

    #[test]
    fn a_backup_vigied_refuses_says_why() {
        let (env, _) = fake_vigied("backup-refused.fake", |_| {
            reply(409, r#"{"error":"age.recipient is not set"}"#)
        });
        let err = run(&env, &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.message(),
            "POST /v1/backup: 409 age.recipient is not set"
        );
    }
}
