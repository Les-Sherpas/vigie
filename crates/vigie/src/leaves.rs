//! `vigie todo|scout|notify|notify-sync …` (spec §1.3): each leaf is posted to `vigied`'s `POST /v1/verb`, the runner
//! the integrator forwards to as well, and what it answers is printed as it is: its stdout, its stderr, its exit code.

use std::io::Write;

use serde::Deserialize;
use serde_json::json;
use vigie_core::{Env, Error};

use crate::mcp_auth::{body_of, call};

/// The first words that name a verb tree: what `vigie` hands to `vigied` instead of parsing.
pub const ROOTS: [(&str, &str); 4] = [
    ("todo", "the scout's triage list: findings the panel reads"),
    (
        "scout",
        "scout: one channel tracker per source switched on; its findings are todos",
    ),
    (
        "notify",
        "send one ntfy push to the user (scout.json ntfy); exit 1 unless sent",
    ),
    (
        "notify-sync",
        "fold the user's 👍/👎 verdicts from the ntfy topic into the notification log, as the service does every 5 min",
    ),
];

/// What `POST /v1/verb` answers.
#[derive(Debug, Deserialize)]
struct Ran {
    code: i32,
    stdout: String,
    stderr: String,
}

/// Whether `word` names a verb tree.
pub fn is_root(word: &str) -> bool {
    ROOTS.iter().any(|(name, _)| *name == word)
}

/// Run `argv` (the words after `vigie`) on `vigied`: its stdout and stderr written as they came, its exit code.
pub fn run(
    argv: &[String],
    env: &Env,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, Error> {
    let path = "/v1/verb";
    let body = json!({ "argv": argv });
    let answer = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::internal)?
        .block_on(call(env, "POST", path, Some(&body), true))?;
    let ran: Ran = serde_json::from_value(body_of(path, "POST", answer)?)
        .map_err(|e| Error::internal(format!("{path}: {e}")))?;
    out.write_all(ran.stdout.as_bytes())?;
    err.write_all(ran.stderr.as_bytes())?;
    Ok(ran.code)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::{is_root, run};
    use crate::mcp_auth::tests::{fake_vigied, reply};

    #[test]
    fn only_the_four_verb_trees_are_roots() {
        for word in ["todo", "scout", "notify", "notify-sync"] {
            assert!(is_root(word), "{word}");
        }
        for word in ["notifications", "Todo", "init", ""] {
            assert!(!is_root(word), "{word}");
        }
    }

    #[test]
    fn a_verb_posts_its_argv_whole_and_returns_vigieds_streams_and_exit_code() {
        let (env, seen) = fake_vigied("verb-ok.fake", |_| {
            reply(
                200,
                r#"{"code":2,"stdout":"out line\n","stderr":"err line\n"}"#,
            )
        });
        let argv: Vec<String> = ["todo", "list", "--json"].map(str::to_owned).to_vec();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run(&argv, &env, &mut out, &mut err).unwrap(), 2);
        assert_eq!(out, b"out line\n");
        assert_eq!(err, b"err line\n");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url.path(), "/v1/verb");
        assert_eq!(seen[0].body, br#"{"argv":["todo","list","--json"]}"#);
    }

    #[test]
    fn a_verb_answer_without_its_exit_code_is_an_internal_error() {
        let (env, _) = fake_vigied("verb-bad.fake", |_| reply(200, r#"{"stdout":""}"#));
        let err = run(&["todo".to_owned()], &env, &mut Vec::new(), &mut Vec::new()).unwrap_err();
        assert!(!err.is_refusal());
        assert!(err.message().starts_with("/v1/verb: "), "{}", err.message());
    }
}
