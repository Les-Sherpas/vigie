//! OMP's non-streaming Responses route over a Unix socket or an owned auth-gateway process.

use std::fmt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _,
    BufReader,
};
use tokio::process::Command;
use vigie_core::http::{HttpClient, JSON_HEADERS};
use vigie_core::json::slice_utf16;
use vigie_core::{Env, Error};

use crate::reply::model_failed;

const RESPONSES_PATH: &str = "/v1/responses";
const SOCKET_URL: &str = "http://localhost/v1/responses";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_ID: u64 = 1;
/// The gateway's ready frame contains only a flag and a version.
const READY_LIMIT: u64 = 4096;
/// Leave room for large Responses payloads, but never read an unlimited stdout line from a child.
const RESPONSE_LIMIT: u64 = 8 * 1024 * 1024;
/// Allow large prompts without writing an unbounded line to the child.
const REQUEST_LIMIT: usize = 32 * 1024 * 1024;

/// Lookup inputs for the executable, OMP's profile, settings, catalog/cache and broker discovery. OMP reads its own
/// credentials; provider keys, broker tokens and arbitrary Vigie or shell variables must not enter this child.
const GATEWAY_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "XDG_CACHE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "OMP_PROFILE",
    "PI_PROFILE",
    "PI_CONFIG_DIR",
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_FILES",
    "OMP_AUTH_BROKER_URL",
    "OMP_AUTH_BROKER_SNAPSHOT_CACHE",
    "OMP_AUTH_BROKER_SNAPSHOT_TTL_MS",
];

/// A client for the selected OMP transport, with no fallback between transports.
#[derive(Debug, Clone)]
pub(crate) struct OmpClient {
    transport: Transport,
}

#[derive(Debug, Clone)]
enum Transport {
    Socket(HttpClient),
    Stdio(Gateway),
    GuardedStdio,
}

impl OmpClient {
    pub(crate) fn new(env: &Env) -> Result<Self, Error> {
        let transport = if let Some(path) = env.get("VIGIE_OMP_SOCKET") {
            if !Path::new(path).is_absolute() || path.contains('\0') {
                return Err(failed(
                    "VIGIE_OMP_SOCKET must be an absolute Unix socket path",
                ));
            }
            Transport::Socket(
                HttpClient::with_unix_socket(env, path, CONNECT_TIMEOUT).map_err(|error| {
                    unavailable(format_args!(
                        "could not initialize Unix socket client: {error}"
                    ))
                })?,
            )
        } else if env.get("VIGIE_UNDER_TEST").is_some() {
            Transport::GuardedStdio
        } else {
            Transport::Stdio(Gateway::new(env))
        };
        Ok(Self { transport })
    }

    pub(crate) async fn responses(&self, body: &Value, timeout: Duration) -> Result<Value, Error> {
        match &self.transport {
            Transport::Socket(client) => socket_response(client, body, timeout).await,
            Transport::Stdio(gateway) => tokio::time::timeout(timeout, gateway.response(body))
                .await
                .map_err(|_| unavailable("stdio request timed out"))?,
            Transport::GuardedStdio => Err(unavailable(
                "a test must not spawn OMP: mount a fake at VIGIE_OMP_SOCKET",
            )),
        }
    }
}

async fn socket_response(
    client: &HttpClient,
    body: &Value,
    timeout: Duration,
) -> Result<Value, Error> {
    let reply = client
        .send(
            "POST",
            SOCKET_URL,
            &JSON_HEADERS,
            Some(body.to_string()),
            Some(timeout),
        )
        .await
        .map_err(|error| unavailable(format_args!("Unix socket request failed: {error}")))?;
    let body = serde_json::from_str(&reply.body);
    if !reply.ok() {
        return Err(http_failure(reply.status, body.ok().as_ref()));
    }
    body.map_err(|error| {
        failed(format_args!(
            "invalid JSON in Unix socket response: {error}"
        ))
    })
}

#[derive(Clone)]
struct Gateway {
    env: Arc<[(&'static str, String)]>,
}

impl fmt::Debug for Gateway {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Gateway").finish_non_exhaustive()
    }
}

impl Gateway {
    fn new(env: &Env) -> Self {
        Self {
            env: GATEWAY_ENV
                .iter()
                .filter_map(|&name| env.raw(name).map(|value| (name, value.to_owned())))
                .collect(),
        }
    }

    fn command(&self) -> Command {
        // OMP discovers project extensions from its cwd. Only the daemon's own configuration should apply.
        let cwd = self
            .env
            .iter()
            .find_map(|(name, value)| (*name == "HOME").then_some(Path::new(value)))
            .filter(|home| home.is_absolute())
            .unwrap_or_else(|| Path::new("/"));
        let mut command = Command::new("omp");
        command
            .args(["auth-gateway", "stdio", "--exact-model"])
            .current_dir(cwd)
            .env_clear()
            .envs(self.env.iter().map(|(name, value)| (*name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    }

    async fn response(&self, body: &Value) -> Result<Value, Error> {
        let mut child = self.command().spawn().map_err(|error| {
            unavailable(format_args!(
                "could not start `omp auth-gateway stdio`: {error}"
            ))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| unavailable("stdio stdin pipe is missing"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| unavailable("stdio stdout pipe is missing"))?;
        let (status, body) = exchange(BufReader::new(stdout), stdin, body).await?;
        let exit = child
            .wait()
            .await
            .map_err(|error| failed(format_args!("could not wait for stdio process: {error}")))?;
        if !exit.success() {
            return Err(failed(format_args!("stdio process exited with {exit}")));
        }
        if !(200..300).contains(&status) {
            return Err(http_failure(status, Some(&body)));
        }
        Ok(body)
    }
}

async fn exchange(
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    body: &Value,
) -> Result<(u16, Value), Error> {
    {
        let ready = frame(&mut input, READY_LIMIT, "ready").await?.ok_or_else(|| {
            unavailable("stdio closed before the ready frame; check the OMP installation and configuration")
        })?;
        if ready.get("ready").and_then(Value::as_bool) != Some(true)
            || ready
                .get("version")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        {
            return Err(failed("stdio did not send a valid ready frame"));
        }
    }

    {
        let line =
            format!("{{\"id\":{REQUEST_ID},\"path\":\"{RESPONSES_PATH}\",\"body\":{body}}}\n");
        if line.len() > REQUEST_LIMIT {
            return Err(failed("stdio request frame is too large"));
        }
        output
            .write_all(line.as_bytes())
            .await
            .map_err(|error| failed(format_args!("could not write stdio request: {error}")))?;
    }
    output
        .shutdown()
        .await
        .map_err(|error| failed(format_args!("could not finish stdio request: {error}")))?;
    drop(output);

    let mut reply = frame(&mut input, RESPONSE_LIMIT, "response")
        .await?
        .ok_or_else(|| failed("stdio closed before the response frame"))?;
    if reply.get("id").and_then(Value::as_u64) != Some(REQUEST_ID) {
        return Err(failed("stdio response id did not match the request"));
    }
    let status = reply
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .filter(|status| (100..=599).contains(status))
        .ok_or_else(|| failed("stdio response has no valid HTTP status"))?;
    if reply.get("encoding").is_some() {
        return Err(failed("stdio response has an unexpected encoding"));
    }
    let body = reply
        .as_object_mut()
        .and_then(|reply| reply.remove("body"))
        .ok_or_else(|| failed("stdio response has no body field"))?;
    Ok((status, body))
}

async fn frame(
    input: &mut (impl AsyncBufRead + Unpin),
    limit: u64,
    phase: &str,
) -> Result<Option<Value>, Error> {
    let mut line = Vec::new();
    let mut input = input.take(limit + 1);
    input
        .read_until(b'\n', &mut line)
        .await
        .map_err(|error| failed(format_args!("could not read stdio {phase} frame: {error}")))?;
    if input.limit() == 0 {
        return Err(failed(format_args!(
            "stdio {phase} frame exceeds {limit} bytes"
        )));
    }
    if line.is_empty() {
        return Ok(None);
    }
    if !line.ends_with(b"\n") {
        return Err(failed(format_args!(
            "stdio closed before a complete {phase} frame"
        )));
    }
    serde_json::from_slice(&line)
        .map(Some)
        .map_err(|error| failed(format_args!("invalid JSON in stdio {phase} frame: {error}")))
}

fn http_failure(status: u16, body: Option<&Value>) -> Error {
    let message = body
        .and_then(|body| {
            body.pointer("/error/message")
                .or_else(|| body.get("message"))
                .or_else(|| body.get("error"))
        })
        .and_then(Value::as_str)
        .and_then(|message| message.trim().lines().next())
        .filter(|line| !line.is_empty());
    match message {
        Some(message) => failed(format_args!("HTTP {status}: {}", slice_utf16(message, 300))),
        None => failed(format_args!("HTTP {status}")),
    }
}

fn failed(detail: impl fmt::Display) -> Error {
    model_failed(format!("OMP auth-gateway: {detail}"))
}

fn unavailable(detail: impl fmt::Display) -> Error {
    Error::Unavailable(format!("OMP auth-gateway: {detail}"))
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    reason = "assertion failures in the in-process protocol tests"
)]
mod tests {
    use std::ffi::OsStr;

    use super::*;
    use serde_json::json;
    use tokio::io::sink;

    use crate::conversation::{Turn, responses_request, responses_turn};

    async fn stdio_turn(body: &Value, response: &Value) -> (Value, Value) {
        let input = format!(
            "{{\"ready\":true,\"version\":\"19.8.6-spare.4\"}}\n{}\n",
            json!({"id": 1, "status": 200, "body": response})
        );
        let mut written = Vec::new();
        let (status, reply) = exchange(input.as_bytes(), &mut written, body)
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert!(written.ends_with(b"\n"));
        assert_eq!(written.split_inclusive(|byte| *byte == b'\n').count(), 1);
        (serde_json::from_slice(&written).unwrap(), reply)
    }

    #[tokio::test]
    async fn fresh_stdio_turns_preserve_the_exact_selector_and_opaque_calendar_replay() {
        const SELECTOR: &str = "openai-codex/gpt-6.1-terra:xhigh";
        let user = json!({"role": "user", "content": "Look up the meeting."});
        let reasoning = json!({
            "type": "reasoning", "id": "rs_fixture", "summary": [], "encrypted_content": "opaque-fixture+/=",
        });
        let call = json!({
            "type": "function_call", "id": "fc_fixture", "call_id": "call_fixture",
            "name": "get_events", "arguments": "{}", "status": "completed",
        });
        let tools = [
            json!({"name": "get_events", "input_schema": {"type": "object"}}),
            json!({"name": "manage_event", "input_schema": {"type": "object"}}),
        ];
        let result = "Meeting at 10:00";
        let mut history = vec![user.clone()];
        let body = responses_request(SELECTOR, 8000, &history, &tools);
        let (request, answer) = stdio_turn(
            &body,
            &json!({"status": "completed", "output": [reasoning, call]}),
        )
        .await;
        assert_eq!(
            request,
            json!({"id": 1, "path": "/v1/responses", "body": body})
        );
        assert_eq!(request.pointer("/body/model"), Some(&json!(SELECTOR)));
        let Turn::Tools(turn) = responses_turn(answer, 8000).unwrap() else {
            unreachable!("the gateway supplied a completed tool call");
        };
        turn.resume(&mut history, vec![Ok(result.to_owned())]);

        let body = responses_request(SELECTOR, 8000, &history, &tools);
        let report = r#"{"status":"done","event_id":"fixture"}"#;
        let (request, answer) = stdio_turn(&body, &json!({
            "status": "completed",
            "output": [{"type": "message", "content": [{"type": "output_text", "text": report}]}],
        })).await;
        assert_eq!(request.pointer("/body/model"), Some(&json!(SELECTOR)));
        assert_eq!(
            request.pointer("/body/input"),
            Some(&json!([
                user, reasoning, call, {"type": "function_call_output", "call_id": "call_fixture", "output": result},
            ]))
        );
        assert!(
            matches!(responses_turn(answer, 8000).unwrap(), Turn::Text(text) if text == report)
        );
    }

    #[tokio::test]
    async fn stdio_does_not_send_a_request_without_a_valid_ready_frame() {
        let mut written = Vec::new();
        let error = exchange(b"{\"ready\":true}\n".as_slice(), &mut written, &Value::Null)
            .await
            .unwrap_err();
        assert_eq!(written, [0u8; 0]);
        assert_eq!(error.exit_code(), 2);
        assert!(error.message().contains("valid ready frame"));
    }

    #[tokio::test]
    async fn stdio_eof_before_readiness_reports_the_gateway_as_unavailable() {
        let error = exchange(b"".as_slice(), sink(), &Value::Null)
            .await
            .unwrap_err();
        assert!(matches!(error, Error::Unavailable(_)));
        assert!(error.message().contains("closed before the ready frame"));
    }

    #[tokio::test]
    async fn stdio_rejects_mismatched_truncated_and_malformed_replies() {
        for (reply, detail) in [
            ("{\"id\":2,\"status\":200,\"body\":{}}\n", "response id"),
            (
                "{\"id\":1,\"status\":200,\"body\":{}",
                "complete response frame",
            ),
            ("not json\n", "invalid JSON"),
            (
                "{\"id\":1,\"status\":650,\"body\":{}}\n",
                "valid HTTP status",
            ),
            ("{\"id\":1,\"status\":200}\n", "no body field"),
        ] {
            let input = format!("{{\"ready\":true,\"version\":\"19.8.6\"}}\n{reply}");
            let error = exchange(input.as_bytes(), sink(), &Value::Null)
                .await
                .unwrap_err();
            assert!(error.message().contains(detail), "{error}");
        }
    }

    #[tokio::test]
    async fn a_ready_frame_cannot_grow_without_a_newline() {
        let input = format!("{}\n", " ".repeat(8192));
        let error = exchange(input.as_bytes(), sink(), &Value::Null)
            .await
            .unwrap_err();
        assert!(error.message().contains("ready frame exceeds"));
    }

    #[test]
    fn http_failure_shows_the_status_and_structured_message_but_not_raw_output() {
        let envelope = json!({"error": {"message": "No available model\nsecond line"}});
        let raw = json!("internal debug output");
        assert_eq!(
            http_failure(404, Some(&envelope)).message(),
            "OMP auth-gateway: HTTP 404: No available model"
        );
        assert_eq!(
            http_failure(502, Some(&raw)).message(),
            "OMP auth-gateway: HTTP 502"
        );
    }

    #[test]
    fn an_invalid_socket_setting_does_not_select_stdio() {
        for path in [
            "omp.socket",
            "https://localhost/gateway",
            "/tmp/nul\0socket",
        ] {
            let error = OmpClient::new(&Env::empty().with("VIGIE_OMP_SOCKET", path)).unwrap_err();
            assert!(
                error
                    .message()
                    .contains("must be an absolute Unix socket path")
            );
        }
    }

    #[tokio::test]
    async fn guarded_stdio_refuses_to_launch_omp() {
        let env = Env::empty().with("VIGIE_UNDER_TEST", "1");
        let error = OmpClient::new(&env)
            .unwrap()
            .responses(&Value::Null, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(error.message().contains("a test must not spawn OMP"));
    }

    #[test]
    fn stdio_forwards_omp_settings_but_no_credentials_or_shell_hooks() {
        let env = Env::empty()
            .with("HOME", "/daemon-home")
            .with("PI_CODING_AGENT_DIR", "/an/omp/profile")
            .with("OMP_PROFILE", "")
            .with("PWD", "/untrusted/repository")
            .with("OPENAI_API_KEY", "sample")
            .with("OMP_AUTH_BROKER_TOKEN", "sample")
            .with("LD_PRELOAD", "/not/a/library");
        let command = Gateway::new(&env).command();
        assert_eq!(
            command.as_std().get_current_dir(),
            Some(Path::new("/daemon-home"))
        );
        let envs: Vec<_> = command.as_std().get_envs().collect();
        assert_eq!(
            envs,
            [
                (OsStr::new("HOME"), Some(OsStr::new("/daemon-home"))),
                (OsStr::new("OMP_PROFILE"), Some(OsStr::new(""))),
                (
                    OsStr::new("PI_CODING_AGENT_DIR"),
                    Some(OsStr::new("/an/omp/profile")),
                ),
            ]
        );
    }

    #[test]
    fn stdio_without_a_daemon_home_uses_a_neutral_directory() {
        let command = Gateway::new(&Env::empty()).command();
        assert_eq!(command.as_std().get_current_dir(), Some(Path::new("/")));
    }
}
