//! One row of Settings, as the page reads it, and the page's sections and tabs (the rows Vigie owns).
//! A row serialises to the JSON keys the web reads (camelCase, absent fields left out).

use std::collections::BTreeMap;

use serde::Serialize;

/// The page's sections, in the order it draws them. `Panel` holds the panel's own rows (its folds, its interval) and
/// the stored settings only the panel reads. `McpLogins` holds no row: the page draws the MCP servers' logins there
/// (`/api/mcp-auth/*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum Section {
    Models,
    Roles,
    Schedules,
    Scout,
    Capacity,
    Merge,
    Backup,
    Secrets,
    #[serde(rename = "MCP logins")]
    McpLogins,
    Telemetry,
    Vocabulary,
    Upgrade,
    Panel,
    Prompts,
}

impl Section {
    /// `SECTIONS`, in order.
    pub const ALL: [Section; 14] = [
        Section::Models,
        Section::Roles,
        Section::Schedules,
        Section::Scout,
        Section::Capacity,
        Section::Merge,
        Section::Backup,
        Section::Secrets,
        Section::McpLogins,
        Section::Telemetry,
        Section::Vocabulary,
        Section::Upgrade,
        Section::Panel,
        Section::Prompts,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Section::Models => "Models",
            Section::Roles => "Roles",
            Section::Schedules => "Schedules",
            Section::Scout => "Scout",
            Section::Capacity => "Capacity",
            Section::Merge => "Merge",
            Section::Backup => "Backup",
            Section::Secrets => "Secrets",
            Section::McpLogins => "MCP logins",
            Section::Telemetry => "Telemetry",
            Section::Vocabulary => "Vocabulary",
            Section::Upgrade => "Upgrade",
            Section::Panel => "Panel",
            Section::Prompts => "Prompts",
        }
    }
}

/// Where a `set` argv takes the new value.
pub const VALUE: &str = "{value}";

/// `config set --id <id> --value VALUE`: the argv of every setting `config set` writes.
pub fn config_set(id: &str) -> Vec<String> {
    ["config", "set", "--id", id, "--value", VALUE]
        .map(str::to_owned)
        .to_vec()
}

/// `config unset --id <id>`: the argv that gives a setting `config set` writes its default back.
pub fn config_unset(id: &str) -> Vec<String> {
    ["config", "unset", "--id", id].map(str::to_owned).to_vec()
}

/// A choice of a `submenu` row, its value, its label, and what it does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingOption {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub label: String,
    pub value: String,
}

/// The scout sources whose chats or channels an allowlist row picks from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AllowlistSource {
    Whatsapp,
    Imessage,
    Slack,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if hands a reference"
)]
fn is_false(b: &bool) -> bool {
    !*b
}
/// How the page edits a row. `switch`: Enter/Space flip it. `enum`: Enter/Space cycle
/// `values`. `submenu`: Enter opens `options`. `text`: an inline field (`secret` masks it; `mono` marks a path, url,
/// id, model or command). `number`: a whole number from `min`. `model`: a picker over the models, `off` the value
/// an explicit Off entry writes. `allowlist`: a scout's chats as
/// chips over a search of `source`'s list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "k", rename_all = "lowercase")]
pub enum Control {
    Switch,
    Enum {
        values: Vec<String>,
    },
    Submenu {
        options: Vec<SettingOption>,
    },
    Text {
        #[serde(skip_serializing_if = "is_false")]
        secret: bool,
        #[serde(skip_serializing_if = "is_false")]
        mono: bool,
    },
    Number {
        min: i64,
    },
    Model {
        #[serde(skip_serializing_if = "Option::is_none")]
        off: Option<String>,
        /// `tool`: the row's answers need a schema-forced tool call (a provider without `tool_choice` is offered,
        /// marked "validated after the call").
        #[serde(skip_serializing_if = "Option::is_none")]
        enforce: Option<String>,
    },
    Allowlist {
        source: AllowlistSource,
    },
    /// A default system prompt: the page shows its state and opens an editor over `Setting.prompt`.
    Prompt,
}

impl Control {
    /// The text control, `mono` when the id names a path, url, id, model or command.
    pub fn text_for(id: &str) -> Control {
        let lower = id.to_ascii_lowercase();
        let mono = [
            "path", "dir", "url", "endpoint", "host", "command", "model", "id",
        ]
        .iter()
        .any(|end| lower.ends_with(end));
        Control::Text {
            secret: false,
            mono,
        }
    }
}
/// Shown only while row `id`'s value is `is`, or is not `isNot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct When {
    pub id: String,
    #[serde(flatten)]
    pub test: WhenTest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum WhenTest {
    #[serde(rename = "is")]
    Is(String),
    #[serde(rename = "isNot")]
    IsNot(String),
}

impl When {
    pub fn is(id: &str, value: &str) -> When {
        When {
            id: id.to_owned(),
            test: WhenTest::Is(value.to_owned()),
        }
    }
}

/// `live`: the next read sees it. `restart`: something must start again first; the note says what.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Applies {
    Live,
    Restart,
}
/// An on/off row: its state and the argv for each direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Toggle {
    pub enabled: bool,
    pub off: Vec<String>,
    pub on: Vec<String>,
}
/// A default system prompt's row (`prompt.<id>`): what the page's editor needs besides the row's `value` (the text that
/// runs) and `default` (the shipped text).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptInfo {
    /// Whether an override runs in place of the default.
    pub overridden: bool,
    /// An override written against an older default than this release ships.
    pub default_changed: bool,
    /// `text` or `template`: a template reads placeholders, which an override must keep.
    pub kind: String,
    /// The values a template may read, each with what fills it.
    pub placeholders: Vec<PromptPlaceholder>,
    /// The workspace's words a template may also read.
    pub words: Vec<String>,
    /// The placeholders an override must keep.
    pub required: Vec<String>,
    pub set_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptPlaceholder {
    pub name: String,
    pub what: String,
}
/// One row of `config get`. Every row has an editor: `set`, `toggle`, `stdinSet` or `key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Setting {
    pub applies: Applies,
    /// The message channel a row stands for (`slack`, `gmail-work`, …): a scout's row, whose icon the web app draws
    /// beside it and lets the user change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub control: Control,
    /// The value it has when nothing is stored, as `value` would show it; none where none exists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// What the editor starts from, when not `value`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub draft: Option<String>,
    pub id: String,
    pub label: String,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove: Option<Vec<String>>,
    #[serde(skip_serializing_if = "is_false")]
    pub secret: bool,
    pub section: Section,
    /// The `vigie` argv (without `vigie`) that sets it, VALUE in place of the new value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set: Option<Vec<String>>,
    /// Where it lives: a db column, a file, an env var, a code constant.
    pub source: String,
    /// The argv that sets this secret; the value goes to its stdin.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stdin_set: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toggle: Option<Toggle>,
    /// The argv that gives the default back; present on every row with a `default`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unset: Option<Vec<String>>,
    /// The current value as text; null on a secret, which is never read, let alone printed.
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub when: Option<When>,
    /// The panel writes it through `set_setting`, not through `set`: a main-only verb refuses the
    /// panel's pane. Inserted last, as TS's `{...row, direct: true}`.
    #[serde(skip_serializing_if = "is_false")]
    pub direct: bool,
}

impl Setting {
    /// A row with its identity and every optional field absent; `value` empty, `note` and `source` empty.
    pub fn new(
        id: &str,
        section: Section,
        label: &str,
        applies: Applies,
        control: Control,
    ) -> Setting {
        Setting {
            applies,
            channel: None,
            control,
            default: None,
            direct: false,
            draft: None,
            id: id.to_owned(),
            label: label.to_owned(),
            note: String::new(),
            prompt: None,
            remove: None,
            secret: false,
            section,
            set: None,
            source: String::new(),
            stdin_set: None,
            toggle: None,
            unset: None,
            value: Some(String::new()),
            warning: None,
            when: None,
        }
    }
}
/// The rows `when` keeps, given every row's value; a value in flight (`pending`) counts before the read one.
pub fn visible_rows<'r>(
    rows: &'r [Setting],
    pending: &BTreeMap<String, String>,
) -> Vec<&'r Setting> {
    let value_of = |id: &str| -> &str {
        pending.get(id).map_or_else(
            || {
                rows.iter()
                    .find(|r| r.id == id)
                    .and_then(|r| r.value.as_deref())
                    .unwrap_or("")
            },
            String::as_str,
        )
    };
    rows.iter()
        .filter(|row| match &row.when {
            None => true,
            Some(When { id, test }) => {
                let value = value_of(id);
                match test {
                    WhenTest::Is(is) => value == is,
                    WhenTest::IsNot(not) => value != not,
                }
            }
        })
        .collect()
}

/// Whether the row differs from its default; a secret never does, its value is never read.
pub fn is_changed(row: &Setting) -> bool {
    match (&row.default, &row.value) {
        (Some(default), Some(value)) => value != default,
        _ => false,
    }
}

/// The page's tabs, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tab {
    Sessions,
    Automation,
    Merge,
    Cloud,
    Panel,
    Prompts,
}

/// A tab's label, its one-sentence lead and its ordered groups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabMeta {
    pub tab: Tab,
    pub label: &'static str,
    pub lead: &'static str,
    pub groups: &'static [Section],
}

/// `TAB_META`, in tab order.
pub const TAB_META: [TabMeta; 6] = [
    TabMeta {
        tab: Tab::Sessions,
        label: "Sessions",
        lead: "Which profiles the workspace runs, the models its sessions run and how much work each takes.",
        groups: &[Section::Models, Section::Roles, Section::Capacity],
    },
    TabMeta {
        tab: Tab::Automation,
        label: "Automation",
        lead: "What runs by itself: the schedules, the scouts and self-upgrades.",
        groups: &[Section::Schedules, Section::Scout, Section::Upgrade],
    },
    TabMeta {
        tab: Tab::Merge,
        label: "Merge",
        lead: "How pull requests merge.",
        groups: &[Section::Merge],
    },
    TabMeta {
        tab: Tab::Cloud,
        label: "Secrets & backup",
        lead: "The sealed secrets, the MCP servers' logins, where backups go and where telemetry is sent.",
        groups: &[
            Section::Secrets,
            Section::McpLogins,
            Section::Backup,
            Section::Telemetry,
        ],
    },
    TabMeta {
        tab: Tab::Panel,
        label: "Panel",
        lead: "What the panel shows, and the words the whole workspace speaks.",
        groups: &[Section::Panel, Section::Vocabulary],
    },
    TabMeta {
        tab: Tab::Prompts,
        label: "Prompts",
        lead: "The system prompts Vigie ships: read them, override one, or give its default back.",
        groups: &[Section::Prompts],
    },
];

/// The tab a section's rows are drawn on.
pub fn tab_of(section: Section) -> Option<Tab> {
    TAB_META
        .iter()
        .find(|meta| meta.groups.contains(&section))
        .map(|meta| meta.tab)
}
