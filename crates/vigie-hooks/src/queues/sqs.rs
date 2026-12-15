//! The SQS-compatible channel: `SendMessage` (the query protocol) to the queue's URL, signed with AWS Signature V4.
//! No AWS SDK: the signer is a page of HMAC-SHA256 on the crypto vigie-core already builds.

use std::fmt::Write as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use vigie_core::config::Sqs;
use vigie_core::digest::{hex, sha256_hex};
use vigie_core::http::{HttpClient, HttpFailure};
use vigie_core::{Env, iso};

use super::Message;

const SERVICE: &str = "sqs";
const ID_VAR: &str = "AWS_ACCESS_KEY_ID";
const SECRET_VAR: &str = "AWS_SECRET_ACCESS_KEY";
const TOKEN_VAR: &str = "AWS_SESSION_TOKEN";
const FORM: &str = "application/x-www-form-urlencoded";
/// How much of an error body the message quotes, in UTF-16 units.
const BODY_QUOTE: usize = 300;

/// AWS credentials.
#[derive(Clone, Copy, Debug)]
pub struct Credentials<'a> {
    pub access_key: &'a str,
    pub secret_key: &'a str,
    pub token: Option<&'a str>,
}

/// Send `message` once to `cfg.queue_url`.
pub async fn publish(env: &Env, cfg: &Sqs, message: &Message) -> Result<(), String> {
    let limit = Duration::from_secs(cfg.timeout_seconds);
    match tokio::time::timeout(limit, send(env, cfg, message)).await {
        Ok(done) => done,
        Err(_) => Err(format!("sqs: no answer within {} s", cfg.timeout_seconds)),
    }
}

async fn send(env: &Env, cfg: &Sqs, message: &Message) -> Result<(), String> {
    let (Some(access_key), Some(secret_key)) = (env.get(ID_VAR), env.get(SECRET_VAR)) else {
        return Err(format!("sqs: {ID_VAR} and {SECRET_VAR} are not set"));
    };
    let credentials = Credentials {
        access_key,
        secret_key,
        token: env.get(TOKEN_VAR),
    };
    let request = send_message(cfg, &credentials, message, now())?;
    let client = HttpClient::new(env).map_err(|e| format!("sqs: {}", e.message()))?;
    let headers: Vec<(&str, &str)> = request
        .headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    let reply = client
        .raw("POST", &request.url, &headers, Some(request.body), None)
        .await
        .map_err(|e| match e {
            HttpFailure::Status(e) => format!("sqs: {e}"),
            HttpFailure::Transport(text) | HttpFailure::Refused(text) => format!("sqs: {text}"),
        })?;
    if (200..300).contains(&reply.status) {
        return Ok(());
    }
    let body = vigie_core::json::slice_utf16(reply.body.trim(), BODY_QUOTE);
    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
    Err(if body.is_empty() {
        format!("sqs: HTTP {}", reply.status)
    } else {
        format!("sqs: HTTP {}: {body}", reply.status)
    })
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// `YYYYMMDDTHHMMSSZ` for epoch seconds.
fn amz_date(now: f64) -> Result<String, String> {
    iso::iso(Some(now))
        .map(|s| s.replace(['-', ':'], ""))
        .ok_or_else(|| "sqs: the clock holds no date".to_owned())
}

/// A signed request ready to send.
#[derive(Debug, PartialEq, Eq)]
pub struct Signed {
    /// The URL without credentials, query or fragment.
    pub url: String,
    /// Every header to send but `host`, which the HTTP client derives from `url`.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// The `SendMessage` request for `message`, signed at `amz_date`.
fn send_message(
    cfg: &Sqs,
    credentials: &Credentials<'_>,
    message: &Message,
    now: f64,
) -> Result<Signed, String> {
    let mut params: Vec<(&str, &str)> = vec![
        ("Action", "SendMessage"),
        ("Version", "2012-11-05"),
        ("MessageBody", &message.body),
        ("MessageAttribute.1.Name", "vigie_id"),
        ("MessageAttribute.1.Value.DataType", "String"),
        ("MessageAttribute.1.Value.StringValue", &message.id),
        ("MessageAttribute.2.Name", "vigie_type"),
        ("MessageAttribute.2.Value.DataType", "String"),
        ("MessageAttribute.2.Value.StringValue", &message.kind),
    ];
    let path = Target::parse(&cfg.queue_url)?.path;
    if std::path::Path::new(&path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("fifo"))
    {
        params.push(("MessageGroupId", "vigie"));
        params.push(("MessageDeduplicationId", &message.id));
    }
    sign_form(&cfg.queue_url, &cfg.region, credentials, &params, now)
}

/// A form-encoded `POST` of `params` to `url`, signed for `SQS` in `region` at epoch second `now`.
pub fn sign_form(
    url: &str,
    region: &str,
    credentials: &Credentials<'_>,
    params: &[(&str, &str)],
    now: f64,
) -> Result<Signed, String> {
    let target = Target::parse(url)?;
    let amz_date = amz_date(now)?;
    let amz_date = amz_date.as_str();
    let body = params
        .iter()
        .map(|(k, v)| format!("{}={}", uri_encode(k, true), uri_encode(v, true)))
        .collect::<Vec<_>>()
        .join("&");
    let mut signed: Vec<(&str, &str)> = vec![
        ("content-type", FORM),
        ("host", &target.host),
        ("x-amz-date", amz_date),
    ];
    if let Some(token) = credentials.token {
        signed.push(("x-amz-security-token", token));
    }
    let authorization = authorization(
        "POST",
        &target.path,
        "",
        &signed,
        body.as_bytes(),
        credentials,
        region,
        SERVICE,
        amz_date,
    );
    let mut headers: Vec<(String, String)> = signed
        .iter()
        .filter(|(name, _)| *name != "host")
        .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
        .collect();
    headers.push(("authorization".to_owned(), authorization));
    Ok(Signed {
        url: format!("{}://{}{}", target.scheme, target.host, target.path),
        headers,
        body,
    })
}

/// A queue URL taken apart.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    scheme: String,
    /// What the `Host` header carries: the authority without credentials or the scheme's default port.
    host: String,
    /// The URL's path, as sent (`/` when empty).
    path: String,
}

impl Target {
    fn parse(url: &str) -> Result<Target, String> {
        let bad = |why: &str| format!("sqs: queue_url is not usable: {why}");
        let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("no scheme"))?;
        let scheme = scheme.to_ascii_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(bad("the scheme is neither http nor https"));
        }
        if rest.contains(['?', '#']) {
            return Err(bad("it carries a query or fragment"));
        }
        let (authority, path) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let default_port = if scheme == "https" { ":443" } else { ":80" };
        let host = authority
            .strip_suffix(default_port)
            .unwrap_or(authority)
            .to_ascii_lowercase();
        if host.is_empty() {
            return Err(bad("no host"));
        }
        Ok(Target {
            scheme,
            host,
            path: path.to_owned(),
        })
    }
}

/// `SigV4`'s `uri-encode`: everything but `A-Za-z0-9-_.~` as `%XX` (uppercase); `/` stays unless `slash`.
fn uri_encode(text: &str, slash: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric()
            || matches!(byte, b'-' | b'_' | b'.' | b'~')
            || (!slash && byte == b'/')
        {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data)
        .as_ref()
        .to_vec()
}

/// The canonical request. `headers` are lower-case names, sorted; `query` is already canonical.
fn canonical_request(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload: &[u8],
) -> String {
    let mut text = format!("{method}\n{}\n{query}\n", uri_encode(path, false));
    for (name, value) in headers {
        let _ = writeln!(text, "{name}:{}", value.trim());
    }
    let names = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    let _ = write!(text, "\n{names}\n{}", sha256_hex(payload));
    text
}

fn string_to_sign(amz_date: &str, scope: &str, canonical: &str) -> String {
    format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        sha256_hex(canonical.as_bytes())
    )
}

fn signing_key(secret: &str, day: &str, region: &str, service: &str) -> Vec<u8> {
    let date = hmac_sha256(format!("AWS4{secret}").as_bytes(), day.as_bytes());
    let region = hmac_sha256(&date, region.as_bytes());
    let service = hmac_sha256(&region, service.as_bytes());
    hmac_sha256(&service, b"aws4_request")
}

/// The `Authorization` header value for a request whose signed `headers` (lower-case names, sorted, `host` and
/// `x-amz-date` among them) and `payload` are given.
#[expect(
    clippy::too_many_arguments,
    reason = "the inputs of one SigV4 signature, each a distinct part of the request"
)]
fn authorization(
    method: &str,
    path: &str,
    query: &str,
    headers: &[(&str, &str)],
    payload: &[u8],
    credentials: &Credentials<'_>,
    region: &str,
    service: &str,
    amz_date: &str,
) -> String {
    let day = amz_date.get(..8).unwrap_or(amz_date);
    let scope = format!("{day}/{region}/{service}/aws4_request");
    let canonical = canonical_request(method, path, query, headers, payload);
    let to_sign = string_to_sign(amz_date, &scope, &canonical);
    let key = signing_key(credentials.secret_key, day, region, service);
    let signature = hex(&hmac_sha256(&key, to_sign.as_bytes()));
    let names = headers
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(";");
    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={signature}",
        credentials.access_key
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use std::sync::{Arc, Mutex};

    use vigie_core::http::{HostFuture, HostRequest, InProcessHost, RawReply, mount_host};

    use super::*;

    const EXAMPLE: Credentials<'static> = Credentials {
        access_key: "AKIDEXAMPLE",
        secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        token: None,
    };

    /// AWS's `SigV4` test suite, `get-vanilla`.
    #[test]
    fn get_vanilla_matches_the_published_vector() {
        let headers = [
            ("host", "example.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ];
        let canonical = canonical_request("GET", "/", "", &headers, b"");
        assert_eq!(
            canonical,
            "GET\n/\n\nhost:example.amazonaws.com\nx-amz-date:20150830T123600Z\n\nhost;x-amz-date\n\
             e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        let scope = "20150830/us-east-1/service/aws4_request";
        assert_eq!(
            string_to_sign("20150830T123600Z", scope, &canonical),
            format!(
                "AWS4-HMAC-SHA256\n20150830T123600Z\n{scope}\n\
                 bb579772317eb040ac9ed261061d46c1f17a8133879d6129b6e1c25292927e63"
            )
        );
        assert_eq!(
            authorization(
                "GET",
                "/",
                "",
                &headers,
                b"",
                &EXAMPLE,
                "us-east-1",
                "service",
                "20150830T123600Z"
            ),
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20150830/us-east-1/service/aws4_request, \
             SignedHeaders=host;x-amz-date, \
             Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    /// The signing-key and `ListUsers` example of AWS's IAM documentation (a POST with a body).
    #[test]
    fn the_documented_iam_example_matches() {
        let key = signing_key(EXAMPLE.secret_key, "20150830", "us-east-1", "iam");
        assert_eq!(
            hex(&key),
            "c4afb1cc5771d871763a393e44b703571b55cc28424d1a5e86da6ed3c154a4b9"
        );
        let headers = [
            (
                "content-type",
                "application/x-www-form-urlencoded; charset=utf-8",
            ),
            ("host", "iam.amazonaws.com"),
            ("x-amz-date", "20150830T123600Z"),
        ];
        let canonical = canonical_request(
            "GET",
            "/",
            "Action=ListUsers&Version=2010-05-08",
            &headers,
            b"",
        );
        assert_eq!(
            sha256_hex(canonical.as_bytes()),
            "f536975d06c0309214f805bb90ccff089219ecd68b2577efef23edd43b7e1a59"
        );
        let scope = "20150830/us-east-1/iam/aws4_request";
        let to_sign = string_to_sign("20150830T123600Z", scope, &canonical);
        assert_eq!(
            hex(&hmac_sha256(&key, to_sign.as_bytes())),
            "5d672d79c15b13162d9279b0855cfba6789a8edb4c82c400e06b5924a6f2b5d7"
        );
    }

    fn cfg(url: &str) -> Sqs {
        Sqs {
            queue_url: url.to_owned(),
            region: "eu-west-1".to_owned(),
            timeout_seconds: 5,
        }
    }

    fn message() -> Message {
        Message {
            id: "01HX".to_owned(),
            kind: "todo.closed".to_owned(),
            body: r#"{"a":"b c&d"}"#.to_owned(),
        }
    }

    fn header<'a>(prepared: &'a Signed, name: &str) -> Option<&'a str> {
        prepared
            .headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn send_message_carries_body_attributes_and_signed_headers() {
        let creds = Credentials {
            token: Some("tok/en"),
            ..EXAMPLE
        };
        let url = "https://AKID:pw@sqs.eu-west-1.amazonaws.com:443/123456789012/events";
        let p = send_message(&cfg(url), &creds, &message(), 1_767_225_600.0).unwrap();
        assert_eq!(
            p.url,
            "https://sqs.eu-west-1.amazonaws.com/123456789012/events"
        );
        assert_eq!(
            p.body,
            "Action=SendMessage&Version=2012-11-05&MessageBody=%7B%22a%22%3A%22b%20c%26d%22%7D\
             &MessageAttribute.1.Name=vigie_id&MessageAttribute.1.Value.DataType=String\
             &MessageAttribute.1.Value.StringValue=01HX&MessageAttribute.2.Name=vigie_type\
             &MessageAttribute.2.Value.DataType=String&MessageAttribute.2.Value.StringValue=todo.closed"
        );
        assert_eq!(header(&p, "content-type"), Some(FORM));
        assert_eq!(header(&p, "x-amz-security-token"), Some("tok/en"));
        assert_eq!(header(&p, "host"), None);
        let auth = header(&p, "authorization").unwrap();
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/eu-west-1/sqs/aws4_request, \
             SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, Signature="
        ));
        assert!(!auth.contains("AKID:") && !p.url.contains("pw"));
    }

    #[test]
    fn a_fifo_queue_gets_a_group_and_a_deduplication_id() {
        let p = send_message(
            &cfg("http://127.0.0.1:9324/000000000000/events.fifo"),
            &EXAMPLE,
            &message(),
            1_767_225_600.0,
        )
        .unwrap();
        assert!(
            p.body
                .ends_with("&MessageGroupId=vigie&MessageDeduplicationId=01HX")
        );
        let plain = send_message(
            &cfg("http://127.0.0.1:9324/000000000000/events"),
            &EXAMPLE,
            &message(),
            1_767_225_600.0,
        )
        .unwrap();
        assert!(!plain.body.contains("MessageGroupId"));
    }

    #[test]
    fn queue_urls_are_taken_apart() {
        let t = Target::parse("http://Localhost:9324/0/q").unwrap();
        assert_eq!(
            (t.scheme.as_str(), t.host.as_str(), t.path.as_str()),
            ("http", "localhost:9324", "/0/q")
        );
        assert_eq!(Target::parse("http://h:80").unwrap().path, "/");
        assert_eq!(Target::parse("http://h:80").unwrap().host, "h");
        assert!(Target::parse("ftp://h/q").is_err());
        assert!(Target::parse("h/q").is_err());
        assert!(Target::parse("http://h/q?x=1").is_err());
    }

    #[test]
    fn the_amz_date_is_basic_iso() {
        assert_eq!(amz_date(1_440_938_160.0).unwrap(), "20150830T123600Z");
    }

    #[tokio::test]
    async fn missing_credentials_name_the_variables() {
        let err = publish(&Env::empty(), &cfg("http://127.0.0.1:1/0/q"), &message())
            .await
            .unwrap_err();
        assert!(
            err.contains("AWS_ACCESS_KEY_ID") && err.contains("AWS_SECRET_ACCESS_KEY"),
            "{err}"
        );
    }

    struct Answers {
        reply: RawReply,
        seen: Arc<Mutex<Vec<HostRequest>>>,
    }

    impl InProcessHost for Answers {
        fn handle(&self, request: HostRequest) -> HostFuture {
            self.seen.lock().unwrap().push(request);
            Box::pin(std::future::ready(Ok(self.reply.clone())))
        }
    }

    struct Silent;

    impl InProcessHost for Silent {
        fn handle(&self, _: HostRequest) -> HostFuture {
            Box::pin(std::future::pending())
        }
    }

    fn keyed() -> Env {
        Env::empty()
            .with(ID_VAR, "AKIDEXAMPLE")
            .with(SECRET_VAR, "secret")
    }

    fn mount_answer(name: &str, status: u16, body: &str) -> Arc<Mutex<Vec<HostRequest>>> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        mount_host(
            name,
            Arc::new(Answers {
                reply: RawReply {
                    status,
                    headers: Vec::new(),
                    body: body.to_owned(),
                },
                seen: Arc::clone(&seen),
            }),
        );
        seen
    }

    #[tokio::test]
    async fn a_2xx_posts_the_signed_form_once_to_the_queue_url() {
        let seen = mount_answer("sqs-ok.fake", 200, "<SendMessageResponse/>");
        publish(&keyed(), &cfg("http://sqs-ok.fake/0/events"), &message())
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].method, "POST");
        assert_eq!(seen[0].url.path(), "/0/events");
        assert!(
            seen[0]
                .header("authorization")
                .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/"))
        );
        assert_eq!(seen[0].header("x-amz-security-token"), None);
        assert!(
            String::from_utf8_lossy(&seen[0].body)
                .starts_with("Action=SendMessage&Version=2012-11-05")
        );
    }

    #[tokio::test]
    async fn a_session_token_in_the_env_is_sent_signed() {
        let seen = mount_answer("sqs-token.fake", 200, "");
        let env = keyed().with(TOKEN_VAR, "sess");
        publish(&env, &cfg("http://sqs-token.fake/0/q"), &message())
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0].header("x-amz-security-token"), Some("sess"));
    }

    #[tokio::test]
    async fn a_refusal_quotes_the_status_and_the_body_on_one_line() {
        mount_answer(
            "sqs-denied.fake",
            403,
            "  <Error>\n  <Code>AccessDenied</Code>\n</Error>  ",
        );
        let err = publish(&keyed(), &cfg("http://sqs-denied.fake/0/q"), &message())
            .await
            .unwrap_err();
        assert_eq!(
            err,
            "sqs: HTTP 403: <Error> <Code>AccessDenied</Code> </Error>"
        );
    }

    #[tokio::test]
    async fn a_refusal_with_no_body_names_only_the_status() {
        mount_answer("sqs-empty.fake", 500, " \n");
        let err = publish(&keyed(), &cfg("http://sqs-empty.fake/0/q"), &message())
            .await
            .unwrap_err();
        assert_eq!(err, "sqs: HTTP 500");
    }

    #[tokio::test]
    async fn a_long_error_body_is_cut_to_the_quote_limit() {
        mount_answer("sqs-long.fake", 400, &"x".repeat(BODY_QUOTE * 3));
        let err = publish(&keyed(), &cfg("http://sqs-long.fake/0/q"), &message())
            .await
            .unwrap_err();
        assert_eq!(err, format!("sqs: HTTP 400: {}", "x".repeat(BODY_QUOTE)));
    }

    #[tokio::test]
    async fn a_queue_that_never_answers_gives_up_after_the_timeout() {
        mount_host("sqs-silent.fake", Arc::new(Silent));
        let mut config = cfg("http://sqs-silent.fake/0/q");
        config.timeout_seconds = 0;
        let err = publish(&keyed(), &config, &message()).await.unwrap_err();
        assert_eq!(err, "sqs: no answer within 0 s");
    }

    #[test]
    fn a_queue_url_without_a_host_is_refused() {
        assert!(Target::parse("http:///q").unwrap_err().ends_with("no host"));
    }

    struct Unreachable(HttpFailure);

    impl InProcessHost for Unreachable {
        fn handle(&self, _: HostRequest) -> HostFuture {
            let failure = self.0.clone();
            Box::pin(std::future::ready(Err(failure)))
        }
    }

    #[tokio::test]
    async fn a_queue_that_cannot_be_reached_is_named_by_the_transport_failure() {
        mount_host(
            "sqs-down.fake",
            Arc::new(Unreachable(HttpFailure::Transport(
                "connection reset".into(),
            ))),
        );
        let err = publish(&keyed(), &cfg("http://sqs-down.fake/0/q"), &message())
            .await
            .unwrap_err();
        assert_eq!(err, "sqs: connection reset");
        mount_host(
            "sqs-refused.fake",
            Arc::new(Unreachable(HttpFailure::Refused("blocked address".into()))),
        );
        let err = publish(&keyed(), &cfg("http://sqs-refused.fake/0/q"), &message())
            .await
            .unwrap_err();
        assert_eq!(err, "sqs: blocked address");
    }
}
