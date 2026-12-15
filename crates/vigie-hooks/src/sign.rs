//! The signature of webhooks (Vigie → receiver) and events (integrator → Vigie), spec §3.3:
//! `Vigie-Signature: v1=<hex HMAC-SHA256(key, "<timestamp>.<id>." + raw body)>`, beside `Vigie-Event-Id` and
//! `Vigie-Timestamp` (unix seconds). The HMAC key is the 32 bytes `state/webhook-key` spells in hex. A request is
//! taken when the signature matches (compared in constant time) and `|now − timestamp| ≤ 300 s`.
//! `tests/hooks-vectors.json` pins the bytes; a receiver passes the same file.

use std::path::Path;

use aws_lc_rs::hmac;
use vigie_core::digest::{hex, unhex};
use vigie_core::{Error, StateDir};

/// The event's id header.
pub const EVENT_ID: &str = "Vigie-Event-Id";
/// The signing time header, unix seconds.
pub const TIMESTAMP: &str = "Vigie-Timestamp";
/// The 1-based number of this delivery attempt of the event (webhooks only; not signed).
pub const DELIVERY_ATTEMPT: &str = "Vigie-Delivery-Attempt";
/// The signature header.
pub const SIGNATURE: &str = "Vigie-Signature";
/// The most a signed request's time may be off the receiver's clock, in seconds.
pub const TOLERANCE: i64 = 300;

/// The shared webhook key.
#[derive(Clone)]
pub struct Key(hmac::Key);

impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key { .. }")
    }
}

impl Key {
    /// The key a file's text spells: 64 hex digits (32 bytes), surrounding blanks ignored.
    pub fn from_hex(text: &str) -> Result<Key, Error> {
        let bytes = unhex(text.trim())
            .filter(|bytes| bytes.len() == 32)
            .ok_or_else(|| Error::refused("the webhook key is not 32 bytes in hex"))?;
        Ok(Key(hmac::Key::new(hmac::HMAC_SHA256, &bytes)))
    }

    /// The key in `path`, refused naming the file and `vigie init` when it is missing or malformed.
    pub fn read(path: &Path) -> Result<Key, Error> {
        match std::fs::read_to_string(path) {
            Ok(text) => Key::from_hex(&text).map_err(|_| {
                Error::refused(format!(
                    "{} is not 32 bytes in hex: write the key `vigie init` printed",
                    path.display()
                ))
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::refused(format!(
                "{} is missing: run `vigie init` first",
                path.display()
            ))),
            Err(e) => Err(Error::io(path, &e)),
        }
    }

    /// `state/webhook-key`.
    pub fn of_state(state: &StateDir) -> Result<Key, Error> {
        Key::read(&state.webhook_key_file())
    }
}

fn signed(timestamp: &str, id: &str, body: &[u8]) -> Vec<u8> {
    let mut message = Vec::with_capacity(timestamp.len() + id.len() + body.len() + 2);
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b'.');
    message.extend_from_slice(id.as_bytes());
    message.push(b'.');
    message.extend_from_slice(body);
    message
}

/// The `Vigie-Signature` value of `body` sent as event `id` at `timestamp` (the header's text).
pub fn signature(key: &Key, timestamp: &str, id: &str, body: &[u8]) -> String {
    let tag = hmac::sign(&key.0, &signed(timestamp, id, body));
    format!("v1={}", hex(tag.as_ref()))
}

/// Why a signed request is not taken. Each one is a 401 on both sides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// A header is missing or does not parse.
    Malformed(String),
    /// The signature does not match the key, the time, the id and the body.
    BadSignature,
    /// The signature matches, but the time is more than [`TOLERANCE`] off `now`.
    Stale { skew: i64 },
}

impl std::fmt::Display for Rejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Rejected::Malformed(why) => f.write_str(why),
            Rejected::BadSignature => f.write_str("bad signature"),
            Rejected::Stale { skew } => write!(
                f,
                "stale timestamp: {skew} s off this clock (at most {TOLERANCE})"
            ),
        }
    }
}

/// Check one signed request: its headers' values (`None` when absent), its raw body, the receiver's `now`. The
/// signature is compared first, in constant time, then the time.
pub fn verify(
    key: &Key,
    id: Option<&str>,
    timestamp: Option<&str>,
    signature: Option<&str>,
    body: &[u8],
    now: f64,
) -> Result<(), Rejected> {
    let missing = |name: &str| Rejected::Malformed(format!("missing {name} header"));
    let id = id.ok_or_else(|| missing(EVENT_ID))?;
    let timestamp = timestamp.ok_or_else(|| missing(TIMESTAMP))?;
    let given = signature.ok_or_else(|| missing(SIGNATURE))?;
    let at: i64 = timestamp
        .parse()
        .map_err(|_| Rejected::Malformed(format!("{TIMESTAMP} is not unix seconds")))?;
    let tag = given
        .strip_prefix("v1=")
        .and_then(unhex)
        .ok_or(Rejected::BadSignature)?;
    hmac::verify(&key.0, &signed(timestamp, id, body), &tag).map_err(|_| Rejected::BadSignature)?;
    let skew = seconds(now).saturating_sub(at);
    if skew.abs() > TOLERANCE {
        return Err(Rejected::Stale { skew });
    }
    Ok(())
}

/// `now` in whole unix seconds, the fraction dropped: what a `Vigie-Timestamp` carries.
pub fn seconds(now: f64) -> i64 {
    format!("{:.0}", now.floor()).parse().unwrap_or(0)
}
