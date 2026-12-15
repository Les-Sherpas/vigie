//! What a todo's citation says on its own: the channel a message came from and, when its id spells one, when it was
//! sent. Shared by the todo store, which records both when a todo is written, and the db migration that backfilled them.

/// The channels a finding may cite a message of.
pub const MESSAGE_SOURCES: [&str; 5] =
    ["gmail-work", "gmail-perso", "slack", "whatsapp", "imessage"];

/// The earliest and latest epoch seconds an id may read as: Gmail opened in 2004; past 2100 the bits are no time.
const SENT_RANGE: std::ops::RangeInclusive<f64> = 1_072_915_200.0..=4_102_444_800.0;

/// The channel and message id a scan finding's citation names, as a scout writes it
/// (`gmail-work:1a19000000000000 (https://mail.google.com/…)`): the prefix when it is a message channel, and the word
/// after it. None for any other text (a bare link, `panel`).
pub fn citation(source: &str) -> Option<(&'static str, &str)> {
    let (prefix, rest) = source.split_once(':')?;
    let channel = MESSAGE_SOURCES.into_iter().find(|c| *c == prefix)?;
    let id = rest.split_whitespace().next()?;
    Some((channel, id))
}

/// When a message was sent, as its channel's id spells it: a Gmail id's bits above the low 20 are its epoch
/// milliseconds, a Slack id (`<channel>:<ts>`, or the bare ts) is its epoch seconds. None for a channel whose ids carry
/// no time (`WhatsApp`, `iMessage`) or an id that does not read as a time.
pub fn sent_ts(channel: &str, id: &str) -> Option<f64> {
    let ts = match channel {
        "gmail-work" | "gmail-perso" => {
            if id.len() != 16 {
                return None;
            }
            let ms = u64::from_str_radix(id, 16).ok()? >> 20;
            // Whole seconds past 2106 overflow a u32: no time, as the range below would say.
            let secs = u32::try_from(ms / 1000).ok()?;
            let millis = u32::try_from(ms % 1000).ok()?;
            f64::from(secs) + f64::from(millis) / 1000.0
        }
        "slack" => id.rsplit(':').next()?.parse::<f64>().ok()?,
        _ => return None,
    };
    SENT_RANGE.contains(&ts).then_some(ts)
}

/// A todo's own channel and when its message was sent, from what it cites (`(channel, msg_id, msg_ts)`, in the order
/// cited): the first citation's channel and the earliest citation's time (its `msg_ts`, else what its id spells). A
/// todo citing nothing reads both off a scan finding's citation in its `source`; else its channel is `source`
/// and its time unknown.
pub fn provenance<'a>(
    source: &str,
    cited: impl IntoIterator<Item = (&'a str, &'a str, Option<f64>)>,
) -> (String, Option<f64>) {
    let mut channel: Option<&str> = None;
    let mut sent: Option<f64> = None;
    for (one, id, msg_ts) in cited {
        channel.get_or_insert(one);
        if let Some(ts) = msg_ts.or_else(|| sent_ts(one, id)) {
            sent = Some(sent.map_or(ts, |s| s.min(ts)));
        }
    }
    if let Some(channel) = channel {
        return (channel.to_owned(), sent);
    }
    match citation(source) {
        Some((channel, id)) => (channel.to_owned(), sent_ts(channel, id)),
        None => (source.to_owned(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_finding_citation_names_its_channel_and_id() {
        assert_eq!(
            citation(
                "gmail-work:1a19000000000000 (https://mail.google.com/mail/u/0/#all/1a19000000000000)"
            ),
            Some(("gmail-work", "1a19000000000000"))
        );
        assert_eq!(
            citation("whatsapp:3A00000000000000000B (Claire Dubois)"),
            Some(("whatsapp", "3A00000000000000000B"))
        );
        assert_eq!(citation("https://example.com/x"), None);
        assert_eq!(citation("panel"), None);
        assert_eq!(citation("github:12"), None);
    }

    #[test]
    fn a_gmail_id_reads_as_the_time_it_was_sent() {
        // 1a19000000000000 >> 20 = 1 793 417 281 536 ms: 2026-10-31T03:28:01.536Z.
        let ts = sent_ts("gmail-work", "1a19000000000000").unwrap_or_default();
        assert!((ts - 1_793_417_281.536).abs() < 0.001, "{ts}");
        assert_eq!(sent_ts("gmail-perso", "not-hex-at-all!!"), None);
        assert_eq!(sent_ts("gmail-perso", "1a19"), None);
    }

    #[test]
    fn a_slack_id_is_its_ts_and_a_chat_id_has_no_time() {
        assert_eq!(
            sent_ts("slack", "C0ALERTS:1761813033.000200"),
            Some(1_761_813_033.000_2)
        );
        assert_eq!(
            sent_ts("slack", "1761813033.000200"),
            Some(1_761_813_033.000_2)
        );
        assert_eq!(sent_ts("whatsapp", "3A00000000000000000B"), None);
        assert_eq!(sent_ts("slack", "C0:12"), None);
    }
}
