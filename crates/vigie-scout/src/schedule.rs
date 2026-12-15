//! The scouts' schedules: one `scout-scan:<source>` row per enabled source, Europe/Paris, each with its own default
//! crontab, and the two host-wide rows `notify-sync` and `vigie-backup` (spec §1.6). [`ensure_schedules`] gives every
//! one its row, once; vigied calls it at boot (§1.2 step 3).

use serde_json::{Map, Value};
use vigie_core::Error;
use vigie_db::Db;

use super::seed::{ScheduleSeed, ensure_row};

/// The row of a source's scans is `scout-scan:<source>`; it runs `scout.scan`.
pub const SCAN_CRON: &str = "scout-scan";
pub const SCAN_ACTION: &str = "scout.scan";
/// The verdict collector's row and action.
pub const NOTIFY_SYNC: &str = "notify-sync";
pub const NOTIFY_SYNC_ACTION: &str = "notify.sync";
/// The daily sealed backup's row and action.
pub const VIGIE_BACKUP: &str = "vigie-backup";
pub const VIGIE_BACKUP_ACTION: &str = "vigie.backup";

/// `scout-scan:slack`.
pub fn scan_cron(source: &str) -> String {
    format!("{SCAN_CRON}:{source}")
}

/// The source a `scout-scan:<source>` row scans; none for any other row.
pub fn source_of_cron(name: &str) -> Option<&str> {
    name.strip_prefix(SCAN_CRON)?
        .strip_prefix(':')
        .filter(|s| !s.is_empty())
}

/// Each source's default crontab: personal mail twice a day, work mail every two hours, chats every ten minutes.
pub const SCAN_SCHEDULES: [(&str, &str); 5] = [
    ("gmail-perso", "0 9,18 * * *"),
    ("gmail-work", "0 */2 * * *"),
    ("slack", "*/10 * * * *"),
    ("whatsapp", "*/10 * * * *"),
    ("imessage", "*/10 * * * *"),
];

/// The verdict collector's default crontab (spec §1.6).
pub const NOTIFY_SYNC_SCHEDULE: &str = "*/5 * * * *";
/// The daily backup's default crontab.
pub const VIGIE_BACKUP_SCHEDULE: &str = "30 3 * * *";

/// The default crontab of one source's scout.
pub fn scan_schedule(source: &str) -> Result<&'static str, Error> {
    SCAN_SCHEDULES
        .iter()
        .find(|(s, _)| *s == source)
        .map(|(_, schedule)| *schedule)
        .ok_or_else(|| {
            Error::internal(format!(
                "no default scan schedule for source {}",
                Value::from(source)
            ))
        })
}

/// The seed of one source's scan row.
pub fn scan_seed(source: &str) -> Result<ScheduleSeed, Error> {
    Ok(ScheduleSeed {
        name: scan_cron(source),
        schedule: scan_schedule(source)?.to_owned(),
        action: SCAN_ACTION.to_owned(),
        arg: Some(source.to_owned()),
    })
}

/// Give `notify-sync` and `vigie-backup` their rows, and every enabled source (a `scout_scans` row) its
/// `scout-scan:<source>` row, if they have none. A row already there, edited or disabled, is left as it is. Returns
/// `{"<row name>": "added"|"present"}`: the two host-wide rows first, then the scouts' in source order.
pub fn ensure_schedules(db: &Db, now: f64) -> Result<Map<String, Value>, Error> {
    let mut out = Map::new();
    for seed in [
        ScheduleSeed {
            name: NOTIFY_SYNC.to_owned(),
            schedule: NOTIFY_SYNC_SCHEDULE.to_owned(),
            action: NOTIFY_SYNC_ACTION.to_owned(),
            arg: None,
        },
        ScheduleSeed {
            name: VIGIE_BACKUP.to_owned(),
            schedule: VIGIE_BACKUP_SCHEDULE.to_owned(),
            action: VIGIE_BACKUP_ACTION.to_owned(),
            arg: None,
        },
    ] {
        out.insert(seed.name.clone(), Value::from(ensure_row(db, &seed, now)?));
    }
    let mut stmt = db
        .conn()
        .prepare("SELECT source FROM scout_scans ORDER BY source")?;
    let sources = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);
    for source in sources {
        let seed = scan_seed(&source)?;
        out.insert(seed.name.clone(), Value::from(ensure_row(db, &seed, now)?));
    }
    Ok(out)
}
