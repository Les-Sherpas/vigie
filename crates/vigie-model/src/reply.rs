//! What a one-shot answer parses into: the JSON a model answered, or a [`model_failed`] naming why it gave nothing
//! usable.

use std::sync::LazyLock;

use regex::Regex;
use vigie_core::Error;
use vigie_core::json::{js_trim, slice_utf16};

/// A one-shot call that gave nothing usable (TS `ModelFailed`): a refusal with exit code 2.
pub fn model_failed(message: String) -> Error {
    Error::refused_with(message, 2)
}

/// One code fence around the whole answer, its body captured.
#[expect(
    clippy::expect_used,
    reason = "a constant pattern, compiled by tests/reply.rs json_reply_reads_json_with_one_fence_allowed"
)]
static FENCED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*```(?:json)?\s*\n([\s\S]*?)\n\s*```\s*$").expect("a valid pattern")
});

/// The JSON a run answered: the whole answer, one code fence allowed around it. Failing that, the JSON value that ends
/// the answer (`closing_value`): a model that wrote a value, then "Correction: …" and the value it meant, answered
/// that last one. A [`model_failed`] when there is neither, naming the answer's length and where the whole of it stopped
/// parsing (an answer cut short says "EOF while parsing"), and never more of the answer than its first 120 UTF-16 units.
pub fn json_reply(stdout: &str) -> Result<serde_json::Value, Error> {
    let body = FENCED
        .captures(stdout)
        .and_then(|c| c.get(1))
        .map_or(stdout, |m| m.as_str());
    let text = js_trim(body);
    let whole = match serde_json::from_str(text) {
        Ok(value) => return Ok(value),
        Err(e) => e,
    };
    closing_value(stdout).ok_or_else(|| {
        model_failed(format!(
            "the model did not answer JSON ({} characters, {whole}): {}",
            text.chars().count(),
            slice_utf16(text, 120)
        ))
    })
}

/// The JSON value that ends `answer`: it starts a line with `{` or `[`, and nothing but whitespace and at most a closing
/// code fence follows it. Lines are tried from the last up, so a value nested in a multi-line one never stands for it,
/// and a value prose follows (a draft the model went on to correct) is never it.
fn closing_value(answer: &str) -> Option<serde_json::Value> {
    let mut start = 0;
    let mut starts = Vec::new();
    for line in answer.split_inclusive('\n') {
        let text = line.trim_start();
        if text.starts_with(['{', '[']) {
            starts.push(start + line.len() - text.len());
        }
        start += line.len();
    }
    starts.into_iter().rev().find_map(|at| {
        let rest = answer.get(at..)?;
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<serde_json::Value>();
        let value = values.next()?.ok()?;
        let tail = rest.get(values.byte_offset()..)?.trim();
        (tail.is_empty() || tail == "```").then_some(value)
    })
}
