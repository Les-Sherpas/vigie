//! A scan's finding is a to-do at once, with no review in between. [`claim_id`] refuses a finding that repeats an open
//! to-do and names the id its to-do will carry; the scan writes the finding's follow-ups under that id, then
//! [`add_finding_todo`](crate::store::add_finding_todo) writes the to-do, which reads them to start a commitment the user
//! made themselves in progress.

use vigie_core::Error;
use vigie_db::Db;
use vigie_db::ids::next_id;

use crate::dedupe::duplicate_of;
use crate::links::CLOSED;
use crate::store::{check_title, list_todos};

/// What the dedupe reads of a finding before it is recorded.
#[derive(Clone, Copy, Debug)]
pub struct NewFinding<'a> {
    pub title: &'a str,
    /// The message it cites, as the scan writes it: `<channel>:<id> (<permalink or chat>)`.
    pub source: &'a str,
    /// The to-dos this scan just recorded from the same message: one message may carry several findings, so sharing
    /// their source is no duplicate (sharing a title still is).
    pub siblings: &'a [String],
}

/// The id the finding's to-do will carry, taken from the id sequence; refused (`already known: …`) when an open to-do
/// has its source or its title, and when its title is no title a to-do may carry.
pub fn claim_id(db: &Db, finding: &NewFinding<'_>, now: f64) -> Result<String, Error> {
    let title = check_title(finding.title)?;
    db.tx(|_| -> Result<String, Error> {
        let open: Vec<_> = list_todos(db, true, now)?
            .into_iter()
            .filter(|t| !CLOSED.contains(&t.state.as_str()))
            .collect();
        if let Some(dup) = duplicate_of(&title, finding.source, &open, finding.siblings) {
            return Err(Error::refused(format!(
                "already known: todo {} has the same {}; not recorded",
                dup.id, dup.by
            )));
        }
        next_id(db)
    })
}
