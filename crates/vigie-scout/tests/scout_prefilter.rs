//! The TS pre-filter cases, every one (the workspace's own log and thread file are the one inbox's now): what the Slack pre-filter in shadow mode
//! would keep and why, logged, never dropped; and `scout prefilter-report`'s sums. Findings are `(message, title)`
//! pairs, as `scan` hands them over.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value, json};
use vigie_scout::batch::Message;
use vigie_scout::prefilter::{
    KeepReason, ShadowFinding, ShadowOpts, THREAD_DAYS, keep_reason, log_path, report, shadow_batch,
};

/// `Date.parse("2026-11-24T09:00:00Z") / 1000`.
const T0: f64 = 1_795_510_800.0;
const THREAD: &str = "https://x.slack.com/archives/C1/p3?thread_ts=1.5";

fn slack(id: &str) -> Message {
    Message {
        chat: Some("general".to_owned()),
        epoch: T0,
        from_me: false,
        id: id.to_owned(),
        kind: Some("text".to_owned()),
        permalink: None,
        scope: "all".to_owned(),
        sender: Some("U9".to_owned()),
        text: "hello".to_owned(),
        ts: None,
        mentions: None,
        mentions_me: None,
        replies: None,
    }
}

fn chat(id: &str, chat: &str) -> Message {
    Message {
        chat: Some(chat.to_owned()),
        ..slack(id)
    }
}

fn in_thread(id: &str, mine: bool) -> Message {
    Message {
        permalink: Some(THREAD.to_owned()),
        from_me: mine,
        ..slack(id)
    }
}

fn set(items: &[&str]) -> HashSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn opts(dir: &Path) -> ShadowOpts<'_> {
    ShadowOpts { channels: &[], dir }
}

fn found(message: &str, title: &str) -> (String, String) {
    (message.to_owned(), title.to_owned())
}

fn kept(pairs: &[(KeepReason, usize)]) -> BTreeMap<KeepReason, usize> {
    pairs.iter().copied().collect()
}

#[test]
fn keeps_what_user_wrote_dms_and_group_dms_mentions_their_threads_and_allowlisted_channels_drops_the_rest()
 {
    let none = HashSet::new();
    let mine = Message {
        from_me: true,
        ..slack("C1:1.0")
    };
    assert_eq!(keep_reason(&mine, &none, &none), Some(KeepReason::Mine));
    assert_eq!(
        keep_reason(&chat("D1:1.0", "U9"), &none, &none),
        Some(KeepReason::Dm)
    );
    assert_eq!(
        keep_reason(&chat("G1:1.0", "mpdm-alex--nadine-1"), &none, &none),
        Some(KeepReason::Dm)
    );
    let mention = Message {
        mentions_me: Some(true),
        ..slack("C1:1.0")
    };
    assert_eq!(
        keep_reason(&mention, &none, &none),
        Some(KeepReason::Mention)
    );
    let reply = Message {
        permalink: Some("https://x.slack.com/archives/C1/p2?thread_ts=1.5".to_owned()),
        ..slack("C1:2.0")
    };
    assert_eq!(
        keep_reason(&reply, &set(&["C1:1.5"]), &none),
        Some(KeepReason::Thread)
    );
    assert_eq!(
        keep_reason(&chat("C2:1.0", "ops"), &none, &set(&["ops"])),
        Some(KeepReason::Channel)
    );
    assert_eq!(
        keep_reason(&chat("C2:1.0", "ops"), &none, &set(&["C2"])),
        Some(KeepReason::Channel)
    );
    assert_eq!(
        keep_reason(&chat("C3:1.0", "random"), &none, &set(&["ops"])),
        None
    );
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(m) => m,
        other => panic!("not an object: {other}"),
    }
}

#[test]
fn a_reply_of_the_users_keeps_its_whole_thread_later_batches_included_the_report_names_the_findings_it_would_lose()
 {
    let dir = tempfile::tempdir().unwrap();
    let first = [
        in_thread("C1:2.0", true),
        in_thread("C1:3.0", false),
        chat("C3:4.0", "random"),
    ];
    let rec = shadow_batch(
        &first,
        &[found("C3:4.0", "Answer the payroll question in #random")],
        T0,
        &opts(dir.path()),
    )
    .unwrap();
    assert_eq!(rec.dropped, 1);
    assert_eq!(
        rec.kept,
        kept(&[(KeepReason::Mine, 1), (KeepReason::Thread, 1)])
    );
    assert_eq!(rec.messages, 3);
    assert_eq!(
        rec.findings,
        vec![ShadowFinding {
            kept: None,
            message: "C3:4.0".to_owned(),
            title: "Answer the payroll question in #random".to_owned(),
        }]
    );
    // The next batch, another scan: the thread is remembered, the DM is kept, nothing was ever dropped from the scan.
    shadow_batch(
        &[in_thread("C1:5.0", false), chat("D7:6.0", "U2")],
        &[found("D7:6.0", "Send Nadine the deck")],
        T0 + 600.0,
        &opts(dir.path()),
    )
    .unwrap();
    let db = vigie_db::testdb();
    let sum = report(&db, None, dir.path()).unwrap();
    assert_eq!(sum.batches, 2);
    assert_eq!(sum.dropped, 1);
    assert!((sum.dropped_share - 0.2).abs() < f64::EPSILON);
    assert_eq!(sum.findings, 2);
    assert_eq!(sum.kept, obj(json!({ "mine": 1, "thread": 2, "dm": 1 })));
    assert_eq!(sum.messages, 5);
    assert_eq!(
        sum.missed
            .iter()
            .map(|m| m.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Answer the payroll question in #random"]
    );
    // `new Date((T0 + 300) * 1000).toISOString()`.
    assert_eq!(
        report(&db, Some("2026-11-24T09:05:00.000Z"), dir.path())
            .unwrap()
            .batches,
        1
    );
    // A value that is no ISO date refuses, never reads as "nothing lost".
    for bad in ["yesterday", "Nov 24", "2026-13-40"] {
        let err = report(&db, Some(bad), dir.path()).unwrap_err();
        assert!(
            err.message()
                .contains(&format!("--since {bad}: not an ISO date")),
            "{}",
            err.message()
        );
    }
    assert_eq!(
        report(&db, Some("2026-11-24"), dir.path()).unwrap().batches,
        2
    );
}

/// A torn or hand-edited line of the log names no batch, and never stops the report.
#[test]
fn a_torn_line_in_the_log_is_skipped_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    shadow_batch(
        &[in_thread("C1:2.0", true), chat("C3:4.0", "random")],
        &[],
        T0,
        &opts(dir.path()),
    )
    .unwrap();
    let log = log_path(dir.path());
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str("{\"ts\":\n[1]\n");
    std::fs::write(&log, text).unwrap();
    let db = vigie_db::testdb();
    let sum = report(&db, None, dir.path()).unwrap();
    assert_eq!((sum.batches, sum.messages, sum.dropped), (1, 2, 1));
}

#[test]
fn forgets_a_thread_thread_days_after_user_last_posted_in_it() {
    let dir = tempfile::tempdir().unwrap();
    shadow_batch(&[in_thread("C1:2.0", true)], &[], T0, &opts(dir.path())).unwrap();
    let later = shadow_batch(
        &[in_thread("C1:9.0", false)],
        &[],
        T0 + (THREAD_DAYS + 1.0) * 86_400.0,
        &opts(dir.path()),
    )
    .unwrap();
    assert_eq!(later.dropped, 1);
    assert_eq!(later.kept, kept(&[]));
}

#[test]
fn a_thread_user_posts_in_again_is_remembered_from_their_last_post() {
    let dir = tempfile::tempdir().unwrap();
    let day = 86_400.0;
    shadow_batch(&[in_thread("C1:2.0", true)], &[], T0, &opts(dir.path())).unwrap();
    let again = T0 + (THREAD_DAYS - 1.0) * day;
    shadow_batch(
        &[Message {
            epoch: again,
            ..in_thread("C1:5.0", true)
        }],
        &[],
        again,
        &opts(dir.path()),
    )
    .unwrap();
    let later = shadow_batch(
        &[in_thread("C1:9.0", false)],
        &[],
        T0 + (THREAD_DAYS + 1.0) * day,
        &opts(dir.path()),
    )
    .unwrap();
    assert_eq!(later.kept, kept(&[(KeepReason::Thread, 1)]));
}

/// A host log line carries a `workspace` a Vigie line does not: they read all the same, so an imported log reports.
#[test]
fn a_line_the_host_wrote_with_its_workspace_reads_like_one_without() {
    let dir = tempfile::tempdir().unwrap();
    shadow_batch(&[in_thread("C1:2.0", true)], &[], T0, &opts(dir.path())).unwrap();
    let log = log_path(dir.path());
    let mut text = std::fs::read_to_string(&log).unwrap();
    text.push_str(
        "{\"dropped\":1,\"findings\":[],\"kept\":{\"mine\":1},\"messages\":2,\"workspace\":\"/work/api\",\"ts\":\"2026-11-24T09:00:00.000Z\"}\n",
    );
    std::fs::write(&log, text).unwrap();
    let db = vigie_db::testdb();
    let sum = report(&db, None, dir.path()).unwrap();
    assert_eq!((sum.batches, sum.messages, sum.dropped), (2, 3, 1));
}

/// The log names no workspace: there is one inbox.
#[test]
fn a_shadow_line_names_no_workspace_and_the_thread_file_is_the_inboxs() {
    let dir = tempfile::tempdir().unwrap();
    shadow_batch(&[in_thread("C1:2.0", true)], &[], T0, &opts(dir.path())).unwrap();
    let line = std::fs::read_to_string(log_path(dir.path())).unwrap();
    assert!(!line.contains("workspace"), "{line}");
    assert!(
        dir.path()
            .join("slack-threads")
            .join("inbox.json")
            .is_file()
    );
}

/// A thread file that is not an object of numbers is no remembered thread: the batch still logs and rewrites it.
#[test]
fn an_unreadable_thread_file_starts_the_threads_again() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("slack-threads").join("inbox.json");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    for broken in ["", "[1]", "{\"C1:2.0\": \"x\"}"] {
        std::fs::write(&file, broken).unwrap();
        let record =
            shadow_batch(&[in_thread("C1:2.0", true)], &[], T0, &opts(dir.path())).unwrap();
        assert_eq!(record.kept, kept(&[(KeepReason::Mine, 1)]), "{broken:?}");
        let rewritten: Value =
            serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert!(
            rewritten
                .as_object()
                .unwrap()
                .values()
                .all(Value::is_number),
            "{rewritten}"
        );
    }
}

fn noisy_todo(db: &vigie_db::Db, channel: &str, id: &str, at: f64) -> String {
    use vigie_store::store::{NewTodo, TodoSource, add_todo, set_todo_state};
    let todo = add_todo(
        db,
        &NewTodo {
            title: format!("Noise {id}"),
            text: format!("text of {id}"),
            sources: vec![TodoSource {
                channel: channel.to_owned(),
                msg_id: id.to_owned(),
                permalink: None,
                sender: None,
                msg_ts: None,
                chat: None,
            }],
            source: None,
            recorded_by: None,
            level: None,
        },
        at,
    )
    .unwrap();
    set_todo_state(db, &todo.id, "noise", None, at).unwrap();
    todo.id
}

#[test]
fn noise_counts_each_sources_noise_todos_since_and_lists_the_newest_first_up_to_the_cap() {
    use vigie_scout::prefilter::{NOISE_RECENT, noise};
    let db = vigie_db::testdb();
    let mut slack_ids = Vec::new();
    for n in 0..=NOISE_RECENT {
        slack_ids.push(noisy_todo(
            &db,
            "slack",
            &format!("s{n}"),
            T0 + f64::from(u32::try_from(n).unwrap()),
        ));
    }
    noisy_todo(&db, "gmail-work", "g1", T0 + 100.0);
    noisy_todo(&db, "slack", "old", T0 - 1000.0);
    let found = noise(&db, T0).unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["gmail-work", "slack"]);
    assert_eq!(found["gmail-work"].count, 1);
    let slack = &found["slack"];
    assert_eq!(slack.count, NOISE_RECENT + 1);
    assert_eq!(slack.recent.len(), NOISE_RECENT);
    assert_eq!(slack.recent[0].id, slack_ids[NOISE_RECENT]);
    assert_eq!(slack.recent[0].ts, "2026-11-24T09:00:05.000Z");
    assert_eq!(slack.recent[0].title, format!("Noise s{NOISE_RECENT}"));
    assert_eq!(slack.recent[NOISE_RECENT - 1].id, slack_ids[1]);
    assert_eq!(noise(&db, T0 + 1000.0).unwrap().len(), 0);
}

#[test]
fn the_report_of_a_missing_log_is_empty_and_a_since_that_is_no_date_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let db = vigie_db::testdb();
    let empty = report(&db, None, dir.path()).unwrap();
    assert_eq!((empty.batches, empty.messages, empty.dropped), (0, 0, 0));
    assert!((empty.dropped_share).abs() < f64::EPSILON);
    let err = report(&db, Some("yesterday"), dir.path()).unwrap_err();
    assert_eq!(
        err.message(),
        "--since yesterday: not an ISO date or instant (2026-11-24 or 2026-11-24T09:00:00Z)"
    );
}

#[test]
fn the_report_counts_only_batches_logged_since_and_rounds_the_dropped_share_to_a_thousandth() {
    let dir = tempfile::tempdir().unwrap();
    shadow_batch(
        &[
            chat("C3:1.0", "random"),
            chat("C3:2.0", "random"),
            chat("C3:3.0", "random"),
        ],
        &[],
        T0,
        &opts(dir.path()),
    )
    .unwrap();
    shadow_batch(
        &[in_thread("C1:9.0", true)],
        &[],
        T0 + 86_400.0,
        &opts(dir.path()),
    )
    .unwrap();
    let db = vigie_db::testdb();
    let all = report(&db, None, dir.path()).unwrap();
    assert_eq!((all.batches, all.messages, all.dropped), (2, 4, 3));
    assert!((all.dropped_share - 0.75).abs() < f64::EPSILON);
    let later = report(&db, Some("2026-11-25"), dir.path()).unwrap();
    assert_eq!((later.batches, later.messages, later.dropped), (1, 1, 0));
    let from_the_first_day = report(&db, Some("2026-11-24"), dir.path()).unwrap();
    assert_eq!(from_the_first_day.batches, 2);
}
