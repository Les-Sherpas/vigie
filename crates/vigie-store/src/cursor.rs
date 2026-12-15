//! Keyset pagination of the todo list: a page read after a cursor starts right after the row the cursor names, in the
//! page's order, so a row added, removed or moved meanwhile never makes a row appear twice or be skipped among the rows
//! whose sort keys did not change. The cursor is opaque to a reader: hex of `{"v":1,"sort","filters","keys"}`, where
//! `keys` are the last row's sort keys ([`sort_keys`]), `id` last. It is bound to the sort and the filters it was read
//! with: another sort or another filter refuses it.

use std::fmt::Write as _;

use rusqlite::types::Value;
use serde_json::{Value as Json, json};
use vigie_core::Error;
use vigie_core::digest::{hex, sha256_hex, unhex};
use vigie_db::Db;

use crate::query::{Filters, MAX_LIMIT, Sort, order_by, scoped, sort_keys};
use crate::store::{Todo, select_rows, todos_of};

/// The cursor format's version.
const VERSION: i64 = 1;

/// The canonical text of a sort: `level,-age`.
pub fn sort_text(sort: &[Sort]) -> String {
    sort.iter()
        .map(|s| format!("{}{}", if s.desc { "-" } else { "" }, s.key.id()))
        .collect::<Vec<_>>()
        .join(",")
}

/// A fingerprint of the filters a cursor was read with: every dimension's values sorted, the words as given.
pub fn filters_fingerprint(filters: &Filters) -> String {
    let sorted = |mut values: Vec<String>| {
        values.sort();
        values.join(",")
    };
    let text = format!(
        "band={};age={};source={};level={};state={};commitment={};q={}",
        sorted(
            filters
                .bands
                .iter()
                .map(|b| b.as_str().to_owned())
                .collect()
        ),
        sorted(filters.ages.iter().map(|a| a.as_str().to_owned()).collect()),
        sorted(filters.sources.clone()),
        sorted(filters.levels.clone()),
        sorted(filters.states.clone()),
        sorted(filters.commitment.clone()),
        filters.q,
    );
    sha256_hex(text.as_bytes())
        .get(..16)
        .unwrap_or_default()
        .to_owned()
}

fn refused(why: &str) -> Error {
    Error::refused(format!(
        "cursor: {why}; read the first page again without a cursor"
    ))
}

/// The keys a cursor carries, checked against the request's sort and filters.
pub fn decode(cursor: &str, sort: &[Sort], filters: &Filters) -> Result<Vec<Value>, Error> {
    let bytes = unhex(cursor).ok_or_else(|| refused("not a cursor this API gave"))?;
    let body: Json =
        serde_json::from_slice(&bytes).map_err(|_| refused("not a cursor this API gave"))?;
    if body.get("v").and_then(Json::as_i64) != Some(VERSION) {
        return Err(refused("not a cursor this API gave"));
    }
    if body.get("sort").and_then(Json::as_str) != Some(sort_text(sort).as_str()) {
        return Err(refused("it was read with another sort"));
    }
    if body.get("filters").and_then(Json::as_str) != Some(filters_fingerprint(filters).as_str()) {
        return Err(refused("it was read with other filters"));
    }
    let keys = body
        .get("keys")
        .and_then(Json::as_array)
        .ok_or_else(|| refused("not a cursor this API gave"))?;
    if keys.len() != sort_keys(sort).len() {
        return Err(refused("not a cursor this API gave"));
    }
    keys.iter()
        .map(|key| match key {
            Json::String(text) => Ok(Value::Text(text.clone())),
            Json::Number(n) if n.is_i64() => Ok(Value::Integer(n.as_i64().unwrap_or_default())),
            Json::Number(n) => Ok(Value::Real(n.as_f64().unwrap_or_default())),
            _ => Err(refused("not a cursor this API gave")),
        })
        .collect()
}

/// The cursor that reads on after row `id`: its sort keys, read now.
pub fn encode(
    db: &Db,
    sort: &[Sort],
    filters: &Filters,
    id: &str,
    now: f64,
) -> Result<String, Error> {
    let keys = sort_keys(sort);
    let (inner, _) = scoped(now, &Filters::default(), None);
    let sql = format!(
        "WITH t AS ({inner}) SELECT {} FROM t WHERE id = ?",
        keys.iter()
            .map(|(expr, _)| expr.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    );
    let values: Vec<Json> = db.conn().query_row(&sql, [id], |row| {
        (0..keys.len())
            .map(|i| {
                Ok(match row.get::<_, Value>(i)? {
                    Value::Integer(n) => json!(n),
                    Value::Real(x) => json!(x),
                    Value::Text(text) => json!(text),
                    Value::Null | Value::Blob(_) => Json::Null,
                })
            })
            .collect()
    })?;
    let body = json!({
        "v": VERSION,
        "sort": sort_text(sort),
        "filters": filters_fingerprint(filters),
        "keys": values,
    });
    Ok(hex(body.to_string().as_bytes()))
}

/// `(k1, k2, …) > (v1, v2, …)` in the page's order, each key's own direction: the rows after the cursor's row.
fn after(keys: &[(String, bool)], values: &[Value]) -> (String, Vec<Value>) {
    let mut sql = String::from("(");
    let mut params = Vec::new();
    for (i, (expr, desc)) in keys.iter().enumerate() {
        if i > 0 {
            sql.push_str(" OR ");
        }
        sql.push('(');
        for (equal, _) in keys.iter().take(i) {
            let _ = write!(sql, "{equal} = ? AND ");
        }
        params.extend(values.iter().take(i).cloned());
        let _ = write!(sql, "{expr} {} ?", if *desc { "<" } else { ">" });
        params.extend(values.get(i).cloned());
        sql.push(')');
    }
    sql.push(')');
    (sql, params)
}

/// A keyset page: at most `limit` rows after the cursor's row (from the first row when `keys` is none), and whether
/// more rows follow.
pub fn page_after(
    db: &Db,
    filters: &Filters,
    sort: &[Sort],
    keys: Option<&[Value]>,
    limit: usize,
    now: f64,
) -> Result<(Vec<Todo>, bool), Error> {
    let limit = limit.min(MAX_LIMIT);
    let (inner, mut values) = scoped(now, filters, None);
    let condition = match keys {
        Some(keys) => {
            let (sql, params) = after(&sort_keys(sort), keys);
            values.extend(params);
            format!(" WHERE {sql}")
        }
        None => String::new(),
    };
    values.push(Value::Integer(
        i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX),
    ));
    let sql = format!(
        "WITH t AS ({inner}) SELECT * FROM t{condition} ORDER BY {} LIMIT ?",
        order_by(sort)
    );
    let mut rows = select_rows(db, &sql, &values)?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    Ok((todos_of(db, rows)?, more))
}
