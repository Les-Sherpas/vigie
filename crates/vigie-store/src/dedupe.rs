//! A finding that repeats what the user already holds is refused before it becomes a to-do: the same message (by its
//! `<channel>:<id>`, its permalink, or the source as written) or the same title once normalised, against every open
//! to-do.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use unicode_normalization::UnicodeNormalization as _;
use vigie_core::json::js_trim;

use crate::sources::SOURCES;
use crate::store::Todo;

#[expect(
    clippy::expect_used,
    reason = "constant patterns, compiled by the dedupe cases of tests/finding.rs"
)]
fn pattern(source: &str) -> Regex {
    Regex::new(source).expect("a constant pattern compiles")
}

static PERMALINK: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s*\(([^()]*)\)\s*$"));
static KEYED: LazyLock<Regex> = LazyLock::new(|| pattern(r"^channel=([^;]+);id=([^;]+)$"));
static MARKS: LazyLock<Regex> = LazyLock::new(|| pattern(r"\p{M}+"));
static NOT_WORD: LazyLock<Regex> = LazyLock::new(|| pattern(r"[^\p{L}\p{N}]+"));

/// `Answer Nadine — quarterly report!` and `answer nadine quarterly report` are one title.
pub fn title_key(title: &str) -> String {
    let decomposed: String = title.nfkd().collect();
    let bare = MARKS.replace_all(&decomposed, "").to_lowercase();
    js_trim(&NOT_WORD.replace_all(&bare, " ")).to_owned()
}

/// What a source string names: itself, and for the scout's `<channel>:<id> (<permalink>)` its message and its
/// permalink apart; `channel=<c>;id=<id>` (a `--from` field) reads as `<c>:<id>`. A chat's citation puts the chat a
/// reply goes to in the parentheses, `whatsapp:<id> (Claire)`: every message of the chat shares it, so only a URL
/// there names one message.
pub fn source_keys(source: &str) -> Vec<String> {
    let whole = js_trim(source);
    let link = PERMALINK.captures(whole);
    let message = match &link {
        Some(found) => whole
            .get(..found.get(0).map_or(whole.len(), |m| m.start()))
            .map_or(whole, js_trim),
        None => whole,
    };
    let keyed = KEYED
        .captures(message)
        .and_then(|c| Some(format!("{}:{}", c.get(1)?.as_str(), c.get(2)?.as_str())));
    let permalink = link
        .as_ref()
        .and_then(|c| c.get(1))
        .map(|m| js_trim(m.as_str()))
        .filter(|p| p.contains("://"))
        .unwrap_or("");
    [
        whole.to_owned(),
        keyed.unwrap_or_else(|| message.to_owned()),
        permalink.to_owned(),
    ]
    .into_iter()
    .filter(|k| is_key(k))
    .collect()
}

/// A channel or a bare writer alone (`slack`, `panel`) names no one message: it never makes two the same.
fn is_key(k: &str) -> bool {
    !k.is_empty() && !SOURCES.contains(&k)
}

fn todo_source_keys(todo: &Todo) -> Vec<String> {
    let mut keys = source_keys(&todo.source);
    for s in &todo.sources {
        for k in [
            format!("{}:{}", s.channel, s.msg_id),
            s.permalink.clone().unwrap_or_default(),
        ] {
            if is_key(&k) {
                keys.push(k);
            }
        }
    }
    keys
}

/// What a candidate repeats: an open to-do, and whether by source or title.
#[derive(Debug, PartialEq)]
pub struct Duplicate {
    pub id: String,
    /// `source` or `title`.
    pub by: &'static str,
}

/// What the candidate repeats; none: new. A to-do in `siblings` (another finding of the candidate's own message,
/// recorded by the same scan) repeats it by title only.
pub fn duplicate_of(
    title: &str,
    source: &str,
    todos: &[Todo],
    siblings: &[String],
) -> Option<Duplicate> {
    let sources: HashSet<String> = source_keys(source).into_iter().collect();
    let title = title_key(title);
    for t in todos {
        let sibling = siblings.contains(&t.id);
        if !sibling && todo_source_keys(t).iter().any(|k| sources.contains(k)) {
            return Some(Duplicate {
                id: t.id.clone(),
                by: "source",
            });
        }
    }
    for t in todos {
        if !title.is_empty() && title_key(&t.title) == title {
            return Some(Duplicate {
                id: t.id.clone(),
                by: "title",
            });
        }
    }
    None
}
