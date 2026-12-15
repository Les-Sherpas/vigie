//! `json_reply`: what a one-shot answer parses into (moved from `omp_oneshot.rs`).
#![allow(clippy::unwrap_used)]

use serde_json::json;
use vigie_core::Error;
use vigie_model::json_reply;

#[test]
fn json_reply_reads_json_with_one_fence_allowed() {
    assert_eq!(json_reply(" {\"a\": 1}\n").unwrap(), json!({"a": 1}));
    assert_eq!(
        json_reply("```json\n{\"a\": [1, 2]}\n```\n").unwrap(),
        json!({"a": [1, 2]})
    );
    assert_eq!(json_reply("  ```\n[true]\n  ```").unwrap(), json!([true]));
    let long = format!("Sure! {}", "x".repeat(200));
    assert_eq!(
        json_reply(&format!("\n{long}\n")).unwrap_err(),
        Error::refused_with(
            format!(
                "the model did not answer JSON (206 characters, expected value at line 1 column 1): {}",
                long.chars().take(120).collect::<String>()
            ),
            2
        )
    );
}

/// The shapes a scout's `mimic/auto` run answered on a real `WhatsApp` batch (3 runs in 50): a draft, then
/// "Correction:" and the answer it meant; a malformed draft (a stray `"` before the closing brace), then the corrected
/// one; the malformed draft alone.
const DRAFT: &str = r#"{"findings":[{"message":"M1","level":"NONE","title":"Eat on the way home","evidence":"Past.","_note":"ignore"}],"unclear":[]}"#;
const MALFORMED: &str = r#"{"findings":[{"message":"M2","level":"LOW","title":"Change a day","evidence":"Open.","}],"unclear":[]}"#;
const MEANT: &str = r#"{"findings":[{"message":"M2","level":"LOW","title":"Change a day","evidence":"Open."}],"unclear":[]}"#;

#[test]
fn json_reply_takes_the_value_a_self_correcting_answer_ends_with() {
    let meant: serde_json::Value = serde_json::from_str(MEANT).unwrap();
    for answer in [
        format!(
            "{DRAFT}\n\nCorrection: I should drop that finding as it is not actionable. Final answer:\n\n{MEANT}\n"
        ),
        format!("{MALFORMED}\n\nCorrection: valid JSON below.\n\n{MEANT}\n"),
        format!("{DRAFT}\n\nCorrection:\n```json\n{MEANT}\n```\n"),
    ] {
        assert_eq!(json_reply(&answer).unwrap(), meant, "{answer}");
    }
    // A multi-line value after prose is read whole, never as the object nested in it.
    assert_eq!(
        json_reply("Here it is:\n```json\n{\n  \"a\": {\"b\": 1},\n  \"c\": [\n    {\"d\": 2}\n  ]\n}\n```\n")
            .unwrap(),
        json!({"a": {"b": 1}, "c": [{"d": 2}]})
    );
}

#[test]
fn json_reply_refuses_a_malformed_cut_short_or_trailed_answer_saying_how_it_ended() {
    let cut = r#"{"findings":[{"message":"M2","level":"MEDIUM","title":"Decide with Claire on Max's climbin"#;
    for (answer, how) in [
        (format!("{MALFORMED}\n"), "102 characters, expected `:` at line 1 column 91"),
        (cut.to_owned(), "90 characters, EOF while parsing a string at line 1 column 90"),
        // An empty batch answered in words.
        (
            "Nothing here belongs on the user's calendar or to-do list. The messages are family chatter from 13–14 November: dinner, Hugo.\n".to_owned(),
            "125 characters, expected value at line 1 column 1",
        ),
        // A value prose follows is a draft the model went on about, never the answer.
        (
            format!("{MEANT}\n\nCorrection: drop that finding.\n"),
            "132 characters, trailing characters at line 3 column 1",
        ),
    ] {
        let text = answer.trim();
        assert_eq!(
            json_reply(&answer).unwrap_err(),
            Error::refused_with(
                format!(
                    "the model did not answer JSON ({how}): {}",
                    text.chars().take(120).collect::<String>()
                ),
                2
            ),
        );
    }
}
