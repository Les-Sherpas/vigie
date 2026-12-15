//! A todo's title derived from its text, for a row stored with an empty one (a CLI older than
//! migration 26 writing to a migrated db): its first sentence, else its first clause, else cut on a word boundary, at
//! most 60 characters with `…` marking a cut. The SQL is migration 26's backfill, run on a temp table so the row
//! itself is not touched; migration 26 keeps its own copy, so changing this one never changes how an old db upgrades.

use std::collections::BTreeMap;

use vigie_core::Error;
use vigie_db::Db;

const DERIVE: &str = "
  UPDATE temp.derived_titles SET title = trim(replace(replace(replace(text, char(13), ' '), char(10), ' '), char(9), ' '));
  UPDATE temp.derived_titles SET title = replace(replace(replace(title, '    ', ' '), '  ', ' '), '  ', ' ');
  UPDATE temp.derived_titles SET title = substr(title, 1, instr(title, '. ') - 1) WHERE instr(title, '. ') > 0;
  UPDATE temp.derived_titles SET title = substr(title, 1, instr(title, '? ')) WHERE instr(title, '? ') > 0;
  UPDATE temp.derived_titles SET title = substr(title, 1, instr(title, '! ')) WHERE instr(title, '! ') > 0;
  UPDATE temp.derived_titles SET title = substr(title, 1, instr(title, char(59)) - 1)
    WHERE length(title) > 60 AND instr(title, char(59)) > 0;
  UPDATE temp.derived_titles SET title = substr(title, 1, instr(title, ', ') - 1)
    WHERE length(title) > 60 AND instr(title, ', ') BETWEEN 21 AND 61;
  UPDATE temp.derived_titles SET title = rtrim(title, '.') WHERE length(title) <= 60;
  UPDATE temp.derived_titles SET title = CASE
      WHEN instr(substr(title, 1, 60), ' ') > 0
        THEN rtrim(rtrim(substr(title, 1, 60), replace(substr(title, 1, 60), ' ', '')), ' ,:(-') || '…'
      ELSE substr(title, 1, 59) || '…' END
    WHERE length(title) > 60
";

/// Each row's derived title, by id; `rows` are `(id, text)`.
pub fn derived_titles(
    db: &Db,
    rows: &[(String, String)],
) -> Result<BTreeMap<String, String>, Error> {
    let conn = db.conn();
    conn.execute(
        "CREATE TEMP TABLE IF NOT EXISTS derived_titles (id TEXT PRIMARY KEY, text TEXT NOT NULL, title TEXT NOT NULL DEFAULT '')",
        [],
    )?;
    conn.execute("DELETE FROM temp.derived_titles", [])?;
    for (id, text) in rows {
        conn.execute(
            "INSERT INTO temp.derived_titles (id, text) VALUES (?, ?)",
            [id, text],
        )?;
    }
    for stmt in DERIVE.split(';') {
        if !stmt.trim().is_empty() {
            conn.execute(stmt, [])?;
        }
    }
    let mut stmt = conn.prepare("SELECT id, title FROM temp.derived_titles")?;
    let titles = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<BTreeMap<String, String>>>()?;
    Ok(titles)
}
