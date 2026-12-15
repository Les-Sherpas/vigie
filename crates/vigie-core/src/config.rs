//! `vigie.json`, the daemon's settings (spec §2.1): read by `vigied` and the CLI, written whole by `vigie init`.
//! A key left out takes its default; an unknown key is refused, so a typo never silently runs on a default.
//! `VIGIE_LISTEN`, `VIGIE_WEBHOOK_URL` and `VIGIE_MIMIC_URL` override the file.
//! A file Vigie 0.1 wrote still loads: its `overlord` key is read as `delivery.webhook.url` (`LegacyOverlord`).

use std::io::ErrorKind;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::json::dumps;
use crate::state::ConfigDir;
use crate::{Env, Error};

/// The age key secrets are sealed to unless `age.recipient` names another.
pub const DEFAULT_RECIPIENT: &str =
    "age1a83ee8atea5gq7mu7mjvjazwnyuy26aejtcfm37ffayepkzjkamstur93z";

/// Everything `vigie.json` holds.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The address `vigied` serves, `host:port`.
    pub listen: String,
    /// Whether `listen` may be a non-loopback address (the server case, a tailnet address).
    pub listen_public: bool,
    pub delivery: Delivery,
    pub mimic: Mimic,
    pub timezone: String,
    pub backup: Backup,
    pub age: Age,
}

/// How events leave Vigie: each channel is optional and independent; a channel left unconfigured delivers nothing and
/// is never an error.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Delivery {
    pub webhook: Webhook,
    /// `RabbitMQ` (AMQP 0-9-1): publish each event to an exchange; null is off.
    pub amqp: Option<Amqp>,
    /// An SQS-compatible queue: send each event as a message; null is off.
    pub sqs: Option<Sqs>,
    /// Redis: add each event to a stream, push it on a list or publish it on a channel; null is off.
    pub redis: Option<Redis>,
}

/// The AMQP channel. Fire and forget: one publish per event, a failure is logged and not retried. Subscribers bind
/// their own queues to `exchange`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Amqp {
    /// `amqp://user:pass@host:5672/vhost` (`amqps://` for TLS).
    pub url: String,
    /// The exchange published to; empty is the default exchange (then `routing_key` names a queue).
    pub exchange: String,
    /// The routing key; `{type}` is replaced by the event's type.
    pub routing_key: String,
    pub timeout_seconds: u64,
}

/// The SQS channel: `SendMessage` to `queue_url`, signed with AWS Signature V4 from the daemon's
/// `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and optional `AWS_SESSION_TOKEN`. Fire and forget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Sqs {
    /// `https://sqs.<region>.amazonaws.com/<account>/<queue>`, or any SQS-compatible endpoint's queue URL.
    pub queue_url: String,
    pub region: String,
    pub timeout_seconds: u64,
}

/// The Redis channel. Fire and forget.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Redis {
    /// `redis://[user:pass@]host:6379[/db]`.
    pub url: String,
    pub mode: RedisMode,
    /// The stream, list or channel name.
    pub key: String,
    pub timeout_seconds: u64,
}

/// `stream`: `XADD key * id <id> type <type> body <message>`. `list`: `RPUSH key <message>`. `pubsub`:
/// `PUBLISH key <message>` (only subscribers connected at that moment receive it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedisMode {
    Stream,
    List,
    Pubsub,
}

impl Default for Amqp {
    fn default() -> Amqp {
        Amqp {
            url: String::new(),
            exchange: "vigie".to_owned(),
            routing_key: "vigie.{type}".to_owned(),
            timeout_seconds: 10,
        }
    }
}

impl Default for Sqs {
    fn default() -> Sqs {
        Sqs {
            queue_url: String::new(),
            region: "us-east-1".to_owned(),
            timeout_seconds: 10,
        }
    }
}

impl Default for Redis {
    fn default() -> Redis {
        Redis {
            url: String::new(),
            mode: RedisMode::Stream,
            key: "vigie:events".to_owned(),
            timeout_seconds: 10,
        }
    }
}

/// The webhook channel: at-least-once HTTP delivery with a bounded number of retries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Webhook {
    /// Where each event is sent, one HTTP POST per event; null switches the channel off.
    pub url: Option<String>,
    /// How long one attempt waits for the receiver's answer.
    pub timeout_seconds: u64,
    /// Attempts after the first one before the event is marked failed (kept, never dropped); 0 tries once.
    pub retries: u32,
    pub backoff: Backoff,
}

/// The wait between two attempts of one event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Backoff {
    pub strategy: BackoffStrategy,
    pub base_seconds: u64,
    pub max_seconds: u64,
}

/// `fixed`: always `base_seconds`. `exponential`: `base_seconds` doubling per retry up to `max_seconds`.
/// `exponential_jitter`: a uniform wait between 0 and the exponential one ("full jitter").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackoffStrategy {
    Fixed,
    Exponential,
    ExponentialJitter,
}

/// Where model calls go.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mimic {
    pub url: String,
}

/// The daily sealed backup: `dir` null means `state/backups`; `keep` daily backups stay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Backup {
    pub dir: Option<String>,
    pub keep: u32,
}

/// The age key secrets are sealed to, and the identity file that opens them (null: `$SOPS_AGE_KEY_FILE`, else
/// `~/.config/sops/age/keys.txt`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Age {
    pub recipient: String,
    pub identity: Option<String>,
}

/// Vigie 0.1's `overlord` key: the webhook's address in two parts, `{url}{events_path}`, which 0.2 moved to
/// `delivery.webhook.url`. The file is read as is and never rewritten, so the 0.1 binary still reads it after a
/// rollback; `vigied` logs the [`LegacyNote`] at each boot until the key is renamed.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct LegacyOverlord {
    url: String,
    events_path: String,
}

impl Default for LegacyOverlord {
    fn default() -> LegacyOverlord {
        LegacyOverlord {
            url: "http://127.0.0.1:7380".to_owned(),
            events_path: "/api/vigie/events".to_owned(),
        }
    }
}

/// What a file still written in an earlier release's shape says to change, for `vigied`'s log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyNote(pub String);

impl Default for Config {
    fn default() -> Config {
        Config {
            listen: "127.0.0.1:8790".to_owned(),
            listen_public: false,
            delivery: Delivery::default(),
            mimic: Mimic::default(),
            timezone: "Europe/Paris".to_owned(),
            backup: Backup::default(),
            age: Age::default(),
        }
    }
}

impl Default for Webhook {
    fn default() -> Webhook {
        Webhook {
            url: None,
            timeout_seconds: 10,
            retries: 20,
            backoff: Backoff::default(),
        }
    }
}

impl Default for Backoff {
    fn default() -> Backoff {
        Backoff {
            strategy: BackoffStrategy::Exponential,
            base_seconds: 1,
            max_seconds: 300,
        }
    }
}

impl Default for Mimic {
    fn default() -> Mimic {
        Mimic {
            url: "http://localhost:8787".to_owned(),
        }
    }
}

impl Default for Backup {
    fn default() -> Backup {
        Backup {
            dir: None,
            keep: 14,
        }
    }
}

impl Default for Age {
    fn default() -> Age {
        Age {
            recipient: DEFAULT_RECIPIENT.to_owned(),
            identity: None,
        }
    }
}

impl Config {
    /// `text` as `vigie.json`; `shown` names the file in a refusal.
    pub fn parse(text: &str, shown: &str) -> Result<Config, Error> {
        Config::parse_noting(text, shown).map(|(config, _)| config)
    }

    /// [`Config::parse`], with the note naming the earlier release's key the file still holds.
    pub fn parse_noting(text: &str, shown: &str) -> Result<(Config, Option<LegacyNote>), Error> {
        let refused = |e: serde_json::Error| Error::refused(format!("{shown}: {e}"));
        let mut value: Value = serde_json::from_str(text).map_err(refused)?;
        let Some(legacy) = value.as_object_mut().and_then(|o| o.remove("overlord")) else {
            // Parsed from the text again so a refusal keeps its line and column.
            return Ok((serde_json::from_str(text).map_err(refused)?, None));
        };
        if value.get("delivery").is_some() {
            return Err(Error::refused(format!(
                "{shown}: both `overlord` (Vigie 0.1's key) and `delivery`: remove `overlord`, \
                 `delivery.webhook.url` replaced it"
            )));
        }
        let legacy: LegacyOverlord = serde_json::from_value(legacy)
            .map_err(|e| Error::refused(format!("{shown}: overlord: {e}")))?;
        let url = format!("{}{}", legacy.url.trim_end_matches('/'), legacy.events_path);
        let mut config: Config = serde_json::from_value(value).map_err(refused)?;
        config.delivery.webhook.url = Some(url.clone());
        let note = LegacyNote(format!(
            "{shown}: `overlord` is Vigie 0.1's key, read as `delivery.webhook.url` = `overlord.url` + \
             `overlord.events_path`; rename it: \"delivery\": {{\"webhook\": {{\"url\": \"<that url>\"}}}}"
        ));
        Ok((config, Some(note)))
    }

    /// The file as `vigie init` writes it: two-space JSON and a newline.
    pub fn to_text(&self) -> Result<String, Error> {
        Ok(format!("{}\n", dumps(&serde_json::to_value(self)?)))
    }

    /// This config with the environment's overrides applied.
    #[must_use]
    pub fn with_env(mut self, env: &Env) -> Config {
        if let Some(listen) = env.get("VIGIE_LISTEN") {
            listen.clone_into(&mut self.listen);
        }
        if let Some(url) = env.get("VIGIE_WEBHOOK_URL") {
            self.delivery.webhook.url = Some(url.to_owned());
        }
        if let Some(url) = env.get("VIGIE_MIMIC_URL") {
            url.clone_into(&mut self.mimic.url);
        }
        self
    }

    /// The config dir's `vigie.json` (its defaults when the file is missing), the environment's overrides applied.
    pub fn load(dir: &ConfigDir, env: &Env) -> Result<Config, Error> {
        Config::load_noting(dir, env).map(|(config, _)| config)
    }

    /// [`Config::load`], with the note naming the earlier release's key the file still holds.
    pub fn load_noting(dir: &ConfigDir, env: &Env) -> Result<(Config, Option<LegacyNote>), Error> {
        let path = dir.vigie_json();
        let (config, note) = match std::fs::read_to_string(&path) {
            Ok(text) => Config::parse_noting(&text, &path.display().to_string())?,
            Err(e) if e.kind() == ErrorKind::NotFound => (Config::default(), None),
            Err(e) => return Err(Error::io(&path, &e)),
        };
        Ok((config.with_env(env), note))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::{Config, DEFAULT_RECIPIENT, LegacyNote};
    use crate::state::ConfigDir;
    use crate::{Env, Error};

    #[test]
    fn the_defaults_are_the_specs_file() {
        assert_eq!(
            Config::default().to_text().unwrap(),
            r#"{
  "listen": "127.0.0.1:8790",
  "listen_public": false,
  "delivery": {
    "webhook": {
      "url": null,
      "timeout_seconds": 10,
      "retries": 20,
      "backoff": {
        "strategy": "exponential",
        "base_seconds": 1,
        "max_seconds": 300
      }
    },
    "amqp": null,
    "sqs": null,
    "redis": null
  },
  "mimic": {
    "url": "http://localhost:8787"
  },
  "timezone": "Europe/Paris",
  "backup": {
    "dir": null,
    "keep": 14
  },
  "age": {
    "recipient": "age1a83ee8atea5gq7mu7mjvjazwnyuy26aejtcfm37ffayepkzjkamstur93z",
    "identity": null
  }
}
"#
        );
    }

    #[test]
    fn a_key_left_out_takes_its_default_and_an_unknown_key_is_refused() {
        let config = Config::parse(
            r#"{"listen": "100.64.0.7:8790", "listen_public": true, "mimic": {"url": "http://m:8787"}}"#,
            "vigie.json",
        )
        .unwrap();
        assert_eq!(config.listen, "100.64.0.7:8790");
        assert!(config.listen_public);
        assert_eq!(config.mimic.url, "http://m:8787");
        assert_eq!(config.delivery.webhook.url, None);
        assert_eq!(config.age.recipient, DEFAULT_RECIPIENT);
        match Config::parse(r#"{"listn": "x"}"#, "/c/vigie.json") {
            Err(Error::Refused { message, .. }) => {
                assert!(
                    message.starts_with("/c/vigie.json: unknown field `listn`"),
                    "{message}"
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_environment_overrides_the_file() {
        let env = Env::empty()
            .with("VIGIE_LISTEN", "127.0.0.1:0")
            .with("VIGIE_WEBHOOK_URL", "http://o:7380")
            .with("VIGIE_MIMIC_URL", "http://m:8787")
            .with("VIGIE_OTHER", "x");
        let config = Config::default().with_env(&env);
        assert_eq!(config.listen, "127.0.0.1:0");
        assert_eq!(
            config.delivery.webhook.url.as_deref(),
            Some("http://o:7380")
        );
        assert_eq!(config.mimic.url, "http://m:8787");
        // Empty is unset.
        let config = Config::default().with_env(&Env::empty().with("VIGIE_LISTEN", ""));
        assert_eq!(config.listen, "127.0.0.1:8790");
    }

    #[test]
    fn load_reads_the_file_else_the_defaults_and_applies_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = ConfigDir::at(dir.path());
        let env = Env::empty().with("VIGIE_MIMIC_URL", "http://m:1");
        let missing = Config::load(&config_dir, &env).unwrap();
        assert_eq!(missing.listen, "127.0.0.1:8790");
        assert_eq!(missing.mimic.url, "http://m:1");
        std::fs::write(config_dir.vigie_json(), r#"{"listen": "127.0.0.1:9000"}"#).unwrap();
        let read = Config::load(&config_dir, &env.with("VIGIE_LISTEN", "127.0.0.1:9001")).unwrap();
        assert_eq!(read.listen, "127.0.0.1:9001");
        std::fs::write(config_dir.vigie_json(), "{").unwrap();
        assert!(Config::load(&config_dir, &Env::empty()).is_err());
    }

    #[test]
    fn a_file_vigie_0_1_wrote_loads_with_overlord_read_as_the_webhook_url() {
        let text = r#"{
  "listen": "127.0.0.1:7381",
  "listen_public": false,
  "overlord": {
    "url": "http://127.0.0.1:7380/",
    "events_path": "/api/vigie/events"
  },
  "mimic": {"url": "http://localhost:8787"},
  "timezone": "Europe/Paris",
  "backup": {"dir": null, "keep": 14},
  "age": {"recipient": "age1x", "identity": null}
}"#;
        let (config, note) = Config::parse_noting(text, "/c/vigie.json").unwrap();
        assert_eq!(config.listen, "127.0.0.1:7381");
        assert_eq!(config.age.recipient, "age1x");
        assert_eq!(
            config.delivery.webhook.url.as_deref(),
            Some("http://127.0.0.1:7380/api/vigie/events")
        );
        assert_eq!(config.delivery.webhook.retries, 20);
        let LegacyNote(note) = note.unwrap();
        assert!(
            note.starts_with("/c/vigie.json: `overlord` is Vigie 0.1's key"),
            "{note}"
        );
        assert!(
            note.contains(r#"rename it: "delivery": {"webhook""#),
            "{note}"
        );
        // 0.1's defaults fill a part left out.
        let partial = Config::parse(r#"{"overlord": {"url": "http://o:1"}}"#, "v").unwrap();
        assert_eq!(
            partial.delivery.webhook.url.as_deref(),
            Some("http://o:1/api/vigie/events")
        );
        // The environment still wins over the file's webhook.
        let env = Env::empty().with("VIGIE_WEBHOOK_URL", "http://e:2");
        assert_eq!(
            config.with_env(&env).delivery.webhook.url.as_deref(),
            Some("http://e:2")
        );
    }

    #[test]
    fn a_current_file_has_no_note_and_overlord_beside_delivery_or_an_unknown_part_is_refused() {
        let (_, note) = Config::parse_noting(r#"{"listen": "127.0.0.1:1"}"#, "v").unwrap();
        assert_eq!(note, None);
        let both = r#"{"overlord": {"url": "http://o:1"}, "delivery": {}}"#;
        match Config::parse(both, "/c/vigie.json") {
            Err(Error::Refused { message, .. }) => assert!(
                message.contains("both `overlord` (Vigie 0.1's key) and `delivery`"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
        match Config::parse(r#"{"overlord": {"uri": "x"}}"#, "/c/vigie.json") {
            Err(Error::Refused { message, .. }) => assert!(
                message.starts_with("/c/vigie.json: overlord: unknown field `uri`"),
                "{message}"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn load_noting_names_the_legacy_key_of_the_file_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = ConfigDir::at(dir.path());
        let before =
            r#"{"overlord": {"url": "http://o:7380", "events_path": "/api/vigie/events"}}"#;
        std::fs::write(config_dir.vigie_json(), before).unwrap();
        let (config, note) = Config::load_noting(&config_dir, &Env::empty()).unwrap();
        assert_eq!(
            config.delivery.webhook.url.as_deref(),
            Some("http://o:7380/api/vigie/events")
        );
        assert!(note.is_some());
        // Never rewritten: the 0.1 binary still reads it after a rollback.
        assert_eq!(
            std::fs::read_to_string(config_dir.vigie_json()).unwrap(),
            before
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod queue_tests {
    use super::{Config, RedisMode};

    #[test]
    fn a_queue_channel_named_with_only_its_address_takes_the_other_defaults() {
        let config = Config::parse(
            r#"{"delivery": {"amqp": {"url": "amqp://h"}, "sqs": {"queue_url": "http://q/1/e"}, "redis": {"url": "redis://r", "mode": "list"}}}"#,
            "vigie.json",
        )
        .unwrap();
        let amqp = config.delivery.amqp.unwrap();
        assert_eq!(
            (amqp.exchange.as_str(), amqp.routing_key.as_str()),
            ("vigie", "vigie.{type}")
        );
        assert_eq!(config.delivery.sqs.unwrap().region, "us-east-1");
        let redis = config.delivery.redis.unwrap();
        assert_eq!(
            (redis.mode, redis.key.as_str()),
            (RedisMode::List, "vigie:events")
        );
        assert!(
            Config::parse(
                r#"{"delivery": {"redis": {"url": "r", "mode": "queue"}}}"#,
                "v"
            )
            .is_err()
        );
    }
}
