//! The verb tree: every leaf `vigie` serves, with its options, help text and access class, and the code that runs
//! it (a leaf names no workspace). `GET /v1/verbs` lists these ([`leaves`]); `POST /v1/verb` runs them ([`super::runner`]).

use std::sync::LazyLock;

use serde::Serialize;
use utoipa::ToSchema;

use super::cli::argv::{Opt, flag_of};
use super::cli::{Command, Entry, Group, Leaf};
use super::leaves::{followups, notify, scout, todo};
use super::{Access, Handler, Verb};

/// The root group's help: what `vigie --help` says of the CLI.
const ROOT_HELP: &str = "Vigie: the user's inbox of to-dos from their channels";

fn verb(access: Access, handler: Handler, help: &str, opts: Vec<Opt>) -> Command<Verb> {
    Command::Leaf(Leaf {
        help: help.to_owned(),
        opts,
        data: Verb { access, handler },
    })
}

fn group(help: impl Into<String>, commands: Vec<(&str, Command<Verb>)>) -> Command<Verb> {
    Command::Group(group_of(help, commands))
}

fn group_of(help: impl Into<String>, commands: Vec<(&str, Command<Verb>)>) -> Group<Verb> {
    Group {
        help: help.into(),
        commands: commands
            .into_iter()
            .map(|(name, command)| Entry {
                name: name.to_owned(),
                command,
            })
            .collect(),
    }
}

/// The tree of every leaf.
pub fn tree() -> &'static Group<Verb> {
    static TREE: LazyLock<Group<Verb>> = LazyLock::new(build);
    &TREE
}

fn build() -> Group<Verb> {
    group_of(ROOT_HELP, vec![
        ("todo", group("the scout's triage list: findings the panel reads", vec![
            ("add", verb(Access::Main, Handler::sync(todo::add), "record a finding; prints its id", vec![
                Opt::string("title").required().help("one line naming the finding, at most 60 characters: what the folded panel row shows"),
                Opt::string("text").required().help("the finding, one paragraph, as the scout wrote it; the same text as another todo's is refused"),
                Opt::strings("from").help("the message it rests on, one value per message, repeatable; the first one becomes the todo's source. A value is key=value pairs separated by `;`, channel and id required: channel=<gmail-work|gmail-perso|slack|whatsapp|imessage>;id=<message id>[;permalink=<url>][;sender=<name>][;date=<ISO 8601 instant>][;chat=<WhatsApp JID|iMessage chat id>]. Slack: channel=slack;id=C0123ABCD:1765012345.123456;permalink=https://acme.slack.com/archives/C0123ABCD/p1765012345123456;sender=Ann;date=2026-12-06T09:30:00Z"),
                Opt::string("source").choices(["gmail-work", "gmail-perso", "slack", "whatsapp", "imessage", "panel"]).help("only for a writer with no message: panel, the user's own hand; refused for a session"),
            ])),
            ("list", verb(Access::Any, Handler::sync(todo::list), "live rows, the most pressing level first then the oldest", vec![
                Opt::flag("all").help("every band, closed rows included (the panel's page reads it)"),
                Opt::strings("band").help("only these bands: needs, hand, later, closed; default needs,hand"),
                Opt::strings("source").help("only todos a message of these channels cites (or whose own source is one)"),
                Opt::strings("level").choices(["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"]).help("only these levels"),
                Opt::strings("state").choices(["new", "in_progress", "ask", "error", "done", "stale", "cancelled", "noise", "postponed"]).help("only these states"),
                Opt::string("q").help("words, matched as prefixes over titles, texts and the cited messages"),
                Opt::string("sort").help("comma-separated keys, `-` for descending: level, age, state, source, title (default level,-age)"),
                Opt::int("limit").help("at most this many rows; default every one"),
                Opt::flag("json").help("the panel's shape: id, title, text, source, sources, state, level, postponed_until, note, recorded_by, created_ts, state_ts, seen_ts, band, unseen"),
            ])),
            ("postpone", verb(Access::User, Handler::sync(todo::postpone), "hide until --for elapses; forever never surfaces", vec![
                Opt::string("id").required(),
                Opt::string("for").required().choices(["1h", "1d", "1w", "1m", "forever"]).help("1h, 1d, 1w, 1m (30 days), forever"),
            ])),
            ("set-title", verb(Access::User, Handler::sync(todo::set_title), "rename a todo: the one line the folded panel row shows", vec![
                Opt::string("id").required(),
                Opt::string("title").required().help("one line naming the finding, at most 60 characters"),
            ])),
            ("set-state", verb(Access::User, Handler::async_fn(todo::set_state), "move a todo to a triage state; error and ask need --note", vec![
                Opt::string("id").required(),
                Opt::string("state").required().choices(["done", "stale", "cancelled", "noise", "in_progress", "ask", "error", "new"]).help("new: back to not started; noise: the scout was wrong, it was never a todo (closed; counted per source by `scout prefilter-report`)"),
                Opt::string("note").help("why it errored, or what was asked"),
            ])),
            ("undo", verb(Access::User, Handler::sync(todo::undo), "revert a todo's last change (state, note, postpone window, level); again redoes; nothing sent is recalled", vec![
                Opt::string("id").required(),
            ])),
            ("reply-draft", verb(Access::User, Handler::async_fn(todo::reply_draft_verb), "draft replies to the todo's newest cited message in the user's voice; prints the target and every draft", vec![
                Opt::string("id").required(),
                Opt::int("draft").help("revise this draft id (needs --instruction)"),
                Opt::string("instruction").help("the change request for --draft, at most 500 characters"),
            ])),
            ("reply-decide", verb(Access::User, Handler::async_fn(todo::reply_decide_verb), "yes sends the draft on its channel (or copies it when the host can't send there); no declines it", vec![
                Opt::int("draft").required(),
                Opt::string("decision").required().choices(["yes", "no"]),
            ])),
            ("followups", verb(Access::User, Handler::sync(followups::list), "the follow-ups the scout proposed with a todo: yes/no answers, calendar changes and commitments", vec![
                Opt::string("id").required().help("the todo's id"),
            ])),
            ("followup-draft", verb(Access::User, Handler::async_fn(followups::draft_verb), "The user only: draft their answer to a yes/no follow-up, their refusal of a commitment (--answer no), or once its todo is done the message telling its person so (--answer done), in their voice; nothing is sent", vec![
                Opt::int("id").required().help("the follow-up's id"),
                Opt::string("answer").required().choices(["yes", "no", "done"]),
                Opt::string("comment").help("a commitment's refusal: why, in the user's words"),
            ])),
            ("followup-send", verb(Access::User, Handler::async_fn(followups::send_verb), "The user only: send the answer they confirmed on the message's channel (or copy it when the host can't send there), then close the todo: done, or cancelled for a refused commitment; a done reply (--answer yes) leaves it done", vec![
                Opt::int("id").required().help("the follow-up's id"),
                Opt::string("answer").required().choices(["yes", "no"]),
                Opt::string("body").required().help("the answer as the user confirmed it"),
            ])),
            ("followup-accept", verb(Access::User, Handler::async_fn(followups::accept_verb), "The user only: accept a commitment: send a very short acknowledgement in their voice at once, then put the todo in progress, flagged committed", vec![
                Opt::int("id").required().help("the follow-up's id"),
            ])),
            ("followup-lookup", verb(Access::User, Handler::sync(followups::lookup_verb), "The user only: have the integrator find the event a calendar update or delete acts on", vec![
                Opt::int("id").required().help("the follow-up's id"),
            ])),
            ("followup-apply", verb(Access::User, Handler::sync(followups::apply_verb), "The user only: have the integrator make the calendar change they confirmed", vec![
                Opt::int("id").required().help("the follow-up's id"),
                Opt::flag("notify").help("send the guests Google's update; without it nobody is mailed"),
            ])),
            ("followup-dismiss", verb(Access::User, Handler::sync(followups::dismiss_verb), "The user only: set a follow-up aside", vec![
                Opt::int("id").required().help("the follow-up's id"),
            ])),
            ("resolve-chats", verb(Access::User, Handler::async_fn(todo::resolve_chats_verb), "find the chat of every WhatsApp/iMessage citation that has none (dry run without --apply)", vec![
                Opt::flag("apply").help("write the chats found"),
            ])),
            ("set-level", verb(Access::Any, Handler::sync(todo::set_level), "main session only: change a todo's emergency level", vec![
                Opt::string("id").required().help("the todo's id, as `todo add` or `todo list` printed it, e.g. Dy"),
                Opt::string("level").required().choices(["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"]).help("the emergency level: CRITICAL, HIGH, MEDIUM, LOW or NONE"),
            ])),
            ("reset", verb(Access::User, Handler::sync(todo::reset), "back the db up, delete every todo, and set the channels back to --since (dry run without --yes)", vec![
                Opt::string("since").required().help("ISO 8601 instant the channels resume from"),
                Opt::string("channels").required().help("comma-separated: gmail-work,gmail-perso,slack,whatsapp,imessage"),
                Opt::flag("yes").help("do it; without it the counts print and nothing changes"),
            ])),
        ])),
        ("scout", group("scout: one channel tracker per source switched on; its findings are todos", vec![
            ("enable", verb(Access::Main, Handler::sync(scout::enable), "switch one source on: vigied scans it on that source's schedule", vec![
                Opt::string("source").required().choices(["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]).help("the scout source"),
            ])),
            ("disable", verb(Access::Main, Handler::sync(scout::disable), "switch one source off: its schedule goes, what it already read stays", vec![
                Opt::string("source").required().choices(["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]).help("the scout source"),
            ])),
            ("sources", verb(Access::Main, Handler::sync(scout::sources), "the sources Settings → Scout lists: Slack and both Gmails until one is added or removed, and every running one", vec![])),
            ("add", verb(Access::Main, Handler::sync(scout::add), "main session or the user: list a source on Settings → Scout; its scout stays off until enabled", vec![
                Opt::string("source").required().choices(["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]),
            ])),
            ("remove", verb(Access::Main, Handler::sync(scout::remove), "main session or the user: take a source off Settings → Scout, turning it off first when it is on", vec![
                Opt::string("source").required().choices(["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]),
            ])),
            ("show", verb(Access::Main, Handler::sync(scout::show_verb), "one source's scans, its schedule's last firing and its cursors", vec![
                Opt::string("source").required().choices(["slack", "gmail-work", "gmail-perso", "whatsapp", "imessage"]).help("the scout source"),
            ])),
            ("prefilter-report", verb(Access::Main, Handler::sync(scout::prefilter_report), "the Slack pre-filter's shadow log, summed: what it would drop, and the findings it would have lost; and per source, the todos the user marked noise", vec![
                Opt::string("since").help("ISO instant to count from; default the whole log"),
            ])),
        ])),
        ("notify", verb(Access::Main, Handler::async_fn(notify::notify_verb), "send one ntfy push to the user (scout.json ntfy); exit 1 unless sent", vec![
            Opt::string("title").required().help("the push notification's title, one short line"),
            Opt::string("message").required().help("the push notification's text"),
        ])),
        ("notify-sync", verb(Access::Local, Handler::async_fn(notify::notify_sync_verb), "fold the user's 👍/👎 verdicts from the ntfy topic into the notification log, as the service does every 5 min", vec![])),
    ])
}

/// One option of a leaf, as `GET /v1/verbs` lists it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct OptionView {
    /// The key the leaf's code reads.
    pub key: String,
    /// The flag as typed, `--source`.
    pub flag: String,
    /// `string`, `strings` (repeatable), `flag` or `int`.
    pub kind: String,
    /// A run without it is a usage error.
    pub required: bool,
    /// The only values it takes, when it takes a few.
    pub choices: Option<Vec<String>>,
    pub help: String,
}

/// One leaf, as `GET /v1/verbs` lists it.
#[derive(Debug, Clone, PartialEq, Serialize, ToSchema)]
pub struct VerbLeaf {
    /// The words that name it, `todo add`.
    pub path: String,
    pub options: Vec<OptionView>,
    pub help: String,
    /// Who may run it: `any` (any session), `main` (the main session), `user` (the user and the service) or `local`
    /// (where it is typed, never for a session).
    pub access: String,
}

fn view(opt: &Opt) -> OptionView {
    OptionView {
        key: opt.key.clone(),
        flag: flag_of(opt),
        kind: opt.kind_name().to_owned(),
        required: opt.is_required(),
        choices: opt.choice_list().map(<[String]>::to_vec),
        help: opt.help.clone(),
    }
}

fn collect(group: &Group<Verb>, prefix: &str, out: &mut Vec<VerbLeaf>) {
    for entry in &group.commands {
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix} {}", entry.name)
        };
        match &entry.command {
            Command::Group(inner) => collect(inner, &path, out),
            Command::Leaf(leaf) => out.push(VerbLeaf {
                path,
                options: leaf.opts.iter().map(view).collect(),
                help: leaf.help.clone(),
                access: leaf.data.access.name().to_owned(),
            }),
        }
    }
}

/// Every leaf, in the tree's order: what `GET /v1/verbs` answers.
pub fn leaves() -> Vec<VerbLeaf> {
    let mut out = Vec::new();
    collect(tree(), "", &mut out);
    out
}
