//! The types the API reads and answers, as its `OpenAPI` document declares them ([`super::openapi`]). A request body
//! (`…Body`) and a query deserialize: the routes decode their input into them ([`super::extract`]). An answer's type
//! is what the document promises of it: the routes answer the stores' own values, and the shared ones match the
//! pinned contract field for field (`tests/schema.rs` checks them against `tests/fixtures`), but for
//! `tickets` on [`Todo`] and [`TodoListed`] (spec §3.2).
#![allow(
    clippy::large_enum_variant,
    clippy::struct_excessive_bools,
    clippy::doc_markdown,
    reason = "the shapes and words of the document: an answer's type is never built, and its doc comment is the description"
)]

use serde::{Deserialize, Serialize};
use utoipa::openapi::schema::{
    AdditionalProperties, AnyOfBuilder, Array, ArrayBuilder, Object, ObjectBuilder, Schema,
};
use utoipa::openapi::{RefOr, Type as OasType};
use utoipa::{PartialSchema, ToSchema};

use std::collections::BTreeMap;

use super::extract::{self, ANY};

/// A boolean that is always `true` when present (`{"type": "boolean", "enum": [true]}`).
fn only_true() -> Object {
    ObjectBuilder::new()
        .schema_type(OasType::Boolean)
        .enum_values(Some([true]))
        .build()
}

/// `SeenBody.ids`: todo ids, none empty.
fn todo_ids() -> Array {
    let item = ObjectBuilder::new()
        .schema_type(OasType::String)
        .min_length(Some(1));
    ArrayBuilder::new().items(item).build()
}

/// `null`, the one value (`{"type": "null"}`).
fn only_null() -> Object {
    ObjectBuilder::new().schema_type(OasType::Null).build()
}

/// `T`'s branches, each object closed (`additionalProperties: false`): serde's `deny_unknown_fields` on an enum,
/// which utoipa does not write.
fn closed<T: PartialSchema>() -> RefOr<Schema> {
    let close = |item: &mut RefOr<Schema>| {
        if let RefOr::T(Schema::Object(object)) = item {
            object.additional_properties = Some(Box::new(AdditionalProperties::FreeForm(false)));
        }
    };
    match T::schema() {
        RefOr::T(Schema::OneOf(mut one)) => {
            one.items.iter_mut().for_each(close);
            RefOr::T(Schema::OneOf(one))
        }
        other => other,
    }
}

/// [`closed`] branches as `anyOf`.
fn closed_any_of<T: PartialSchema>() -> RefOr<Schema> {
    match closed::<T>() {
        RefOr::T(Schema::OneOf(one)) => one
            .items
            .into_iter()
            .fold(AnyOfBuilder::new(), AnyOfBuilder::item)
            .into(),
        other => other,
    }
}

/// A component whose schema is another type's, reshaped: `$name` is `$shape::<$of>()`, and holds what `$of` refers
/// to.
macro_rules! reshaped {
    ($(#[$doc:meta])* $name:ident = $shape:ident($of:ty)) => {
        $(#[$doc])*
        #[derive(Debug, Serialize)]
        pub struct $name;

        impl PartialSchema for $name {
            fn schema() -> RefOr<Schema> {
                $shape::<$of>()
            }
        }

        impl ToSchema for $name {
            fn schemas(schemas: &mut Vec<(String, RefOr<Schema>)>) {
                <$of as ToSchema>::schemas(schemas);
            }
        }
    };
}

reshaped!(
    /// The setting a row shows under: another's value is, or is not.
    RowWhen = closed_any_of(SettingRowWhen)
);
reshaped!(
    /// How a setting row is edited.
    SettingControl = closed(SettingControlKind)
);

#[derive(Debug, Serialize, ToSchema)]
pub enum Level {
    #[serde(rename = "CRITICAL")]
    Critical,
    #[serde(rename = "HIGH")]
    High,
    #[serde(rename = "MEDIUM")]
    Medium,
    #[serde(rename = "LOW")]
    Low,
    #[serde(rename = "NONE")]
    None,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoCounts {
    pub band: TodoTally,
    pub age: TodoTally,
    pub source: TodoTally,
    pub level: TodoTally,
    pub state: TodoTally,
    pub commitment: TodoTally,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoSummary {
    pub bands: TodoTally,
    pub unseen_needs: i64,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoTally(pub BTreeMap<String, i64>);

#[derive(Debug, Serialize, ToSchema)]
pub struct TodosPage {
    pub items: Todos,
    pub total: i64,
    pub counts: TodoCounts,
    pub summary: TodoSummary,
    /// What `cursor` takes to read the next page; null on the last page
    #[schema(required = true)]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Todos(pub Vec<TodoListed>);

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoMatchesItem {
    pub id: String,
    pub state: String,
    #[schema(required = true)]
    pub postponed_until: Option<f64>,
    #[schema(inline)]
    pub level: Level,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoMatches(pub Vec<TodoMatchesItem>);

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoSourcesItem {
    pub channel: String,
    pub msg_id: String,
    #[schema(required = true)]
    pub permalink: Option<String>,
    #[schema(required = true)]
    pub sender: Option<String>,
    #[schema(required = true)]
    pub msg_ts: Option<f64>,
    #[schema(required = true)]
    pub chat: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum TodoState {
    #[serde(rename = "new")]
    New,
    #[serde(rename = "postponed")]
    Postponed,
    #[serde(rename = "in_progress")]
    InProgress,
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "stale")]
    Stale,
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "cancelled")]
    Cancelled,
    #[serde(rename = "noise")]
    Noise,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Band {
    #[serde(rename = "needs")]
    Needs,
    #[serde(rename = "hand")]
    Hand,
    #[serde(rename = "later")]
    Later,
    #[serde(rename = "closed")]
    Closed,
}

/// whom the user's commitment to it came from: asked (the user accepted what the sender asked them to take on) or made (they wrote they would do it); null when they did not commit to it
#[derive(Debug, Serialize, ToSchema)]
pub enum Commitment {
    #[serde(rename = "asked")]
    Asked,
    #[serde(rename = "made")]
    Made,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Todo {
    pub id: String,
    pub title: String,
    pub text: String,
    pub source: String,
    #[schema(inline)]
    pub sources: Vec<TodoSourcesItem>,
    pub subjects: Vec<String>,
    /// The tickets it is linked to, in any workspace, oldest link first
    #[schema(inline)]
    pub tickets: Vec<TodoTicketsItem>,
    #[schema(inline)]
    pub state: TodoState,
    #[schema(inline)]
    pub level: Level,
    #[schema(required = true)]
    pub postponed_until: Option<f64>,
    pub note: String,
    #[schema(required = true)]
    pub recorded_by: Option<String>,
    pub created_ts: f64,
    pub state_ts: f64,
    #[schema(required = true)]
    pub seen_ts: Option<f64>,
    /// the channel it came from: its first cited message's, a scan finding's cited channel, else its source
    pub channel: String,
    /// when the message it rests on was sent (the earliest), as its citation or its message id says; null when unknown
    #[schema(required = true)]
    pub cited_ts: Option<f64>,
    #[schema(inline)]
    pub band: Band,
    pub unseen: bool,
    #[schema(inline, required = true)]
    pub commitment: Option<Commitment>,
    /// when the commitment is due, stated or implied by its message; null without one
    #[schema(required = true)]
    pub due_ts: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum TodoStateBodyState {
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "stale")]
    Stale,
    #[serde(rename = "cancelled")]
    Cancelled,
    #[serde(rename = "noise")]
    Noise,
    #[serde(rename = "in_progress")]
    InProgress,
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "new")]
    New,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TodoStateBody {
    #[schema(inline)]
    pub state: TodoStateBodyState,
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub note: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum TodoLevelBodyLevel {
    #[serde(rename = "CRITICAL")]
    Critical,
    #[serde(rename = "HIGH")]
    High,
    #[serde(rename = "MEDIUM")]
    Medium,
    #[serde(rename = "LOW")]
    Low,
    #[serde(rename = "NONE")]
    None,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TodoLevelBody {
    #[schema(inline)]
    pub level: TodoLevelBodyLevel,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PostponeBody {
    pub window: PostponeWindow,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum PostponeWindow {
    #[serde(rename = "1h")]
    V1h,
    #[serde(rename = "1d")]
    V1d,
    #[serde(rename = "1w")]
    V1w,
    #[serde(rename = "1m")]
    V1m,
    #[serde(rename = "forever")]
    Forever,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct TodoSendBody {
    pub title: String,
    pub text: String,
    /// `panel` unless the writer cites messages: the only source a todo with no message may have
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub source: Option<String>,
    /// who records it; the caller's own name when absent
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub recorded_by: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Seen {
    pub seen: f64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct SeenBody {
    #[serde(deserialize_with = "extract::texts::<_, 0, ANY, 1, ANY>")]
    #[schema(schema_with = todo_ids)]
    pub ids: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupTarget {
    pub channel: String,
    pub msg_id: String,
    #[schema(required = true)]
    pub permalink: Option<String>,
    #[schema(required = true)]
    pub sender: Option<String>,
    #[schema(required = true)]
    pub msg_ts: Option<f64>,
    #[schema(required = true)]
    pub chat: Option<String>,
}

/// an event's fields as a change names them; null ones stay as they are (update) or unset (create)
#[derive(Debug, Serialize, ToSchema)]
pub struct EventFields {
    #[schema(required = true)]
    pub title: Option<String>,
    /// RFC 3339 with its offset
    #[schema(required = true)]
    pub start: Option<String>,
    #[schema(required = true)]
    pub end: Option<String>,
    /// IANA zone
    #[schema(required = true)]
    pub timezone: Option<String>,
    pub attendees: Vec<String>,
    #[schema(required = true)]
    pub location: Option<String>,
    #[schema(required = true)]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupDecision {
    pub question: String,
    /// what Yes tells the sender
    pub yes: String,
    /// what No tells the sender
    pub no: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Op {
    #[serde(rename = "create")]
    Create,
    #[serde(rename = "update")]
    Update,
    #[serde(rename = "delete")]
    Delete,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Calendar {
    #[serde(rename = "work")]
    Work,
    #[serde(rename = "perso")]
    Perso,
}

/// the existing event an update or a delete acts on
#[derive(Debug, Serialize, ToSchema)]
pub struct Match {
    #[schema(required = true)]
    pub title: Option<String>,
    #[schema(required = true)]
    pub start: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupCalendar {
    #[schema(inline)]
    pub op: Op,
    #[schema(inline)]
    pub calendar: Calendar,
    pub event: EventFields,
    #[serde(rename = "match")]
    #[schema(inline, required = true)]
    pub match_: Option<Match>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum FollowupKind {
    #[serde(rename = "decision")]
    Decision,
    #[serde(rename = "calendar")]
    Calendar,
    #[serde(rename = "commitment")]
    Commitment,
    #[serde(rename = "done")]
    Done,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum FollowupState {
    #[serde(rename = "open")]
    Open,
    #[serde(rename = "looking")]
    Looking,
    #[serde(rename = "ready")]
    Ready,
    #[serde(rename = "sending")]
    Sending,
    #[serde(rename = "done")]
    Done,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "dismissed")]
    Dismissed,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Answer {
    #[serde(rename = "yes")]
    Yes,
    #[serde(rename = "no")]
    No,
}

/// what the scan proposed the user do about a todo's message: a yes/no answer, one calendar change, a commitment (asked of them, to accept or refuse; or made by them, done at once), or once a commitment's todo is done the reply telling its person so, run only on their click
#[derive(Debug, Serialize, ToSchema)]
pub struct Followup {
    pub id: i64,
    pub todo_id: String,
    #[schema(inline)]
    pub kind: FollowupKind,
    pub target: FollowupTarget,
    #[schema(required = true)]
    pub decision: Option<FollowupDecision>,
    #[schema(required = true)]
    pub calendar: Option<FollowupCalendar>,
    #[schema(required = true)]
    pub commitment: Option<FollowupCommitment>,
    #[schema(inline)]
    pub state: FollowupState,
    #[schema(inline, required = true)]
    pub answer: Option<Answer>,
    #[schema(required = true)]
    pub draft: Option<String>,
    /// a commitment refusal's reason, in the user's words, as they last wrote it
    #[schema(required = true)]
    pub comment: Option<String>,
    #[schema(required = true)]
    pub event_id: Option<String>,
    /// the event an update or a delete acts on, as the integrator's run read it: title, start, end, location, attendees, link
    #[schema(required = true)]
    pub current: Option<serde_json::Map<String, serde_json::Value>>,
    /// who carries the order out: `integrator`
    #[schema(required = true)]
    pub scout: Option<String>,
    /// when the order went out
    #[schema(required = true)]
    pub dispatched_ts: Option<f64>,
    /// a decision's {sent_id} or {copied}; a calendar change's {event_id, link}
    #[schema(required = true)]
    pub result: Option<serde_json::Map<String, serde_json::Value>>,
    #[schema(required = true)]
    pub error: Option<String>,
    pub created_ts: f64,
    pub updated_ts: f64,
}

/// the thread's language, which every answer follows
#[derive(Debug, Serialize, ToSchema)]
pub enum Language {
    #[serde(rename = "fr")]
    Fr,
    #[serde(rename = "en")]
    En,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupCommitment {
    /// what the user takes on, in one line
    pub ask: String,
    /// the deadline as the message words it, if any
    #[schema(required = true)]
    pub deadline: Option<String>,
    #[schema(inline)]
    pub language: Language,
    #[schema(inline)]
    pub origin: Commitment,
    /// whom the user made it to, as the message names them
    #[schema(required = true)]
    pub to: Option<String>,
    /// the deadline resolved: a date (due by its end) or an RFC 3339 time
    #[schema(required = true)]
    pub due: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoListedSourcesItem {
    pub channel: String,
    pub msg_id: String,
    #[schema(required = true)]
    pub permalink: Option<String>,
    #[schema(required = true)]
    pub sender: Option<String>,
    #[schema(required = true)]
    pub msg_ts: Option<f64>,
    #[schema(required = true)]
    pub chat: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct TodoListed {
    pub id: String,
    pub title: String,
    pub text: String,
    pub source: String,
    #[schema(inline)]
    pub sources: Vec<TodoListedSourcesItem>,
    pub subjects: Vec<String>,
    /// The tickets it is linked to, in any workspace, oldest link first
    #[schema(inline)]
    pub tickets: Vec<TodoTicketsItem>,
    #[schema(inline)]
    pub state: TodoState,
    #[schema(inline)]
    pub level: Level,
    #[schema(required = true)]
    pub postponed_until: Option<f64>,
    pub note: String,
    #[schema(required = true)]
    pub recorded_by: Option<String>,
    pub created_ts: f64,
    pub state_ts: f64,
    #[schema(required = true)]
    pub seen_ts: Option<f64>,
    /// the channel it came from: its first cited message's, a scan finding's cited channel, else its source
    pub channel: String,
    /// when the message it rests on was sent (the earliest), as its citation or its message id says; null when unknown
    #[schema(required = true)]
    pub cited_ts: Option<f64>,
    #[schema(inline)]
    pub band: Band,
    pub unseen: bool,
    pub followups: Vec<Followup>,
    #[schema(inline, required = true)]
    pub commitment: Option<Commitment>,
    /// when the commitment is due, stated or implied by its message; null without one
    #[schema(required = true)]
    pub due_ts: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Sections {
    #[serde(rename = "Models")]
    Models,
    #[serde(rename = "Roles")]
    Roles,
    #[serde(rename = "Schedules")]
    Schedules,
    #[serde(rename = "Scout")]
    Scout,
    #[serde(rename = "Capacity")]
    Capacity,
    #[serde(rename = "Merge")]
    Merge,
    #[serde(rename = "Backup")]
    Backup,
    #[serde(rename = "Secrets")]
    Secrets,
    #[serde(rename = "MCP logins")]
    McpLogins,
    #[serde(rename = "Telemetry")]
    Telemetry,
    #[serde(rename = "Vocabulary")]
    Vocabulary,
    #[serde(rename = "Janitor")]
    Janitor,
    #[serde(rename = "Upgrade")]
    Upgrade,
    #[serde(rename = "Panel")]
    Panel,
    #[serde(rename = "Prompts")]
    Prompts,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Applies {
    #[serde(rename = "live")]
    Live,
    #[serde(rename = "restart")]
    Restart,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(untagged)]
pub enum SettingRowWhen {
    V0 {
        id: String,
        is: String,
    },
    V1 {
        id: String,
        #[serde(rename = "isNot")]
        is_not: String,
    },
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Mode {
    #[serde(rename = "fallback")]
    Fallback,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Env {
    pub name: String,
    #[schema(inline)]
    pub mode: Mode,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Toggle {
    pub enabled: bool,
    pub on: Vec<String>,
    pub off: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Scope {
    #[serde(rename = "perso")]
    Perso,
    #[serde(rename = "work")]
    Work,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Via {
    #[serde(rename = "header")]
    Header,
    #[serde(rename = "env")]
    Env,
    #[serde(rename = "oauth")]
    Oauth,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SealedUsedByItem {
    pub consumer: String,
    #[schema(inline)]
    pub via: Via,
    #[schema(inline)]
    pub applies: Applies,
    pub note: String,
    pub active: bool,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Sealed {
    #[schema(inline)]
    pub scope: Scope,
    pub stored: bool,
    #[schema(required = true)]
    pub hint: Option<String>,
    #[serde(rename = "setTs")]
    #[schema(required = true)]
    pub set_ts: Option<f64>,
    #[serde(rename = "rotatedTs")]
    #[schema(required = true)]
    pub rotated_ts: Option<f64>,
    #[serde(rename = "rotatedBy")]
    #[schema(required = true)]
    pub rotated_by: Option<String>,
    #[serde(rename = "lastReadTs")]
    #[schema(required = true)]
    pub last_read_ts: Option<f64>,
    #[serde(rename = "usedBy")]
    #[schema(inline)]
    pub used_by: Vec<SealedUsedByItem>,
    #[serde(rename = "scopeWide")]
    pub scope_wide: Vec<String>,
    pub refs: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum KeyState {
    #[serde(rename = "ok")]
    Ok,
    #[serde(rename = "missing")]
    Missing,
    #[serde(rename = "mismatch")]
    Mismatch,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub path: String,
    pub recipient: String,
    #[schema(inline)]
    pub state: KeyState,
    pub add: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum PromptKind {
    #[serde(rename = "text")]
    Text,
    #[serde(rename = "template")]
    Template,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PromptPlaceholdersItem {
    pub name: String,
    pub what: String,
}

/// A default system prompt's row: what the editor needs besides `value` (the text that runs) and `default` (the shipped text)
#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Prompt {
    pub overridden: bool,
    /// An override written against an older default than this release ships
    #[serde(rename = "defaultChanged")]
    pub default_changed: bool,
    #[schema(inline)]
    pub kind: PromptKind,
    #[schema(inline)]
    pub placeholders: Vec<PromptPlaceholdersItem>,
    pub words: Vec<String>,
    pub required: Vec<String>,
    #[serde(rename = "setTs")]
    #[schema(required = true)]
    pub set_ts: Option<i64>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingRow {
    pub id: String,
    #[schema(inline)]
    pub section: Sections,
    pub label: String,
    #[schema(required = true)]
    pub value: Option<String>,
    pub source: String,
    #[schema(inline)]
    pub applies: Applies,
    pub note: String,
    #[schema(nullable = false)]
    pub set: Option<Vec<String>>,
    #[schema(schema_with = only_true, nullable = false)]
    pub direct: Option<bool>,
    #[schema(nullable = false)]
    pub draft: Option<String>,
    #[schema(nullable = false)]
    pub warning: Option<String>,
    pub control: SettingControl,
    #[schema(nullable = false)]
    pub default: Option<String>,
    #[schema(nullable = false)]
    pub unset: Option<Vec<String>>,
    #[schema(inline, nullable = false)]
    pub when: Option<RowWhen>,
    #[schema(inline, nullable = false)]
    pub env: Option<Env>,
    #[schema(inline, nullable = false)]
    pub toggle: Option<Toggle>,
    #[schema(schema_with = only_true, nullable = false)]
    pub secret: Option<bool>,
    #[schema(inline, nullable = false)]
    pub sealed: Option<Sealed>,
    #[schema(inline, nullable = false)]
    pub key: Option<Key>,
    #[serde(rename = "stdinSet")]
    #[schema(nullable = false)]
    pub stdin_set: Option<Vec<String>>,
    #[schema(nullable = false)]
    pub remove: Option<Vec<String>>,
    #[schema(nullable = false)]
    pub history: Option<Vec<String>>,
    #[schema(inline)]
    pub tab: Id,
    pub changed: bool,
    pub visible: bool,
    #[schema(inline, nullable = false)]
    pub prompt: Option<Prompt>,
    /// The message channel the row stands for (a scout's row): the web app draws its icon beside it
    #[schema(nullable = false)]
    pub channel: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingControlSubmenuOptionsItem {
    pub value: String,
    pub label: String,
    #[schema(nullable = false)]
    pub description: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Enforce {
    #[serde(rename = "tool")]
    Tool,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum SettingControlAllowlistSource {
    #[serde(rename = "whatsapp")]
    Whatsapp,
    #[serde(rename = "imessage")]
    Imessage,
    #[serde(rename = "slack")]
    Slack,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(tag = "k")]
pub enum SettingControlKind {
    #[serde(rename = "switch")]
    Switch {},
    #[serde(rename = "enum")]
    Enum { values: Vec<String> },
    #[serde(rename = "submenu")]
    Submenu {
        #[schema(inline)]
        options: Vec<SettingControlSubmenuOptionsItem>,
    },
    #[serde(rename = "text")]
    Text {
        #[schema(schema_with = only_true, nullable = false)]
        secret: Option<bool>,
        #[schema(schema_with = only_true, nullable = false)]
        mono: Option<bool>,
    },
    #[serde(rename = "number")]
    Number { min: f64 },
    #[serde(rename = "model")]
    Model {
        #[schema(nullable = false)]
        off: Option<String>,
        #[schema(inline, nullable = false)]
        enforce: Option<Enforce>,
    },
    #[serde(rename = "action")]
    Action { label: String },
    #[serde(rename = "secret")]
    Secret {},
    #[serde(rename = "allowlist")]
    Allowlist {
        #[schema(inline)]
        source: SettingControlAllowlistSource,
    },
    #[serde(rename = "prompt")]
    Prompt {},
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ValueBody {
    pub value: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SettingRemoved {
    pub removed: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub enum SourceIconSource {
    #[serde(rename = "slack")]
    Slack,
    #[serde(rename = "gmail-work")]
    GmailWork,
    #[serde(rename = "gmail-perso")]
    GmailPerso,
    #[serde(rename = "whatsapp")]
    Whatsapp,
    #[serde(rename = "imessage")]
    Imessage,
}

/// A source's uploaded icon: where to fetch it, its content hash in the URL
#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceIcon {
    #[schema(inline)]
    pub source: SourceIconSource,
    pub url: String,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceIcons {
    pub icons: Vec<SourceIcon>,
}

#[derive(Debug, Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceIconReset {
    #[schema(inline)]
    pub source: SourceIconSource,
    #[schema(schema_with = only_null)]
    pub url: (),
}

#[derive(Debug, Serialize, ToSchema)]
pub enum Id {
    #[serde(rename = "sessions")]
    Sessions,
    #[serde(rename = "automation")]
    Automation,
    #[serde(rename = "merge")]
    Merge,
    #[serde(rename = "cloud")]
    Cloud,
    #[serde(rename = "panel")]
    Panel,
    #[serde(rename = "prompts")]
    Prompts,
}

/// A scout source with an icon of its own, as a path parameter.
#[derive(Debug, Serialize, ToSchema)]
pub enum IconSource {
    #[serde(rename = "slack")]
    Slack,
    #[serde(rename = "gmail-work")]
    GmailWork,
    #[serde(rename = "gmail-perso")]
    GmailPerso,
    #[serde(rename = "whatsapp")]
    Whatsapp,
    #[serde(rename = "imessage")]
    Imessage,
}

/// A file's bytes, typed by its media type.
#[derive(Debug, Serialize, ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct Binary(pub Vec<u8>);

/// One link of a todo to a host ticket: its workspace and slug, and whether the host last said it closed.
#[derive(Debug, Serialize, ToSchema)]
pub struct TodoTicketsItem {
    pub workspace: String,
    pub slug: String,
    pub closed: bool,
}

/// What an id names: a to-do.
#[derive(Debug, Serialize, ToSchema)]
pub enum IdKind {
    #[serde(rename = "todo")]
    Todo,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct IdsItem {
    #[schema(inline)]
    pub kind: IdKind,
    pub id: String,
    #[schema(required = true)]
    pub old_id: Option<String>,
    pub title: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Ids(pub Vec<IdsItem>);

/// The change counter: bumped by every to-do, source, link or follow-up write.
#[derive(Debug, Serialize, ToSchema)]
pub struct Generation {
    pub generation: i64,
}

/// A ticket of the host's, linked to a todo: `closed_ts` is when the host last said it closed.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LinkBody {
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub workspace: String,
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub slug: String,
    /// Null (or absent) while the ticket is open.
    #[serde(default)]
    #[schema(required = true)]
    pub closed_ts: Option<f64>,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UnlinkBody {
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub workspace: String,
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub slug: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct LinksItem {
    pub todo_id: String,
    pub workspace: String,
    pub slug: String,
    pub created_ts: f64,
    #[schema(required = true)]
    pub closed_ts: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Links(pub Vec<LinksItem>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub enum BulkAction {
    #[serde(rename = "state")]
    State,
    #[serde(rename = "level")]
    Level,
    #[serde(rename = "postpone")]
    Postpone,
    #[serde(rename = "undo")]
    Undo,
}

/// One action over many todos: `ids` is 1 to 1000; `state` (and `note`), `level` or `window`
/// go with their action.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BulkBody {
    #[schema(inline)]
    pub action: BulkAction,
    #[serde(deserialize_with = "extract::texts::<_, 1, 1000, 1, ANY>")]
    #[schema(min_items = 1, max_items = 1000)]
    pub ids: Vec<String>,
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(inline, nullable = false)]
    pub state: Option<TodoStateBodyState>,
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub note: Option<String>,
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(inline, nullable = false)]
    pub level: Option<TodoLevelBodyLevel>,
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub window: Option<PostponeWindow>,
}

/// One id's outcome: the todo as it is now, or the status and words its own route would have answered.
#[derive(Debug, Serialize, ToSchema)]
#[serde(untagged)]
pub enum BulkResult {
    Done {
        id: String,
        #[schema(schema_with = only_true)]
        ok: bool,
        todo: Todo,
    },
    Refused {
        id: String,
        #[schema(schema_with = only_false)]
        ok: bool,
        status: f64,
        error: String,
    },
}

/// A boolean that is always `false`.
fn only_false() -> Object {
    ObjectBuilder::new()
        .schema_type(OasType::Boolean)
        .enum_values(Some([false]))
        .build()
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BulkResults {
    pub results: Vec<BulkResult>,
}

/// A prompt: the text that runs, the hash of the shipped default and whether an override runs in its place.
#[derive(Debug, Serialize, ToSchema)]
pub struct PromptText {
    pub id: String,
    pub text: String,
    pub default_sha: String,
    pub overridden: bool,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct SettingRows(pub Vec<SettingRow>);

/// The picture as stored: PNG, JPEG or WebP bytes.
#[derive(Debug, Serialize, ToSchema)]
#[schema(value_type = String, format = Binary)]
pub struct ImageBytes(pub Vec<u8>);

/// A prompt's replacement text, as sent: raw text.
#[derive(Debug, Serialize, ToSchema)]
#[schema(value_type = String)]
pub struct RawText(pub String);

/// a decision's yes or no; a commitment's no (its refusal), or done once its todo is: the reply telling its person so
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum FollowupAnswerBodyAnswer {
    #[serde(rename = "yes")]
    Yes,
    #[serde(rename = "no")]
    No,
    #[serde(rename = "done")]
    Done,
}

/// What a draft is told: the answer, the reason of a refusal, and the voice to write it in.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct FollowupDraftBody {
    #[schema(inline)]
    pub answer: FollowupAnswerBodyAnswer,
    /// a commitment refusal (answer no): why, in the user's words
    #[serde(deserialize_with = "extract::opt_text::<_, 0, 1000>", default)]
    #[schema(max_length = 1000, nullable = false)]
    pub comment: Option<String>,
    /// the user's voice text, sent by Overlord with every draft: the draft is refused without it
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub voice: Option<String>,
}

/// What an acknowledgement is told: the voice to write it in.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct FollowupAcceptBody {
    /// the user's voice text, sent by Overlord with every acknowledgement: refused without it
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub voice: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub enum FollowupSendBodyAnswer {
    #[serde(rename = "yes")]
    Yes,
    #[serde(rename = "no")]
    No,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct FollowupSendBody {
    #[schema(inline)]
    pub answer: FollowupSendBodyAnswer,
    #[serde(deserialize_with = "extract::text::<_, 1, 10000>")]
    #[schema(min_length = 1, max_length = 10000)]
    pub body: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct FollowupApplyBody {
    /// send the guests Google's update
    #[serde(default, deserialize_with = "extract::present")]
    #[schema(nullable = false)]
    pub notify: Option<bool>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Target {
    pub channel: String,
    pub msg_id: String,
    pub recipient: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupDraft {
    pub followup: Followup,
    #[schema(inline)]
    pub target: Target,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct FollowupAnswered {
    pub followup: Followup,
    pub todo_state: String,
    /// when the answer was copied, not sent: the body for the clipboard
    #[schema(nullable = false)]
    pub body: Option<String>,
    /// why it was copied
    #[schema(nullable = false)]
    pub reason: Option<String>,
}

/// The ticket the integrator opened on a todo to investigate it.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct InvestigateBody {
    /// the workspace the ticket is in
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub workspace: String,
    #[serde(deserialize_with = "extract::text::<_, 1, ANY>")]
    #[schema(min_length = 1)]
    pub slug: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InvestigatingTodoSourcesItem {
    pub channel: String,
    pub msg_id: String,
    #[schema(required = true)]
    pub permalink: Option<String>,
    #[schema(required = true)]
    pub sender: Option<String>,
    #[schema(required = true)]
    pub msg_ts: Option<f64>,
    #[schema(required = true)]
    pub chat: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct InvestigatingTodo {
    pub id: String,
    pub title: String,
    pub text: String,
    pub source: String,
    #[schema(inline)]
    pub sources: Vec<InvestigatingTodoSourcesItem>,
    pub subjects: Vec<String>,
    #[schema(inline)]
    pub state: TodoState,
    #[schema(inline)]
    pub level: Level,
    #[schema(required = true)]
    pub postponed_until: Option<f64>,
    pub note: String,
    #[schema(required = true)]
    pub recorded_by: Option<String>,
    pub created_ts: f64,
    pub state_ts: f64,
    #[schema(required = true)]
    pub seen_ts: Option<f64>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct Investigating {
    #[schema(inline)]
    pub todo: InvestigatingTodo,
    pub slug: String,
}
