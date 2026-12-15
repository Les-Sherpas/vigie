//! The leaves' bodies: `todo` (and its follow-up verbs), `scout`, `notify` and `notify-sync`.
//!
//! A handler takes its [`Ctx`](super::Ctx) by value: `Handler` boxes the future it returns, which cannot borrow it.
#![allow(clippy::needless_pass_by_value)]

pub mod followups;
pub mod notify;
pub mod scout;
pub mod todo;
