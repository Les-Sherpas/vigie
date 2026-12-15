//! The settings the scouts read, by id, with the defaults they fall back to. The Scout section's rows are drawn by
//! `vigie-api` (spec §1.5); this is what the scan and the fetchers read through `vigie_store::stored`.

/// The model a scan and a calendar order run on; empty uses [`DEFAULT_MODEL`] (spec §1.7).
pub const SCOUT_MODEL: &str = "scout.model";
/// The model every call falls back to when the setting of its own is empty.
pub const DEFAULT_MODEL: &str = "models.default";
/// What `models.default` holds when nothing is stored.
pub const DEFAULT_MODEL_FALLBACK: &str = "mimic/auto";
/// One fetch batch's size.
pub const FETCH_LIMIT_SETTING: &str = "scout.fetch-limit";
/// The Slack calls a scan makes.
pub const SLACK_MAX_CALLS_SETTING: &str = "scout.slack-max-calls";
/// The names the user goes by in messages, comma-separated (`"Camille, Cam"`): the scan prompt's `USER_NAME`. Empty,
/// as on a new install, the prompt names no one.
pub const USER_NAME_SETTING: &str = "scout.user-name";
/// The days a source never scanned reads on its first scan.
pub const BACKFILL_DAYS_SETTING: &str = "scout.backfill-days";
/// The days a source never scanned reads on its first scan, when nothing is stored.
pub const BACKFILL_DAYS: i64 = 10;
