//! The Redis channel: a minimal RESP2 client, one connection per publish.

use std::time::Duration;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use vigie_core::config::{Redis, RedisMode};

use super::Message;

const DEFAULT_PORT: u16 = 6379;
/// The longest reply line or bulk this client reads; the replies it asks for are a few bytes.
const MAX_REPLY: usize = 64 * 1024;

/// Add `message` once to `cfg.key` as `cfg.mode` says.
pub async fn publish(cfg: &Redis, message: &Message) -> Result<(), String> {
    let target = Target::parse(&cfg.url)?;
    within(
        &target,
        cfg.timeout_seconds,
        Box::pin(send(&target, cfg, message)),
    )
    .await
}

type Attempt<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>>;

/// `attempt`, given up on after `seconds`.
async fn within(target: &Target, seconds: u64, attempt: Attempt<'_>) -> Result<(), String> {
    match tokio::time::timeout(Duration::from_secs(seconds), attempt).await {
        Ok(done) => done,
        Err(_) => Err(format!(
            "redis {}: no answer within {seconds}s",
            target.address()
        )),
    }
}

async fn send(target: &Target, cfg: &Redis, message: &Message) -> Result<(), String> {
    let at = target.address();
    let stream = TcpStream::connect((target.host.as_str(), target.port))
        .await
        .map_err(|e| format!("redis {at}: cannot connect: {e}"))?;
    converse(Box::new(stream), target, cfg, message).await
}

/// A connection the client talks over: a TCP stream, or an in-memory pipe in a test.
trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}

/// Send the commands over `stream` (AUTH, SELECT, then the publish, pipelined) and read one reply for each.
async fn converse(
    stream: Box<dyn Wire>,
    target: &Target,
    cfg: &Redis,
    message: &Message,
) -> Result<(), String> {
    let at = target.address();
    let (read, mut write) = tokio::io::split(stream);
    let mut read = BufReader::new(read);

    let mut commands: Vec<(&str, Vec<u8>)> = Vec::new();
    if let Some(password) = &target.password {
        let mut args: Vec<&[u8]> = vec![b"AUTH"];
        if let Some(user) = &target.user {
            args.push(user.as_bytes());
        }
        args.push(password.as_bytes());
        commands.push(("AUTH", encode(&args)));
    }
    if target.db != 0 {
        let db = target.db.to_string();
        commands.push(("SELECT", encode(&[b"SELECT", db.as_bytes()])));
    }
    commands.push(publish_command(cfg, message));

    let mut wire = Vec::new();
    for (_, bytes) in &commands {
        wire.extend_from_slice(bytes);
    }
    write
        .write_all(&wire)
        .await
        .map_err(|e| format!("redis {at}: cannot send: {e}"))?;
    for (name, _) in &commands {
        match read_reply(&mut read).await {
            Ok(Reply::Error(why)) | Err(why) => return Err(format!("redis {at}: {name}: {why}")),
            Ok(_) => {}
        }
    }
    Ok(())
}

fn publish_command(cfg: &Redis, message: &Message) -> (&'static str, Vec<u8>) {
    let key = cfg.key.as_bytes();
    let body = message.body.as_bytes();
    match cfg.mode {
        RedisMode::Stream => (
            "XADD",
            encode(&[
                b"XADD",
                key,
                b"*",
                b"id",
                message.id.as_bytes(),
                b"type",
                message.kind.as_bytes(),
                b"body",
                body,
            ]),
        ),
        RedisMode::List => ("RPUSH", encode(&[b"RPUSH", key, body])),
        RedisMode::Pubsub => ("PUBLISH", encode(&[b"PUBLISH", key, body])),
    }
}

/// One command as a RESP array of bulk strings.
fn encode(args: &[&[u8]]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", args.len()).into_bytes();
    for arg in args {
        out.extend_from_slice(format!("${}\r\n", arg.len()).as_bytes());
        out.extend_from_slice(arg);
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum Reply {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
}

async fn read_line<R: AsyncBufRead + Unpin>(read: &mut R) -> Result<String, String> {
    let mut line = Vec::new();
    let got = read
        .take(MAX_REPLY.try_into().unwrap_or(u64::MAX))
        .read_until(b'\n', &mut line)
        .await
        .map_err(|e| format!("cannot read the reply: {e}"))?;
    if got == 0 {
        return Err("the server closed the connection".to_owned());
    }
    let Some(line) = line
        .strip_suffix(b"\r\n")
        .map(|l| String::from_utf8_lossy(l).into_owned())
    else {
        return Err("a malformed reply".to_owned());
    };
    Ok(line)
}

async fn read_reply<R: AsyncBufRead + Unpin>(read: &mut R) -> Result<Reply, String> {
    let line = read_line(read).await?;
    let (kind, rest) = line.split_at_checked(1).unwrap_or(("", ""));
    match kind {
        "+" => Ok(Reply::Simple(rest.to_owned())),
        "-" => Ok(Reply::Error(rest.to_owned())),
        ":" => rest
            .parse()
            .map(Reply::Integer)
            .map_err(|_| "a malformed integer reply".to_owned()),
        "$" => {
            let len: i64 = rest
                .parse()
                .map_err(|_| "a malformed bulk reply".to_owned())?;
            if len < 0 {
                return Ok(Reply::Bulk(None));
            }
            let len = usize::try_from(len).map_err(|_| "a malformed bulk reply".to_owned())?;
            if len > MAX_REPLY {
                return Err("a bulk reply too long".to_owned());
            }
            let mut bulk = vec![0; len + 2];
            read.read_exact(&mut bulk)
                .await
                .map_err(|e| format!("cannot read the reply: {e}"))?;
            bulk.truncate(len);
            Ok(Reply::Bulk(Some(bulk)))
        }
        _ => Err("an unexpected reply".to_owned()),
    }
}

/// A parsed `redis://[user:pass@]host[:port][/db]`.
#[derive(Debug, PartialEq, Eq)]
struct Target {
    host: String,
    port: u16,
    user: Option<String>,
    password: Option<String>,
    db: u32,
}

impl Target {
    fn parse(url: &str) -> Result<Target, String> {
        let Some(rest) = url.strip_prefix("redis://") else {
            return Err(if url.starts_with("rediss://") {
                "redis: rediss:// (TLS) is not supported; use redis://"
            } else {
                "redis: the url must be redis://[user:pass@]host[:port][/db]"
            }
            .to_owned());
        };
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, authority),
        };
        let (host, port) = split_host_port(hostport)?;
        let (user, password) = match userinfo {
            None => (None, None),
            Some(info) => match info.split_once(':') {
                Some((user, pass)) => (
                    Some(percent_decode(user)).filter(|u| !u.is_empty()),
                    Some(percent_decode(pass)),
                ),
                None => (None, Some(percent_decode(info))),
            },
        };
        let db = match path.trim_end_matches('/') {
            "" => 0,
            db => db
                .parse()
                .map_err(|_| "redis: the database in the url is not a number".to_owned())?,
        };
        Ok(Target {
            host,
            port,
            user,
            password,
            db,
        })
    }

    fn address(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn split_host_port(hostport: &str) -> Result<(String, u16), String> {
    let bad_port = || "redis: the port in the url is not a number".to_owned();
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (host, after) = v6
            .split_once(']')
            .ok_or_else(|| "redis: the host in the url is malformed".to_owned())?;
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            None => return Err("redis: the host in the url is malformed".to_owned()),
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    if host.is_empty() {
        return Err("redis: the url names no host".to_owned());
    }
    let port = match port {
        None | Some("") => DEFAULT_PORT,
        Some(port) => port.parse().map_err(|_| bad_port())?,
    };
    Ok((host.to_owned(), port))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while let Some(&byte) = bytes.get(at) {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let (b'%', Some(decoded)) = (byte, hex) {
            out.push(decoded);
            at += 3;
        } else {
            out.push(byte);
            at += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    fn target(url: &str) -> Target {
        Target::parse(url).unwrap()
    }

    #[test]
    fn a_bare_host_takes_the_default_port_and_database() {
        assert_eq!(
            target("redis://cache"),
            Target {
                host: "cache".into(),
                port: 6379,
                user: None,
                password: None,
                db: 0
            }
        );
    }

    #[test]
    fn credentials_port_and_database_are_read_and_decoded() {
        assert_eq!(
            target("redis://bob:p%40ss:w@10.0.0.1:6380/3"),
            Target {
                host: "10.0.0.1".into(),
                port: 6380,
                user: Some("bob".into()),
                password: Some("p@ss:w".into()),
                db: 3
            }
        );
        let only_password = target("redis://:secret@h/");
        assert_eq!(
            (only_password.user, only_password.password.as_deref()),
            (None, Some("secret"))
        );
        let v6 = target("redis://[::1]:7000");
        assert_eq!((v6.host.as_str(), v6.port), ("::1", 7000));
        assert_eq!(v6.address(), "[::1]:7000");
    }

    #[test]
    fn other_urls_are_refused_without_quoting_credentials() {
        for url in [
            "rediss://u:hunter2@h",
            "http://h",
            "redis://",
            "redis://u:hunter2@h:x",
            "redis://u:hunter2@h/notadb",
        ] {
            let why = Target::parse(url).unwrap_err();
            assert!(why.starts_with("redis: "), "{why}");
            assert!(!why.contains("hunter2"), "{why}");
        }
        assert!(Target::parse("rediss://h").unwrap_err().contains("TLS"));
    }

    #[test]
    fn a_command_is_a_resp_array_of_bulk_strings() {
        assert_eq!(
            encode(&[b"RPUSH", b"k", "é\r\n".as_bytes()]),
            b"*3\r\n$5\r\nRPUSH\r\n$1\r\nk\r\n$4\r\n\xc3\xa9\r\n\r\n"
        );
        let cfg = Redis {
            key: "q".into(),
            mode: RedisMode::Stream,
            ..Redis::default()
        };
        let message = Message {
            id: "I".into(),
            kind: "t".into(),
            body: "{}".into(),
        };
        let (name, bytes) = publish_command(&cfg, &message);
        assert_eq!(name, "XADD");
        assert_eq!(
            bytes,
            b"*9\r\n$4\r\nXADD\r\n$1\r\nq\r\n$1\r\n*\r\n$2\r\nid\r\n$1\r\nI\r\n$4\r\ntype\r\n$1\r\nt\r\n$4\r\nbody\r\n$2\r\n{}\r\n"
        );
    }

    async fn reply(bytes: &[u8]) -> Result<Reply, String> {
        let mut bytes = bytes;
        read_reply(&mut bytes).await
    }

    #[tokio::test]
    async fn replies_parse_by_their_type() {
        assert_eq!(reply(b"+OK\r\n").await, Ok(Reply::Simple("OK".into())));
        assert_eq!(
            reply(b"-ERR boom\r\n").await,
            Ok(Reply::Error("ERR boom".into()))
        );
        assert_eq!(reply(b":-12\r\n").await, Ok(Reply::Integer(-12)));
        assert_eq!(
            reply(b"$5\r\nhe\r\nl\r\n").await,
            Ok(Reply::Bulk(Some(b"he\r\nl".to_vec())))
        );
        assert_eq!(reply(b"$-1\r\n").await, Ok(Reply::Bulk(None)));
        assert!(reply(b"").await.is_err());
        assert!(reply(b"*1\r\n").await.is_err());
        assert!(reply(b"+OK").await.is_err());
        assert!(reply(b"$3\r\nab").await.is_err());
    }

    #[test]
    fn list_and_pubsub_modes_send_the_body_alone() {
        let message = Message {
            id: "I".into(),
            kind: "t".into(),
            body: "{}".into(),
        };
        let with = |mode| Redis {
            key: "q".into(),
            mode,
            ..Redis::default()
        };
        assert_eq!(
            publish_command(&with(RedisMode::List), &message),
            (
                "RPUSH",
                b"*3\r\n$5\r\nRPUSH\r\n$1\r\nq\r\n$2\r\n{}\r\n".to_vec()
            )
        );
        assert_eq!(
            publish_command(&with(RedisMode::Pubsub), &message),
            (
                "PUBLISH",
                b"*3\r\n$7\r\nPUBLISH\r\n$1\r\nq\r\n$2\r\n{}\r\n".to_vec()
            )
        );
    }

    #[tokio::test]
    async fn malformed_replies_say_what_was_wrong() {
        assert_eq!(
            reply(b":x\r\n").await,
            Err("a malformed integer reply".into())
        );
        assert_eq!(reply(b"$x\r\n").await, Err("a malformed bulk reply".into()));
        assert_eq!(
            reply(format!("${}\r\n", MAX_REPLY + 1).as_bytes()).await,
            Err("a bulk reply too long".into())
        );
        assert_eq!(reply(b"?\r\n").await, Err("an unexpected reply".into()));
        assert_eq!(reply(b"+OK").await, Err("a malformed reply".into()));
        assert_eq!(
            reply(b"").await,
            Err("the server closed the connection".into())
        );
        assert!(
            reply(b"$3\r\nab")
                .await
                .unwrap_err()
                .starts_with("cannot read the reply")
        );
    }

    #[test]
    fn a_malformed_ipv6_host_is_refused() {
        for url in ["redis://[::1", "redis://[::1]x", "redis://[::1]:p"] {
            assert!(Target::parse(url).is_err(), "{url}");
        }
        assert_eq!(
            Target::parse("redis://[::1").unwrap_err(),
            "redis: the host in the url is malformed"
        );
    }

    #[test]
    fn an_unset_port_after_the_colon_takes_the_default() {
        assert_eq!(target("redis://h:").port, 6379);
        assert_eq!(target("redis://[::1]:").port, 6379);
    }

    #[test]
    fn a_bare_percent_is_kept_when_no_hex_follows() {
        assert_eq!(target("redis://:100%@h").password.as_deref(), Some("100%"));
        assert_eq!(target("redis://:a%2@h").password.as_deref(), Some("a%2"));
    }

    #[tokio::test]
    async fn publishing_to_a_bad_url_fails_before_any_connection() {
        let cfg = Redis {
            url: "rediss://h".into(),
            ..Redis::default()
        };
        let message = Message {
            id: "I".into(),
            kind: "t".into(),
            body: "{}".into(),
        };
        let why = publish(&cfg, &message).await.unwrap_err();
        assert!(why.contains("TLS"), "{why}");
    }

    fn message() -> Message {
        Message {
            id: "I".into(),
            kind: "t".into(),
            body: "{}".into(),
        }
    }

    fn cfg(mode: RedisMode) -> Redis {
        Redis {
            key: "q".into(),
            mode,
            ..Redis::default()
        }
    }

    /// Run `converse` against a server that answers `replies` once it has read everything the client sends, and
    /// return the client's verdict with the bytes it sent.
    async fn talk(url: &str, mode: RedisMode, replies: &[u8]) -> (Result<(), String>, Vec<u8>) {
        let (client, mut server) = tokio::io::duplex(4096);
        let target = target(url);
        let sent = tokio::spawn({
            let replies = replies.to_vec();
            async move {
                let mut seen = Vec::new();
                let mut chunk = [0_u8; 1024];
                // The client writes its whole pipeline before reading: the first read is all of it.
                let got = server.read(&mut chunk).await.unwrap();
                seen.extend_from_slice(&chunk[..got]);
                server.write_all(&replies).await.unwrap();
                seen
            }
        });
        let done = converse(Box::new(client), &target, &cfg(mode), &message()).await;
        (done, sent.await.unwrap())
    }

    #[tokio::test]
    async fn a_plain_publish_sends_only_the_publish_command() {
        let (done, sent) = talk("redis://cache", RedisMode::List, b":1\r\n").await;
        assert_eq!(done, Ok(()));
        assert_eq!(sent, b"*3\r\n$5\r\nRPUSH\r\n$1\r\nq\r\n$2\r\n{}\r\n");
    }

    #[tokio::test]
    async fn auth_and_select_go_first_with_the_user_when_the_url_has_one() {
        let (done, sent) = talk(
            "redis://bob:pw@cache:6380/2",
            RedisMode::Pubsub,
            b"+OK\r\n+OK\r\n:0\r\n",
        )
        .await;
        assert_eq!(done, Ok(()));
        assert_eq!(
            sent,
            [
                &b"*3\r\n$4\r\nAUTH\r\n$3\r\nbob\r\n$2\r\npw\r\n"[..],
                b"*2\r\n$6\r\nSELECT\r\n$1\r\n2\r\n",
                b"*3\r\n$7\r\nPUBLISH\r\n$1\r\nq\r\n$2\r\n{}\r\n",
            ]
            .concat()
        );
    }

    #[tokio::test]
    async fn a_password_alone_authenticates_without_a_user() {
        let (done, sent) = talk("redis://:pw@cache", RedisMode::List, b"+OK\r\n:1\r\n").await;
        assert_eq!(done, Ok(()));
        assert!(sent.starts_with(b"*2\r\n$4\r\nAUTH\r\n$2\r\npw\r\n"));
    }

    #[tokio::test]
    async fn the_failing_command_is_named_with_the_servers_error() {
        let (done, _) = talk(
            "redis://:wrong@cache:6380",
            RedisMode::List,
            b"-WRONGPASS invalid\r\n",
        )
        .await;
        assert_eq!(
            done,
            Err("redis cache:6380: AUTH: WRONGPASS invalid".to_owned())
        );
        let (done, _) = talk("redis://cache", RedisMode::Stream, b"-ERR wrong type\r\n").await;
        assert_eq!(
            done,
            Err("redis cache:6379: XADD: ERR wrong type".to_owned())
        );
        let (done, _) = talk("redis://cache/4", RedisMode::List, b"+OK\r\n-READONLY\r\n").await;
        assert_eq!(done, Err("redis cache:6379: RPUSH: READONLY".to_owned()));
    }

    #[tokio::test]
    async fn a_server_that_hangs_up_before_answering_fails_the_publish() {
        let (done, _) = talk("redis://cache", RedisMode::List, b"").await;
        assert_eq!(
            done,
            Err("redis cache:6379: RPUSH: the server closed the connection".to_owned())
        );
    }

    #[tokio::test]
    async fn a_server_that_is_gone_before_the_commands_fails_the_send() {
        let (client, server) = tokio::io::duplex(8);
        drop(server);
        let done = converse(
            Box::new(client),
            &target("redis://cache"),
            &cfg(RedisMode::List),
            &message(),
        )
        .await;
        let why = done.unwrap_err();
        assert!(why.starts_with("redis cache:6379: cannot send: "), "{why}");
    }

    #[tokio::test]
    async fn an_attempt_that_outlasts_the_timeout_is_given_up_on_naming_the_server() {
        let hangs: Attempt<'_> = Box::pin(std::future::pending());
        let why = within(&target("redis://cache:6380"), 0, hangs)
            .await
            .unwrap_err();
        assert_eq!(why, "redis cache:6380: no answer within 0s");
        let done: Attempt<'_> = Box::pin(std::future::ready(Err("redis x: boom".to_owned())));
        assert_eq!(
            within(&target("redis://cache"), 5, done).await,
            Err("redis x: boom".to_owned())
        );
    }

    #[test]
    fn a_password_without_a_user_has_no_colon_in_the_userinfo() {
        let only = target("redis://s%3Dcret@cache");
        assert_eq!(
            (only.user, only.password.as_deref()),
            (None, Some("s=cret"))
        );
    }
}
