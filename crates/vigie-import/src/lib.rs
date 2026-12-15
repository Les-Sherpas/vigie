//! The import from a host snapshot, and the dry-run report (spec §6).
//!
//! `POST /v1/import` streams a bundle (a tar, see [`bundle`]) to [`prepare`], which unpacks it and checks its schema
//! shape and the workspaces in it; [`Prepared::dry_run`] imports into a temporary database and checks counts,
//! integrity and the 12 Inbox reads against the snapshot's own ([`reads`]); [`Prepared::import`] does it on `vigie.db`
//! in one transaction. What is printed or answered is counts and table names only ([`report`]).

pub mod bundle;
pub mod checks;
pub mod files;
pub mod reads;
pub mod report;
pub mod run;
pub mod shape;
pub mod source;
pub mod tables;

pub use files::Target;
pub use report::{ImportError, Report};
pub use run::{Prepared, config_only, dry_run, import, prepare};
