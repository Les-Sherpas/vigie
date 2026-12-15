//! `vigie outbox list [--all]` and `vigie outbox retry <id>` (spec §1.3, §3.3): the webhooks `vigied` has not
//! delivered (a stuck one, marked failed, included), and one put back in line once its cause is fixed.

use std::io::Write;

use vigie_core::http::encode_uri_component;
use vigie_core::json::dumps;
use vigie_core::{Env, Error};

use crate::mcp_auth::{body_of, call};

/// What the command line asks of the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    List { all: bool },
    Retry(String),
}

async fn run_async(cmd: &Cmd, env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    let (method, path) = match cmd {
        Cmd::List { all: false } => ("GET", "/v1/outbox".to_owned()),
        Cmd::List { all: true } => ("GET", "/v1/outbox?all=1".to_owned()),
        Cmd::Retry(id) => (
            "POST",
            format!("/v1/outbox/{}/retry", encode_uri_component(id)),
        ),
    };
    let answer = call(env, method, &path, None, true).await?;
    writeln!(out, "{}", dumps(&body_of(&path, method, answer)?))?;
    Ok(())
}

/// Run one `outbox` command: its answer on `out`.
pub fn run(cmd: &Cmd, env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::internal)?
        .block_on(run_async(cmd, env, out))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use serde_json::json;

    use super::{Cmd, run};
    use crate::mcp_auth::tests::{fake_vigied, reply};

    #[test]
    fn list_asks_for_pending_webhooks_and_all_adds_the_delivered_ones() {
        let (env, seen) = fake_vigied("outbox-list.fake", |_| reply(200, r#"{"items":[]}"#));
        let mut out = Vec::new();
        run(&Cmd::List { all: false }, &env, &mut out).unwrap();
        run(&Cmd::List { all: true }, &env, &mut out).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(
            (seen[0].method.as_str(), seen[0].url.query()),
            ("GET", None)
        );
        assert_eq!(seen[1].url.query(), Some("all=1"));
        assert_eq!(seen[0].url.path(), "/v1/outbox");
        let printed = String::from_utf8(out).unwrap();
        let answers: Vec<serde_json::Value> = serde_json::Deserializer::from_str(&printed)
            .into_iter()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(answers, [json!({"items": []}), json!({"items": []})]);
    }

    #[test]
    fn retry_posts_the_id_escaped_into_the_path_and_a_refusal_carries_vigieds_words() {
        let (env, seen) = fake_vigied("outbox-retry.fake", |request| {
            if request.url.path().contains("missing") {
                reply(404, r#"{"error":"no such webhook"}"#)
            } else {
                reply(200, r#"{"result":"queued"}"#)
            }
        });
        let mut out = Vec::new();
        run(&Cmd::Retry("a/b c".to_owned()), &env, &mut out).unwrap();
        assert_eq!(seen.lock().unwrap()[0].method, "POST");
        assert_eq!(
            seen.lock().unwrap()[0].url.path(),
            "/v1/outbox/a%2Fb%20c/retry"
        );
        let err = run(&Cmd::Retry("missing".to_owned()), &env, &mut out).unwrap_err();
        assert_eq!(
            err.message(),
            "POST /v1/outbox/missing/retry: 404 no such webhook"
        );
    }
}
