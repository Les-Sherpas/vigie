//! ntfy pushes, the verdict collector and the daily sealed backup: [`ntfy`] publishes (and is the scan's
//! end push), [`sync`] folds the 👍/👎 answers into the notification log, [`backup`] writes `vigie-<date>.tar.age`.
//! [`sync::NotifySync`] and [`backup::VigieBackup`] are the scheduler's `notify.sync` and `vigie.backup` actions.

pub mod backup;
pub mod ntfy;
pub mod sync;
