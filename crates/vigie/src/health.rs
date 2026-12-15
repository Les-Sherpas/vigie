//! `vigie health` (spec §1.3, §7): `vigied`'s `GET /v1/health`, with how far this machine's clock is from its own
//! (`skew`, seconds, this clock minus `vigied`'s), as the host's preflight reads it.

use std::io::Write;

use serde_json::{Value, json};
use vigie_core::json::dumps;
use vigie_core::{Env, Error, clock_from_env};

use crate::mcp_auth::{body_of, call};

async fn run_async(env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    let path = "/v1/health";
    let mut health = body_of(path, "GET", call(env, "GET", path, None, false).await?)?;
    let now = clock_from_env(env)?.now();
    if let Some(theirs) = health.get("now").and_then(Value::as_f64)
        && let Some(map) = health.as_object_mut()
    {
        map.insert("skew".to_owned(), json!((now - theirs).round()));
    }
    writeln!(out, "{}", dumps(&health))?;
    Ok(())
}

/// Run `vigie health`: the answer on `out`.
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
    use serde_json::Value;

    use super::run;
    use crate::mcp_auth::tests::{fake_vigied, reply};

    #[test]
    fn health_adds_the_skew_of_this_clock_over_vigieds_in_whole_seconds() {
        let (env, seen) = fake_vigied("health-skew.fake", |_| {
            reply(200, r#"{"db":"ok","now":990.0}"#)
        });
        let env = env
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_NOW", "1000.4");
        let mut out = Vec::new();
        run(&env, &mut out).unwrap();
        let health: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(health["skew"].as_f64(), Some(10.0));
        assert_eq!(health["db"], "ok");
        assert_eq!(seen.lock().unwrap()[0].header("authorization"), None);
    }

    #[test]
    fn health_without_a_now_is_printed_as_vigied_said_it() {
        let (env, _) = fake_vigied("health-no-now.fake", |_| reply(200, r#"{"db":"ok"}"#));
        let mut out = Vec::new();
        run(&env, &mut out).unwrap();
        let health: Value = serde_json::from_slice(&out).unwrap();
        assert!(health.get("skew").is_none(), "{health}");
    }

    #[test]
    fn an_unhealthy_vigied_is_a_refusal() {
        let (env, _) = fake_vigied("health-down.fake", |_| {
            reply(503, r#"{"error":"db locked"}"#)
        });
        let err = run(&env, &mut Vec::new()).unwrap_err();
        assert_eq!(err.message(), "GET /v1/health: 503 db locked");
    }
}
