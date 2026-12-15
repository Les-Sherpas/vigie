//! The 12 Inbox reads of the dry run (spec §6.2): each is run on the import with the snapshot's own `now` and must give
//! what `expected.json` holds, which the host's query code read on the same snapshot. A read is its `total`, its
//! `counts`, its `summary` and the ordered ids of its page (50 rows, the default page).
//!
//! 1. `default`: no filter, the default order;
//! 2. `band-needs`, `band-hand`, `band-later`, `band-closed`: each of the four bands;
//! 3. `sort-title`: `sort=title`;
//! 4. `q-1`, `q-2`, `q-3`: `q=` one word each, taken from the snapshot's titles (never printed), and `q-all`: the
//!    three together (`expected.json` carries the words in `query.q`);
//! 5. `commitment-made`: `commitment=made`;
//! 6. `source-slack`: `source=slack`.

use serde_json::{Value, json};
use vigie_core::Error;
use vigie_db::Db;
use vigie_store::query::{
    self, Band, DEFAULT_PAGE, DEFAULT_SORT, Filters, Sort, parse_sort, split_list,
};

use crate::bundle::ExpectedRead;
use crate::report::ReadResult;

/// The twelve reads, in the order a report lists them.
pub const NAMES: [&str; 12] = [
    "default",
    "band-needs",
    "band-hand",
    "band-later",
    "band-closed",
    "sort-title",
    "q-1",
    "q-2",
    "q-3",
    "q-all",
    "commitment-made",
    "source-slack",
];

/// Whether a read searches words that `expected.json` carries.
pub fn takes_words(name: &str) -> bool {
    name.starts_with("q-")
}

/// A read's filters and order, from its name (and its words, for the `q-*` ones).
fn definition(name: &str, words: Option<&str>) -> Result<(Filters, Vec<Sort>), Error> {
    let mut filters = Filters::default();
    let mut sort = DEFAULT_SORT.to_vec();
    match name {
        "default" => {}
        "sort-title" => sort = parse_sort("title", &DEFAULT_SORT)?,
        "commitment-made" => filters.commitment = query::commitment_values(&split_list("made"))?,
        "source-slack" => filters.sources = vec!["slack".to_owned()],
        other => {
            if let Some(band) = other.strip_prefix("band-").and_then(Band::parse) {
                filters.bands = vec![band];
            } else if takes_words(other) {
                words.unwrap_or_default().clone_into(&mut filters.q);
            } else {
                return Err(Error::internal(format!("no read named {other}")));
            }
        }
    }
    Ok((filters, sort))
}

/// One read on `db` at `now`: `{total, counts, summary, ids}`.
pub fn read(db: &Db, name: &str, words: Option<&str>, now: f64) -> Result<Value, Error> {
    let (filters, sort) = definition(name, words)?;
    let ids: Vec<String> = query::page(db, &filters, &sort, Some(DEFAULT_PAGE), 0, now)?
        .into_iter()
        .map(|todo| todo.id)
        .collect();
    Ok(json!({
        "total": query::total(db, &filters, now)?,
        "counts": serde_json::to_value(query::counts(db, &filters, now)?).map_err(Error::internal)?,
        "summary": serde_json::to_value(query::summary(db, now)?).map_err(Error::internal)?,
        "ids": ids,
    }))
}

/// Every read on `db`, each against what the host's code read: which differ, and in what.
pub fn compare(db: &Db, expected: &[ExpectedRead], now: f64) -> Result<Vec<ReadResult>, Error> {
    let mut out = Vec::with_capacity(NAMES.len());
    for name in NAMES {
        let Some(want) = expected.iter().find(|read| read.name == name) else {
            return Err(Error::internal(format!("expected.json lacks read {name}")));
        };
        let got = read(db, name, want.q.as_deref(), now)?;
        let differs: Vec<String> = [
            ("total", &want.total),
            ("counts", &want.counts),
            ("summary", &want.summary),
            ("ids", &want.ids),
        ]
        .into_iter()
        .filter(|(field, wanted)| got.get(*field) != Some(*wanted))
        .map(|(field, _)| field.to_owned())
        .collect();
        out.push(ReadResult {
            read: name.to_owned(),
            ok: differs.is_empty(),
            differs,
        });
    }
    Ok(out)
}
