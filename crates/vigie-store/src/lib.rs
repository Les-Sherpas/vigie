//! The to-do store: to-dos, journal and undo, sources, ticket links, FTS search, bands and facets, scan findings, dedupe, commitments, follow-up rows (spec §1.1).
//! One module per file, over `vigie.db` (no `workspace` column: one inbox).
//!
//! Every write of a to-do, source, link or follow-up bumps [`generation`] inside its own transaction (spec
//! §3.3). A function that writes is therefore never called from inside a caller's `Db::tx`.

pub mod chat;
pub mod cursor;
pub mod dedupe;
pub mod finding;
pub mod followups;
pub mod generation;
pub mod links;
pub mod outbox;
pub mod prompts;
pub mod query;
pub mod reset;
pub mod sources;
pub mod store;
pub mod stored;
pub mod title;
