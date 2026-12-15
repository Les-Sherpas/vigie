//! The AMQP 0-9-1 channel (`RabbitMQ`): one connection, channel and confirmed publish per event, then closed. The
//! exchange belongs to the operators and is never declared: a missing one makes the broker close the channel, which is
//! an error naming it.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use amqprs::callbacks::ChannelCallback;
use amqprs::channel::{BasicPublishArguments, Channel, ConfirmSelectArguments};
use amqprs::connection::{Connection, OpenConnectionArguments};
use amqprs::security::SecurityCredentials;
use amqprs::{Ack, BasicProperties, Cancel, CloseChannel, Nack, Return};
use async_trait::async_trait;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use vigie_core::config::Amqp;

use super::Message;

/// What the broker said about the one message, or about the channel.
enum Said {
    Ack,
    Nack,
    Closed(String),
}

struct Watch(UnboundedSender<Said>);

#[async_trait]
impl ChannelCallback for Watch {
    async fn close(
        &mut self,
        _channel: &Channel,
        close: CloseChannel,
    ) -> Result<(), amqprs::error::Error> {
        let _ = self.0.send(Said::Closed(close.to_string()));
        Ok(())
    }

    async fn cancel(
        &mut self,
        _channel: &Channel,
        _cancel: Cancel,
    ) -> Result<(), amqprs::error::Error> {
        Ok(())
    }

    async fn flow(
        &mut self,
        _channel: &Channel,
        _active: bool,
    ) -> Result<bool, amqprs::error::Error> {
        Ok(true)
    }

    async fn publish_ack(&mut self, _channel: &Channel, _ack: Ack) {
        let _ = self.0.send(Said::Ack);
    }

    async fn publish_nack(&mut self, _channel: &Channel, _nack: Nack) {
        let _ = self.0.send(Said::Nack);
    }

    async fn publish_return(
        &mut self,
        _channel: &Channel,
        _ret: Return,
        _basic_properties: BasicProperties,
        _content: Vec<u8>,
    ) {
    }
}

/// Publish `message` once to `cfg.exchange` under `cfg.routing_key` (`{type}` replaced), and wait for the broker's
/// confirmation, all within `cfg.timeout_seconds`.
pub async fn publish(cfg: &Amqp, message: &Message) -> Result<(), String> {
    let shown = redact(&cfg.url);
    let limit = Duration::from_secs(cfg.timeout_seconds);
    let done = tokio::time::timeout(limit, send(cfg, message, &shown))
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "amqp {shown}: no confirmation within {}s",
                cfg.timeout_seconds
            ))
        });
    done.map_err(|why| scrub(&why, &cfg.url))
}

async fn send(cfg: &Amqp, message: &Message, shown: &str) -> Result<(), String> {
    for (what, value) in [("id", &message.id), ("type", &message.kind)] {
        if value.len() > 255 {
            return Err(format!("amqp {shown}: the event {what} is over 255 bytes"));
        }
    }
    let args = connection_arguments(&cfg.url).map_err(|why| format!("amqp {shown}: {why}"))?;
    let connection = Connection::open(&args)
        .await
        .map_err(|e| format!("amqp {shown}: cannot connect: {e}"))?;
    let done = confirmed(&connection, cfg, message, shown).await;
    let _ = connection.close().await;
    done
}

async fn confirmed(
    connection: &Connection,
    cfg: &Amqp,
    message: &Message,
    shown: &str,
) -> Result<(), String> {
    let at = format!("amqp {shown} exchange {:?}", cfg.exchange);
    let channel = connection
        .open_channel(None)
        .await
        .map_err(|e| format!("{at}: cannot open a channel: {e}"))?;
    let (told, mut hears) = unbounded_channel();
    channel
        .register_callback(Watch(told))
        .await
        .map_err(|e| format!("{at}: cannot watch the channel: {e}"))?;
    let done = async {
        channel
            .confirm_select(ConfirmSelectArguments::default())
            .await
            .map_err(|e| format!("{at}: cannot enable confirms: {e}"))?;
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let properties = BasicProperties::default()
            .with_content_type("application/json")
            .with_delivery_mode(2)
            .with_message_id(&message.id)
            .with_message_type(&message.kind)
            .with_timestamp(stamp)
            .finish();
        let args = BasicPublishArguments::new(&cfg.exchange, &routing_key(cfg, &message.kind));
        channel
            .basic_publish(properties, message.body.clone().into_bytes(), args)
            .await
            .map_err(|e| format!("{at}: cannot publish: {e}"))?;
        confirmation(hears.recv().await, &at)
    }
    .await;
    let _ = channel.close().await;
    done
}

/// What the broker's first word after the publish means for it.
fn confirmation(said: Option<Said>, at: &str) -> Result<(), String> {
    match said {
        Some(Said::Ack) => Ok(()),
        Some(Said::Nack) => Err(format!("{at}: the broker refused the message")),
        Some(Said::Closed(why)) => Err(format!("{at}: the broker closed the channel: {why}")),
        None => Err(format!(
            "{at}: the connection was lost before the confirmation"
        )),
    }
}

fn routing_key(cfg: &Amqp, kind: &str) -> String {
    cfg.routing_key.replace("{type}", kind)
}

/// The connection arguments of `url`. The URI parser unwraps a query pair without `=`, so that is refused first.
fn connection_arguments(url: &str) -> Result<OpenConnectionArguments, String> {
    if let Some((_, query)) = url.split_once('?')
        && query.split('&').any(|pair| !pair.contains('='))
    {
        return Err("the url's query is not key=value pairs".to_owned());
    }
    let mut args = OpenConnectionArguments::try_from(url).map_err(|e| format!("bad url: {e}"))?;
    // The parser keeps percent-escapes (`%2f` is the vhost `/`, `%40` an `@` in a password) as they are.
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let (authority, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
    if let Some((user_info, _)) = authority.rsplit_once('@') {
        let (user, password) = user_info.split_once(':').unwrap_or((user_info, "guest"));
        args.credentials(SecurityCredentials::new_plain(
            &percent_decode(user),
            &percent_decode(password),
        ));
    }
    let vhost = tail
        .strip_prefix('/')
        .map_or("", |t| t.split('?').next().unwrap_or(""));
    if !vhost.is_empty() {
        args.virtual_host(&percent_decode(vhost));
    }
    Ok(args)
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

/// `url` without its user and password.
fn redact(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<url>".to_owned();
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{tail}")
}

/// `text` with the url's password, if it has one, masked.
fn scrub(text: &str, url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else {
        return text.to_owned();
    };
    let authority = &rest[..rest.find(['/', '?']).unwrap_or(rest.len())];
    let Some((user_info, _)) = authority.rsplit_once('@') else {
        return text.to_owned();
    };
    let mut text = text.replace(user_info, "***");
    if let Some((_, password)) = user_info.split_once(':')
        && !password.is_empty()
    {
        text = text.replace(password, "***");
    }
    text
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_routing_key_carries_the_type() {
        let cfg = Amqp::default();
        assert_eq!(routing_key(&cfg, "todo.closed"), "vigie.todo.closed");
        let fixed = Amqp {
            routing_key: "events".to_owned(),
            ..Amqp::default()
        };
        assert_eq!(routing_key(&fixed, "todo.closed"), "events");
        let twice = Amqp {
            routing_key: "{type}.{type}".to_owned(),
            ..Amqp::default()
        };
        assert_eq!(routing_key(&twice, "a.b"), "a.b.a.b");
    }

    #[test]
    fn credentials_are_stripped_from_the_url() {
        assert_eq!(
            redact("amqp://user:s3cret@host:5672/vh"),
            "amqp://host:5672/vh"
        );
        assert_eq!(
            redact("amqps://user@host/%2f?heartbeat=5"),
            "amqps://host/%2f?heartbeat=5"
        );
        assert_eq!(redact("amqp://host"), "amqp://host");
        assert_eq!(redact("amqp://u:p@w@host:1"), "amqp://host:1");
        assert_eq!(redact("not a url"), "<url>");
    }

    #[test]
    fn a_password_in_an_error_is_masked() {
        let url = "amqp://user:s3cret@host/";
        assert_eq!(
            scrub("refused for amqp://user:s3cret@host/", url),
            "refused for amqp://***@host/"
        );
        assert_eq!(scrub("nothing here", "amqp://host/"), "nothing here");
    }

    #[test]
    fn a_url_is_parsed_with_its_vhost_and_default_port() {
        assert!(connection_arguments("amqp://u:p@host/vh").is_ok());
        assert!(connection_arguments("http://host").is_err());
        assert!(connection_arguments("amqp://host?heartbeat").is_err());
    }

    #[test]
    fn escapes_in_the_vhost_and_credentials_are_decoded() {
        assert_eq!(percent_decode("a%2fb%40c%zz%4"), "a/b@c%zz%4");
        let args = connection_arguments("amqp://us%40er:p%3Aw@host/%2f").unwrap();
        assert_eq!(args.get_virtual_host(), "/");
        let named = connection_arguments("amqp://host/a%2fb").unwrap();
        assert_eq!(named.get_virtual_host(), "a/b");
        let plain = connection_arguments("amqp://host").unwrap();
        assert_eq!(plain.get_virtual_host(), "/");
    }

    fn message(id: &str, kind: &str) -> Message {
        Message {
            id: id.to_owned(),
            kind: kind.to_owned(),
            body: "{}".to_owned(),
        }
    }

    #[tokio::test]
    async fn an_event_id_or_type_over_255_bytes_is_refused_before_connecting() {
        let cfg = Amqp {
            url: "amqp://user:s3cret@broker.invalid/".to_owned(),
            ..Amqp::default()
        };
        let long = "x".repeat(256);
        let id = publish(&cfg, &message(&long, "t")).await.unwrap_err();
        assert_eq!(
            id,
            "amqp amqp://broker.invalid/: the event id is over 255 bytes"
        );
        let kind = publish(&cfg, &message("I", &long)).await.unwrap_err();
        assert_eq!(
            kind,
            "amqp amqp://broker.invalid/: the event type is over 255 bytes"
        );
        let exactly = publish(
            &Amqp {
                url: "amqp://host?heartbeat".to_owned(),
                ..Amqp::default()
            },
            &message(&"x".repeat(255), "t"),
        )
        .await
        .unwrap_err();
        assert!(
            exactly.contains("the url's query is not key=value pairs"),
            "{exactly}"
        );
    }

    #[tokio::test]
    async fn a_bad_url_is_reported_without_its_password() {
        let cfg = Amqp {
            url: "http://user:s3cret@host/?bad".to_owned(),
            ..Amqp::default()
        };
        let why = publish(&cfg, &message("I", "t")).await.unwrap_err();
        assert!(why.starts_with("amqp http://host/?bad: "), "{why}");
        assert!(!why.contains("s3cret"), "{why}");
    }

    #[test]
    fn a_url_without_a_scheme_is_left_unscrubbed() {
        assert_eq!(scrub("oops", "no-scheme"), "oops");
    }

    #[test]
    fn a_user_without_a_password_defaults_to_guest_and_is_masked() {
        let args = connection_arguments("amqp://solo@host").unwrap();
        assert_eq!(args.get_virtual_host(), "/");
        assert_eq!(scrub("hello solo", "amqp://solo@host"), "hello ***");
    }

    #[test]
    fn only_an_ack_confirms_the_publish() {
        let at = "amqp amqp://h/ exchange \"vigie\"";
        assert_eq!(confirmation(Some(Said::Ack), at), Ok(()));
        assert_eq!(
            confirmation(Some(Said::Nack), at),
            Err(format!("{at}: the broker refused the message"))
        );
        assert_eq!(
            confirmation(Some(Said::Closed("406 PRECONDITION_FAILED".into())), at),
            Err(format!(
                "{at}: the broker closed the channel: 406 PRECONDITION_FAILED"
            ))
        );
        assert_eq!(
            confirmation(None, at),
            Err(format!(
                "{at}: the connection was lost before the confirmation"
            ))
        );
    }
}
