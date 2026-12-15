//! The Inbox's one definition of the band, of the filters and of the page: what `GET /api/todos` reads, what the
//! panel's badge counts, and the order `vigie todo list` prints. Everything here is SQL over `todos` (the row's
//! `state_ts`, its citations and the `todos_fts` search index), so the same words mean the same rows everywhere.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use rusqlite::params_from_iter;
use rusqlite::types::Value;
use serde::Serialize;
use vigie_core::Error;
use vigie_core::levels::level_rank_sql;
use vigie_db::Db;

use crate::store::{Todo, select_rows, todos_of};

pub const DAY_S: f64 = 86_400.0;
/// How long a low or unlevelled new todo nobody touched stays in Needs you before it moves to Later.
pub const LATER_DAYS: f64 = 14.0;
/// What a page may ask for; `GET /api/todos`'s `limit` cap.
pub const MAX_LIMIT: usize = 200;

/// What the user has to do about a todo: the web's `bandOf`, in one place. `needs` (new, a question, an error), `hand`
/// (being investigated, or carried by a ticket), `later` (new at a low level and untouched for
/// `LATER_DAYS`), or `closed` (postponed, done, cancelled, stale, noise: nothing to act on, off the list unless asked for).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Band {
    Needs,
    Hand,
    Later,
    Closed,
}

impl Band {
    /// The bands in reading order.
    pub const ALL: [Band; 4] = [Band::Needs, Band::Hand, Band::Later, Band::Closed];

    pub fn as_str(self) -> &'static str {
        match self {
            Band::Needs => "needs",
            Band::Hand => "hand",
            Band::Later => "later",
            Band::Closed => "closed",
        }
    }

    pub fn parse(value: &str) -> Option<Band> {
        Band::ALL.into_iter().find(|b| b.as_str() == value)
    }
}

/// The band, as SQL over `todos`, with `now` a number literal: the server's clock, never a reader's word. `closed`
/// first (a postponed, finished or stale todo is off the list whatever else: `todo::links::CLOSED`'s states and
/// postponed), then anything in hand, then a new LOW/NONE row nobody touched for two weeks, else `needs`.
pub fn band_sql(now: f64) -> String {
    format!(
        "CASE
           WHEN state IN ('cancelled','done','noise','postponed','stale') THEN 'closed'
           WHEN state = 'in_progress'
             OR EXISTS (SELECT 1 FROM todo_tickets s WHERE s.todo_id = todos.id) THEN 'hand'
           WHEN state = 'new' AND level IN ('LOW','NONE') AND COALESCE(state_ts, created_ts) < {cutoff} THEN 'later'
           ELSE 'needs'
         END",
        cutoff = now - LATER_DAYS * DAY_S,
    )
}

/// How old a todo's message is, in the Age filter's steps: sent `today` (the last day), this `week` (one to seven days),
/// this `month` (seven to thirty), or `older`. Disjoint, so each counts once; the message's time, else the todo's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgeBucket {
    Today,
    Week,
    Month,
    Older,
}

impl AgeBucket {
    /// The steps in reading order, youngest first.
    pub const ALL: [AgeBucket; 4] = [
        AgeBucket::Today,
        AgeBucket::Week,
        AgeBucket::Month,
        AgeBucket::Older,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AgeBucket::Today => "today",
            AgeBucket::Week => "week",
            AgeBucket::Month => "month",
            AgeBucket::Older => "older",
        }
    }

    pub fn parse(value: &str) -> Option<AgeBucket> {
        AgeBucket::ALL.into_iter().find(|b| b.as_str() == value)
    }
}

/// The age step, as SQL over `todos` at the server's `now`: from the cited message's time, else the todo's creation.
pub fn age_sql(now: f64) -> String {
    format!(
        "CASE
           WHEN COALESCE(todos.cited_ts, todos.created_ts) >= {day} THEN 'today'
           WHEN COALESCE(todos.cited_ts, todos.created_ts) >= {week} THEN 'week'
           WHEN COALESCE(todos.cited_ts, todos.created_ts) >= {month} THEN 'month'
           ELSE 'older'
         END",
        day = now - DAY_S,
        week = now - 7.0 * DAY_S,
        month = now - 30.0 * DAY_S,
    )
}

/// The panel's dot and Mark seen: never seen, or back on them (`ask`/`error` since they looked). A todo from a row older
/// than the field carries no `seen_ts` and counts as seen.
pub const UNSEEN: &str = "(seen_ts IS NULL
    OR ((state = 'ask' OR state = 'error') AND COALESCE(state_ts, created_ts) > seen_ts))";

/// Every todo, with what every read carries and what a page orders by: its band, whether it is unseen,
/// its level's rank, its channel (its source for a row written before the column) and the time its age counts from
/// (the message's, else its creation's). The `FROM`/`WHERE` a page, its total and its counts all read.
pub fn select_todo(now: f64) -> String {
    format!(
        "SELECT todos.id, todos.title, todos.text, todos.source, todos.state, todos.level,
                todos.postponed_until, todos.note, todos.recorded_by, todos.created_ts,
                COALESCE(todos.state_ts, todos.created_ts) AS state_ts, todos.seen_ts,
                COALESCE(todos.channel, todos.source) AS channel, todos.cited_ts,
                COALESCE(todos.cited_ts, todos.created_ts) AS age_ts,
                {band} AS band, {age} AS age_bucket, {UNSEEN} AS unseen, {rank} AS level_rank,
                {COMMITMENT} AS commitment, todos.due_ts,
                CASE WHEN todos.commitment > 0 THEN todos.due_ts END AS due_first
         FROM todos",
        band = band_sql(now),
        age = age_sql(now),
        rank = level_rank_sql("todos.level"),
    )
}

/// What a list request asks for beyond its page: the bands, sources, levels, states and ages it takes, and its words.
/// One dimension's values are any of them, the dimensions all at once.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    pub bands: Vec<Band>,
    pub ages: Vec<AgeBucket>,
    pub sources: Vec<String>,
    pub levels: Vec<String>,
    pub states: Vec<String>,
    /// Whom their commitment came from (`asked`, `made`), or none (`no`); every value or none takes every todo.
    pub commitment: Vec<String>,
    pub q: String,
}

/// A todo's commitment as the API names it, from `todos.commitment`: `asked` of the user (`1`), `made` by them (`2`), else
/// null.
pub const COMMITMENT: &str = "CASE todos.commitment WHEN 1 THEN 'asked' WHEN 2 THEN 'made' END";

/// The values a `commitment` parameter may name.
pub const COMMITMENT_VALUES: [&str; 3] = ["asked", "made", "no"];

/// The values of a `commitment=asked,made,no` parameter, checked.
pub fn commitment_values(asked: &[String]) -> Result<Vec<String>, Error> {
    asked
        .iter()
        .map(|one| {
            if COMMITMENT_VALUES.contains(&one.as_str()) {
                Ok(one.clone())
            } else {
                Err(Error::refused(format!(
                    "commitment {} is not one of {}",
                    vigie_core::json::repr(one),
                    COMMITMENT_VALUES.join(", ")
                )))
            }
        })
        .collect()
}

impl Filters {
    /// The bands, sources, levels and states it holds, each checked against what may be asked for.
    pub fn checked(self) -> Result<Filters, Error> {
        for level in &self.levels {
            vigie_core::levels::parse_level(level)?;
        }
        for state in &self.states {
            if !crate::store::TODO_STATES.contains(&state.as_str()) {
                return Err(Error::refused(format!(
                    "state {} is not one of {}",
                    vigie_core::json::repr(state),
                    crate::store::TODO_STATES.join(", ")
                )));
            }
        }
        Ok(self)
    }
}

/// What a page reads when the request names no `limit`: the panel shows one screenful, and the rest with the cursor.
pub const DEFAULT_PAGE: usize = 50;

/// The values a `band=needs,later` parameter names: split on commas, trimmed, empty parts dropped.
pub fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|one| !one.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The filters a request names, each list as [`split_list`] reads it, checked against what may be asked for.
pub fn filters(
    bands: &[String],
    ages: &[String],
    sources: &[String],
    levels: &[String],
    states: &[String],
    q: &str,
) -> Result<Filters, Error> {
    let mut wanted = Vec::with_capacity(bands.len());
    for band in bands {
        wanted.push(Band::parse(band).ok_or_else(|| {
            Error::refused(format!(
                "band {} is not one of needs, hand, later, closed",
                vigie_core::json::repr(band)
            ))
        })?);
    }
    let mut steps = Vec::with_capacity(ages.len());
    for age in ages {
        steps.push(AgeBucket::parse(age).ok_or_else(|| {
            Error::refused(format!(
                "age {} is not one of today, week, month, older",
                vigie_core::json::repr(age)
            ))
        })?);
    }
    Filters {
        commitment: Vec::new(),
        bands: wanted,
        ages: steps,
        sources: sources.to_vec(),
        levels: levels.to_vec(),
        states: states.to_vec(),
        q: q.to_owned(),
    }
    .checked()
}

/// One sort key: a column of the table, descending or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub key: SortKey,
    pub desc: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Level,
    State,
    Age,
    Source,
    Title,
}

impl SortKey {
    pub fn id(self) -> &'static str {
        match self {
            SortKey::Level => "level",
            SortKey::State => "state",
            SortKey::Age => "age",
            SortKey::Source => "source",
            SortKey::Title => "title",
        }
    }

    pub fn parse(value: &str) -> Option<SortKey> {
        [
            SortKey::Level,
            SortKey::State,
            SortKey::Age,
            SortKey::Source,
            SortKey::Title,
        ]
        .into_iter()
        .find(|k| k.id() == value)
    }
}

/// The order a request that names none is read in: the most pressing level first, then the oldest.
pub const DEFAULT_SORT: [Sort; 2] = [
    Sort {
        key: SortKey::Level,
        desc: false,
    },
    Sort {
        key: SortKey::Age,
        desc: true,
    },
];

/// The order a request asks for (`level,-age`): each key in turn, `-` for descending. Empty reads `default`.
pub fn parse_sort(asked: &str, default: &[Sort]) -> Result<Vec<Sort>, Error> {
    if asked.is_empty() {
        return Ok(default.to_vec());
    }
    asked
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let (desc, name) = match part.strip_prefix('-') {
                Some(name) => (true, name),
                None => (false, part),
            };
            SortKey::parse(name)
                .map(|key| Sort { key, desc })
                .ok_or_else(|| {
                    Error::refused(format!(
                        "sort {} is not one of level, state, age, source, title",
                        vigie_core::json::repr(part)
                    ))
                })
        })
        .collect()
}

/// The order on `t`: an open todo the user committed to with a deadline first, the soonest due first, then the keys asked
/// for, then `id` ascending so two rows never tie.
pub fn order_by(sort: &[Sort]) -> String {
    sort_keys(sort)
        .into_iter()
        .map(|(expr, desc)| format!("{expr} {}", if desc { "DESC" } else { "ASC" }))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The page's order as `(expression on t, descending)` pairs, none of them ever null: what [`order_by`] sorts by and
/// what a cursor ([`crate::cursor`]) records of a page's last row. A todo with no due commitment sorts after every due
/// one (`DUE_NEVER`).
pub fn sort_keys(sort: &[Sort]) -> Vec<(String, bool)> {
    let mut keys = vec![(
        format!("COALESCE(CASE WHEN band != 'closed' THEN due_first END, {DUE_NEVER})"),
        false,
    )];
    keys.extend(
        sort.iter()
            .map(|s| (expr(s.key).to_owned(), direction(s.key, s.desc) == "DESC")),
    );
    keys.push(("id".to_owned(), false));
    keys
}

/// The due key of a todo without a due commitment: later than any time.
const DUE_NEVER: &str = "1e308";

/// One key's column on `t`.
fn expr(key: SortKey) -> &'static str {
    match key {
        SortKey::Level => "level_rank",
        SortKey::State => "state",
        SortKey::Age => "age_ts",
        SortKey::Source => "channel",
        SortKey::Title => "title",
    }
}

/// The direction a key's `desc` asks for. `age` reads backwards: it is `now - age_ts` on the web, so ascending age is a
/// newer todo.
fn direction(key: SortKey, desc: bool) -> &'static str {
    match (key, desc) {
        (SortKey::Age, false) => "DESC",
        (_, false) | (SortKey::Age, true) => "ASC",
        (_, true) => "DESC",
    }
}

/// A reader's words as an FTS5 query: every token a quoted prefix, so `maint` finds `maintenance`, and a quote or a `*`
/// in the input stays text rather than syntax. `None` for words that tokenize to nothing (nothing to filter by).
pub fn match_expr(q: &str) -> Option<String> {
    let tokens: Vec<String> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| format!("\"{token}\"*"))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

/// Which dimension's own filter a count leaves out: a filter menu shows what each value would add.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dim {
    Band,
    Age,
    Source,
    Level,
    State,
    Commitment,
}

/// `?,?,?` for `n` values.
fn marks(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// The request's predicates, each ` AND …`, `skip` leaving one dimension out.
fn predicates(filters: &Filters, skip: Option<Dim>) -> (String, Vec<Value>) {
    let mut sql = String::new();
    let mut values: Vec<Value> = Vec::new();
    let text_list = |column: &str, items: &[String], values: &mut Vec<Value>, sql: &mut String| {
        if items.is_empty() {
            return;
        }
        let _ = write!(sql, " AND {column} IN ({})", marks(items.len()));
        values.extend(items.iter().map(|v| Value::Text(v.clone())));
    };
    if skip != Some(Dim::Band) && !filters.bands.is_empty() {
        let names: Vec<String> = filters
            .bands
            .iter()
            .map(|b| b.as_str().to_owned())
            .collect();
        text_list("band", &names, &mut values, &mut sql);
    }
    if skip != Some(Dim::Age) && !filters.ages.is_empty() {
        let names: Vec<String> = filters.ages.iter().map(|a| a.as_str().to_owned()).collect();
        text_list("age_bucket", &names, &mut values, &mut sql);
    }
    if skip != Some(Dim::Level) {
        text_list("level", &filters.levels, &mut values, &mut sql);
    }
    if skip != Some(Dim::State) {
        text_list("state", &filters.states, &mut values, &mut sql);
    }
    if skip != Some(Dim::Commitment) && !filters.commitment.is_empty() {
        let _ = write!(
            sql,
            " AND COALESCE({COMMITMENT}, 'no') IN ({})",
            marks(filters.commitment.len())
        );
        values.extend(filters.commitment.iter().map(|c| Value::Text(c.clone())));
    }
    if skip != Some(Dim::Source) && !filters.sources.is_empty() {
        // A todo's channels are the channels of the messages it cites; a todo that cites none takes its own channel.
        let list = marks(filters.sources.len());
        let _ = write!(
            sql,
            " AND ((EXISTS (SELECT 1 FROM todo_sources s WHERE s.todo_id=todos.id AND s.channel IN ({list})))
                    OR (NOT EXISTS (SELECT 1 FROM todo_sources s WHERE s.todo_id=todos.id)
                        AND COALESCE(todos.channel, todos.source) IN ({list})))"
        );
        for one in &filters.sources {
            values.push(Value::Text(one.clone()));
        }
        for one in &filters.sources {
            values.push(Value::Text(one.clone()));
        }
    }
    if let Some(expr) = match_expr(&filters.q) {
        sql.push_str(
            " AND EXISTS (SELECT 1 FROM todos_fts WHERE todos_fts.rowid = todos.rowid AND todos_fts MATCH ?)",
        );
        values.push(Value::Text(expr));
    }
    (sql, values)
}

/// The page's rows as a CTE body (`t`): the todos with the request's predicates, and `todos`' columns
/// under `t`'s names.
pub(crate) fn scoped(now: f64, filters: &Filters, skip: Option<Dim>) -> (String, Vec<Value>) {
    let (pred, values) = predicates(filters, skip);
    let sql = format!("{} WHERE 1=1{pred}", select_todo(now));
    (sql, values)
}

/// One page of the filter: `limit` rows after the first `offset` in the order asked; `None` reads every row
/// (`vigie todo list`), and `Some(0)` none (a request that only wants the total and the counts). Page `n` of `size`
/// rows is `offset = (n - 1) * size`: the Inbox jumps to any page; a row arriving between two reads may shift the next
/// page by one, which the Inbox's poll redraws.
pub fn page(
    db: &Db,
    filters: &Filters,
    sort: &[Sort],
    limit: Option<usize>,
    offset: usize,
    now: f64,
) -> Result<Vec<Todo>, Error> {
    let (inner, mut values) = scoped(now, filters, None);
    let Some(limit) = limit.map(|n| n.min(MAX_LIMIT)) else {
        let sql = format!(
            "WITH t AS ({inner}) SELECT * FROM t ORDER BY {}",
            order_by(sort)
        );
        return todos_of(db, select_rows(db, &sql, &values)?);
    };
    if limit == 0 {
        return Ok(Vec::new());
    }
    for n in [limit, offset] {
        values.push(Value::Integer(i64::try_from(n).unwrap_or(i64::MAX)));
    }
    let sql = format!(
        "WITH t AS ({inner}) SELECT * FROM t ORDER BY {} LIMIT ? OFFSET ?",
        order_by(sort)
    );
    todos_of(db, select_rows(db, &sql, &values)?)
}

/// The rows the filters match, every page.
pub fn total(db: &Db, filters: &Filters, now: f64) -> Result<i64, Error> {
    let (inner, values) = scoped(now, filters, None);
    Ok(db.conn().query_row(
        &format!("WITH t AS ({inner}) SELECT COUNT(*) FROM t"),
        params_from_iter(&values),
        |r| r.get(0),
    )?)
}

/// How many rows each value of one dimension would add, under every other filter: what a filter menu shows.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Counts {
    pub band: BTreeMap<String, i64>,
    pub age: BTreeMap<String, i64>,
    pub source: BTreeMap<String, i64>,
    pub level: BTreeMap<String, i64>,
    pub state: BTreeMap<String, i64>,
    /// Committed to: asked of the user (`asked`), made by them (`made`), and not (`no`).
    pub commitment: BTreeMap<String, i64>,
}

pub fn counts(db: &Db, filters: &Filters, now: f64) -> Result<Counts, Error> {
    let mut band = BTreeMap::new();
    for one in Band::ALL {
        band.insert(one.as_str().to_owned(), 0);
    }
    for (value, n) in group(db, now, filters, Dim::Band, "band")? {
        band.insert(value, n);
    }
    let mut age = BTreeMap::new();
    for one in AgeBucket::ALL {
        age.insert(one.as_str().to_owned(), 0);
    }
    for (value, n) in group(db, now, filters, Dim::Age, "age_bucket")? {
        age.insert(value, n);
    }
    let counts = Counts {
        band,
        age,
        source: source_counts(db, now, filters)?,
        level: group(db, now, filters, Dim::Level, "level")?
            .into_iter()
            .collect(),
        state: group(db, now, filters, Dim::State, "state")?
            .into_iter()
            .collect(),
        commitment: COMMITMENT_VALUES
            .into_iter()
            .map(|v| (v.to_owned(), 0))
            .chain(group(
                db,
                now,
                filters,
                Dim::Commitment,
                "COALESCE(commitment, 'no')",
            )?)
            .collect(),
    };
    Ok(counts)
}

/// One `GROUP BY` over the page's rows, the dimension's own filter left out.
fn group(
    db: &Db,
    now: f64,
    filters: &Filters,
    skip: Dim,
    column: &str,
) -> Result<Vec<(String, i64)>, Error> {
    let (inner, values) = scoped(now, filters, Some(skip));
    let sql = format!("WITH t AS ({inner}) SELECT {column}, COUNT(*) FROM t GROUP BY {column}");
    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(&values), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// A todo's channels, counted once each: the channels of the messages it cites, or its own channel when it cites none.
/// Every source Settings → Scout lists is there, at 0 when no todo comes from it, so the menu offers each scout.
fn source_counts(db: &Db, now: f64, filters: &Filters) -> Result<BTreeMap<String, i64>, Error> {
    let mut tally: BTreeMap<String, i64> = crate::sources::listed_sources(db)?
        .into_iter()
        .map(|s| (s.to_owned(), 0))
        .collect();
    let (inner, values) = scoped(now, filters, Some(Dim::Source));
    let sql = format!(
        "WITH t AS ({inner})
         SELECT ch, COUNT(DISTINCT id) FROM (
           SELECT t.id AS id, s.channel AS ch FROM t
             JOIN todo_sources s ON s.todo_id=t.id
           UNION ALL
           SELECT t.id, t.channel FROM t
             WHERE NOT EXISTS (SELECT 1 FROM todo_sources s
                                WHERE s.todo_id=t.id)
         ) GROUP BY ch"
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(&values), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    tally.extend(rows);
    Ok(tally)
}

/// The shell's badge and the group headers, unfiltered: every band's total, and the unseen todos in `needs`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Summary {
    pub bands: BTreeMap<String, i64>,
    pub unseen_needs: i64,
}

pub fn summary(db: &Db, now: f64) -> Result<Summary, Error> {
    let (inner, values) = scoped(now, &Filters::default(), None);
    let sql = format!(
        "WITH t AS ({inner}) SELECT band, COUNT(*), COALESCE(SUM(unseen), 0) FROM t GROUP BY band"
    );
    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(&values), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut summary = Summary::default();
    for one in Band::ALL {
        summary.bands.insert(one.as_str().to_owned(), 0);
    }
    for (band, n, unseen) in rows {
        if band == Band::Needs.as_str() {
            summary.unseen_needs = unseen;
        }
        summary.bands.insert(band, n);
    }
    Ok(summary)
}

/// One todo a filter matches, with what a bulk action needs to leave alone a todo it would not change.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Matched {
    pub id: String,
    pub state: String,
    pub postponed_until: Option<f64>,
    pub level: String,
}

/// Every todo one filter matches, on every page: what "select all matching" acts on.
pub fn matching(db: &Db, filters: &Filters, now: f64) -> Result<Vec<Matched>, Error> {
    let (inner, values) = scoped(now, filters, None);
    let sql =
        format!("WITH t AS ({inner}) SELECT id, state, postponed_until, level FROM t ORDER BY id");
    let mut stmt = db.conn().prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(&values), |r| {
            Ok(Matched {
                id: r.get(0)?,
                state: r.get(1)?,
                postponed_until: r.get(2)?,
                level: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}
