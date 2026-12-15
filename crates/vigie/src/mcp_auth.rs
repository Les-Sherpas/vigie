//! `vigie mcp-auth login|logout|status` (spec §2.3): the MCP servers' OAuth logins, through `vigied`'s
//! `/v1/mcp-auth/*` (the tokens live on `vigied`'s host).
//!
//! - `login <server>` asks `vigied` for the authorization URL, prints it and, at a terminal, opens it; the browser lands
//!   on `vigied`'s callback and `vigied` exchanges the code.
//! - `login <server> --redirected '<url>'` is for a browser that could not reach `vigied` (the server case): the address
//!   its redirect failed to load, pasted, whose `code` and `state` go to the same exchange.
//! - `logout <server>` forgets the server's tokens; `status` probes each server: `ok`, `login needed` or `unreachable`.

use std::io::{IsTerminal as _, Write};
use std::time::Duration;

use serde_json::{Value, json};
use vigie_core::config::Config;
use vigie_core::http::{HttpClient, urlencode};
use vigie_core::json::dumps;
use vigie_core::{ConfigDir, Env, Error, StateDir};

/// What the command line asks of the logins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    Login {
        server: String,
        /// The pasted address of a redirect the browser could not load.
        redirected: Option<String>,
        /// Print the URL without opening it.
        no_open: bool,
    },
    Logout(String),
    Status,
}

/// Where `vigied` is: `$VIGIE_URL`, else `vigie.json`'s `listen` (a wildcard address is reached on loopback).
pub(crate) fn base_url(env: &Env) -> Result<String, Error> {
    if let Some(url) = env.get("VIGIE_URL") {
        return Ok(url.trim_end_matches('/').to_owned());
    }
    let listen = Config::load(&ConfigDir::resolve(env)?, env)?.listen;
    let listen = if let Some(port) = listen.strip_prefix("0.0.0.0:") {
        format!("127.0.0.1:{port}")
    } else if let Some(port) = listen.strip_prefix("[::]:") {
        format!("[::1]:{port}")
    } else {
        listen
    };
    Ok(format!("http://{listen}"))
}

/// The CLI's token: `$VIGIE_TOKEN`, else `state/cli-token`.
pub(crate) fn token(env: &Env) -> Result<String, Error> {
    if let Some(token) = env.get("VIGIE_TOKEN") {
        return Ok(token.to_owned());
    }
    let file = StateDir::resolve(env)?.cli_token_file();
    match std::fs::read_to_string(&file) {
        Ok(text) => Ok(text.trim().to_owned()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::refused(format!(
            "{} is missing: run `vigie init`, or set VIGIE_TOKEN",
            file.display()
        ))),
        Err(e) => Err(Error::io(&file, &e)),
    }
}

/// One call to `vigied`, naming caller `user` (a CLI token always runs as it; `$VIGIE_CALLER` names another for a
/// service token's call, as an integrator runs a session's verb): its status and body, a refusal when it cannot
/// be reached.
pub(crate) async fn call(
    env: &Env,
    method: &str,
    path: &str,
    body: Option<&Value>,
    authorized: bool,
) -> Result<(u16, String), Error> {
    let url = format!("{}{path}", base_url(env)?);
    let bearer = if authorized {
        Some(format!("Bearer {}", token(env)?))
    } else {
        None
    };
    let caller = env.get("VIGIE_CALLER").unwrap_or("user");
    let mut headers = vec![
        ("content-type", "application/json"),
        ("vigie-caller", caller),
    ];
    if let Some(bearer) = &bearer {
        headers.push(("authorization", bearer));
    }
    let reply = HttpClient::new(env)?
        .raw(
            method,
            &url,
            &headers,
            body.map(Value::to_string),
            Some(Duration::from_secs(60)),
        )
        .await
        .map_err(|e| Error::Unavailable(format!("vigied is not reachable at {url}: {e}")))?;
    Ok((reply.status, reply.body))
}

/// A refusal made of what `vigied` said: its error body's text, else the body.
fn refused(method: &str, path: &str, status: u16, body: &str) -> Error {
    let said = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.trim().to_owned());
    Error::refused(format!("{method} {path}: {status} {said}"))
}

pub(crate) fn body_of(path: &str, method: &str, answer: (u16, String)) -> Result<Value, Error> {
    let (status, body) = answer;
    if !(200..300).contains(&status) {
        return Err(refused(method, path, status, &body));
    }
    serde_json::from_str(&body).map_err(|e| Error::internal(format!("{path}: {e}")))
}

/// Open `url` in the user's browser, when there is one to open it in.
fn open(url: &str) -> bool {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(program)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The pairs of what the browser's address bar held: a whole URL, or just its query. `code` and `state` are required
/// for the exchange; `iss` and a refusal's words ride along.
fn redirected_query(pasted: &str) -> Result<String, Error> {
    let pasted = pasted.trim();
    let query = match url::Url::parse(pasted) {
        Ok(parsed) => parsed.query().unwrap_or_default().to_owned(),
        Err(_) => pasted.trim_start_matches('?').to_owned(),
    };
    let pairs: Vec<(String, String)> = url::form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let find = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    if find("state").is_none() {
        return Err(Error::refused(
            "the address carries no state: paste the whole address of the page that failed to load",
        ));
    }
    if find("code").is_none() && find("error").is_none() {
        return Err(Error::refused(
            "the address carries no code: paste the whole address of the page that failed to load",
        ));
    }
    let kept: Vec<(&str, &str)> = ["state", "code", "iss", "error", "error_description"]
        .into_iter()
        .filter_map(|name| find(name).map(|value| (name, value)))
        .collect();
    Ok(urlencode(&kept))
}

/// The sentence of the HTML page the callback answers.
fn page_text(html: &str) -> String {
    let inner = html
        .split_once("<p>")
        .and_then(|(_, rest)| rest.split_once("</p>"))
        .map_or(html.trim(), |(text, _)| text);
    inner
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

async fn login(
    env: &Env,
    server: &str,
    redirected: Option<&str>,
    no_open: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    if let Some(pasted) = redirected {
        let path = format!("/v1/mcp-auth/callback?{}", redirected_query(pasted)?);
        let (status, html) = call(env, "GET", &path, None, false).await?;
        let text = page_text(&html);
        if status != 200 {
            return Err(Error::refused(text));
        }
        writeln!(
            out,
            "{}",
            dumps(&json!({"server": server, "result": "logged in", "message": text}))
        )?;
        return Ok(());
    }
    let path = "/v1/mcp-auth/login";
    let started = body_of(
        path,
        "POST",
        call(env, "POST", path, Some(&json!({"server": server})), true).await?,
    )?;
    let url = started
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let opened = !no_open && std::io::stdout().is_terminal() && open(&url);
    writeln!(
        out,
        "{}",
        dumps(&json!({"server": server, "url": url, "opened": opened}))
    )?;
    Ok(())
}

async fn run_async(cmd: &Cmd, env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    match cmd {
        Cmd::Login {
            server,
            redirected,
            no_open,
        } => login(env, server, redirected.as_deref(), *no_open, out).await,
        Cmd::Logout(server) => {
            let path = "/v1/mcp-auth/logout";
            let answer = call(env, "POST", path, Some(&json!({"server": server})), true).await?;
            writeln!(out, "{}", dumps(&body_of(path, "POST", answer)?))?;
            Ok(())
        }
        Cmd::Status => {
            let path = "/v1/mcp-auth/servers";
            let answer = call(env, "GET", path, None, true).await?;
            writeln!(out, "{}", dumps(&body_of(path, "GET", answer)?))?;
            Ok(())
        }
    }
}

/// Run one `mcp-auth` command: its answer on `out`.
pub fn run(cmd: &Cmd, env: &Env, out: &mut dyn Write) -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Error::internal)?;
    runtime.block_on(run_async(cmd, env, out))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::unnecessary_wraps
)]
pub(crate) mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use vigie_core::Env;
    use vigie_core::http::{HostFuture, HostRequest, HttpFailure, InProcessHost, RawReply};

    use super::{Cmd, base_url, body_of, call, page_text, redirected_query, run, token};

    type Answer = Box<dyn Fn(&HostRequest) -> Result<RawReply, HttpFailure> + Send + Sync>;

    struct Vigied {
        answer: Answer,
        seen: Arc<Mutex<Vec<HostRequest>>>,
    }

    impl InProcessHost for Vigied {
        fn handle(&self, request: HostRequest) -> HostFuture {
            let answer = (self.answer)(&request);
            self.seen.lock().unwrap().push(request);
            Box::pin(std::future::ready(answer))
        }
    }

    pub(crate) fn reply(status: u16, body: &str) -> Result<RawReply, HttpFailure> {
        Ok(RawReply {
            status,
            headers: Vec::new(),
            body: body.to_owned(),
        })
    }

    /// An env whose `vigied` is the in-process `host` answering with `answer`, and the requests it saw.
    pub(crate) fn fake_vigied(
        host: &str,
        answer: impl Fn(&HostRequest) -> Result<RawReply, HttpFailure> + Send + Sync + 'static,
    ) -> (Env, Arc<Mutex<Vec<HostRequest>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        vigie_core::http::mount_host(
            host,
            Arc::new(Vigied {
                answer: Box::new(answer),
                seen: Arc::clone(&seen),
            }),
        );
        let env = Env::empty()
            .with("VIGIE_URL", format!("http://{host}/"))
            .with("VIGIE_TOKEN", "cli-secret");
        (env, seen)
    }

    fn output(f: impl FnOnce(&mut Vec<u8>) -> Result<(), vigie_core::Error>) -> Value {
        let mut out = Vec::new();
        f(&mut out).unwrap();
        serde_json::from_slice(&out).unwrap()
    }

    #[test]
    fn a_pasted_address_gives_its_state_and_code_whole_url_or_query() {
        let url = "http://127.0.0.1:8790/v1/mcp-auth/callback?code=a%2Fb&state=s1&scope=x";
        assert_eq!(redirected_query(url).unwrap(), "state=s1&code=a%2Fb");
        assert_eq!(
            redirected_query("?code=c&state=s&iss=https%3A%2F%2Fi").unwrap(),
            "state=s&code=c&iss=https%3A%2F%2Fi"
        );
        assert!(redirected_query("http://x/cb?code=c").is_err());
        assert!(redirected_query("http://x/cb?state=s").is_err());
        assert!(redirected_query("http://x/cb?state=s&error=access_denied").is_ok());
    }

    #[test]
    fn a_pasted_address_without_state_or_code_says_which_one_is_missing() {
        let no_state = redirected_query("http://x/cb?code=c").unwrap_err();
        assert!(
            no_state.message().contains("no state"),
            "{}",
            no_state.message()
        );
        let no_code = redirected_query("  http://x/cb?state=s  ").unwrap_err();
        assert!(
            no_code.message().contains("no code"),
            "{}",
            no_code.message()
        );
        assert_eq!(
            redirected_query(
                "http://x/cb?state=s&error=access_denied&error_description=no+way&junk=1"
            )
            .unwrap(),
            "state=s&error=access_denied&error_description=no%20way"
        );
    }

    #[test]
    fn the_callbacks_page_is_its_sentence() {
        let html = "<!doctype html>\n<html><body><p>The login failed: a &amp; b &lt;c&gt;</p></body></html>\n";
        assert_eq!(page_text(html), "The login failed: a & b <c>");
        assert_eq!(page_text("plain"), "plain");
        assert_eq!(page_text("<p>say &quot;hi&quot;</p>"), "say \"hi\"");
    }

    #[test]
    fn vigied_is_at_vigie_url_without_its_trailing_slash_else_at_the_configured_listen_address() {
        let url = Env::empty().with("VIGIE_URL", "http://h:1///");
        assert_eq!(base_url(&url).unwrap(), "http://h:1");
        let dir = tempfile::tempdir().unwrap();
        let env = Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_str().unwrap());
        for (listen, base) in [
            ("0.0.0.0:8790", "http://127.0.0.1:8790"),
            ("[::]:8790", "http://[::1]:8790"),
            ("10.0.0.5:9", "http://10.0.0.5:9"),
        ] {
            std::fs::write(
                dir.path().join("vigie.json"),
                json!({ "listen": listen }).to_string(),
            )
            .unwrap();
            assert_eq!(base_url(&env).unwrap(), base, "{listen}");
        }
    }

    #[test]
    fn the_cli_token_is_the_variable_else_the_trimmed_file_else_a_refusal_naming_init() {
        assert_eq!(
            token(&Env::empty().with("VIGIE_TOKEN", "from-env")).unwrap(),
            "from-env"
        );
        let dir = tempfile::tempdir().unwrap();
        let env = Env::empty().with("VIGIE_STATE_DIR", dir.path().to_str().unwrap());
        let missing = token(&env).unwrap_err();
        assert!(
            missing
                .message()
                .ends_with("cli-token is missing: run `vigie init`, or set VIGIE_TOKEN")
        );
        std::fs::write(dir.path().join("cli-token"), "abc\n").unwrap();
        assert_eq!(token(&env).unwrap(), "abc");
    }

    #[test]
    fn a_call_names_the_caller_and_carries_the_bearer_only_when_authorized() {
        let (env, seen) = fake_vigied("call-headers.fake", |_| reply(200, "{}"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime
            .block_on(call(&env, "POST", "/v1/x", Some(&json!({"a": 1})), true))
            .unwrap();
        runtime
            .block_on(call(
                &env.clone().with("VIGIE_CALLER", "mimic"),
                "GET",
                "/v1/y",
                None,
                false,
            ))
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].url.path(), "/v1/x");
        assert_eq!(seen[0].header("authorization"), Some("Bearer cli-secret"));
        assert_eq!(seen[0].header("vigie-caller"), Some("user"));
        assert_eq!(seen[0].body, br#"{"a":1}"#);
        assert_eq!(seen[1].header("authorization"), None);
        assert_eq!(seen[1].header("vigie-caller"), Some("mimic"));
    }

    #[test]
    fn a_vigied_that_cannot_be_reached_is_unavailable_and_names_the_url() {
        let (env, _) = fake_vigied("call-down.fake", |_| {
            Err(HttpFailure::Transport("connection refused".to_owned()))
        });
        let err = run(&Cmd::Status, &env, &mut Vec::new()).unwrap_err();
        assert_eq!(
            err.message(),
            "vigied is not reachable at http://call-down.fake/v1/mcp-auth/servers: connection refused"
        );
    }

    #[test]
    fn an_error_status_is_a_refusal_with_vigieds_words_else_the_body() {
        let said = body_of(
            "/v1/p",
            "POST",
            (409, r#"{"error":"no such server"}"#.to_owned()),
        );
        assert_eq!(
            said.unwrap_err().message(),
            "POST /v1/p: 409 no such server"
        );
        let raw = body_of("/v1/p", "GET", (502, " bad gateway \n".to_owned()));
        assert_eq!(raw.unwrap_err().message(), "GET /v1/p: 502 bad gateway");
        let not_json = body_of("/v1/p", "GET", (200, "<html>".to_owned())).unwrap_err();
        assert!(!not_json.is_refusal());
        assert!(not_json.message().starts_with("/v1/p: "));
        assert_eq!(
            body_of("/v1/p", "GET", (204, "[1]".to_owned())).unwrap(),
            json!([1])
        );
    }

    #[test]
    fn login_prints_the_authorization_url_vigied_gave_for_the_server() {
        let (env, seen) = fake_vigied("login-url.fake", |_| {
            reply(200, r#"{"url":"https://auth.example/authorize?s=1"}"#)
        });
        let cmd = Cmd::Login {
            server: "google-perso".to_owned(),
            redirected: None,
            no_open: true,
        };
        let printed = output(|out| run(&cmd, &env, out));
        assert_eq!(
            printed,
            json!({"server": "google-perso", "url": "https://auth.example/authorize?s=1", "opened": false})
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].url.path(), "/v1/mcp-auth/login");
        assert_eq!(seen[0].body, br#"{"server":"google-perso"}"#);
    }

    #[test]
    fn a_redirected_login_sends_only_state_and_code_to_the_callback_and_reports_its_sentence() {
        let (env, seen) = fake_vigied("login-redirected.fake", |_| {
            reply(200, "<html><body><p>Logged in to g.</p></body></html>")
        });
        let cmd = Cmd::Login {
            server: "g".to_owned(),
            redirected: Some("http://127.0.0.1:8790/cb?code=c&state=s&scope=x".to_owned()),
            no_open: false,
        };
        let printed = output(|out| run(&cmd, &env, out));
        assert_eq!(
            printed,
            json!({"server": "g", "result": "logged in", "message": "Logged in to g."})
        );
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].method, "GET");
        assert_eq!(seen[0].url.path(), "/v1/mcp-auth/callback");
        assert_eq!(seen[0].url.query(), Some("state=s&code=c"));
        assert_eq!(seen[0].header("authorization"), None);
    }

    #[test]
    fn a_redirected_login_the_callback_refuses_fails_with_the_pages_sentence() {
        let (env, _) = fake_vigied("login-refused.fake", |_| {
            reply(400, "<p>The login state is unknown or expired.</p>")
        });
        let cmd = Cmd::Login {
            server: "g".to_owned(),
            redirected: Some("?code=c&state=s".to_owned()),
            no_open: true,
        };
        let err = run(&cmd, &env, &mut Vec::new()).unwrap_err();
        assert_eq!(err.message(), "The login state is unknown or expired.");
    }

    #[test]
    fn logout_and_status_print_what_vigied_answers() {
        let (env, seen) = fake_vigied("logout-status.fake", |request| {
            if request.url.path() == "/v1/mcp-auth/logout" {
                reply(200, r#"{"result":"logged out"}"#)
            } else {
                reply(200, r#"{"servers":[{"name":"g","status":"login needed"}]}"#)
            }
        });
        let logout = output(|out| run(&Cmd::Logout("g".to_owned()), &env, out));
        assert_eq!(logout, json!({"result": "logged out"}));
        let status = output(|out| run(&Cmd::Status, &env, out));
        assert_eq!(status["servers"][0]["status"], "login needed");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].body, br#"{"server":"g"}"#);
        assert_eq!(seen[1].method, "GET");
    }
}
