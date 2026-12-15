//! The user's criticity scale, shared by todos and subjects (tickets): most urgent first, `NONE` the
//! floor.

use crate::Error;
use crate::json::{js_trim, repr};

/// The five names, most urgent first.
pub const LEVELS: [&str; 5] = ["CRITICAL", "HIGH", "MEDIUM", "LOW", "NONE"];

/// One level of the scale; ordered as `LEVELS` (`Critical` least).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Critical,
    High,
    Medium,
    Low,
    None,
}

impl Level {
    /// The name as stored and printed (`"HIGH"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Critical => "CRITICAL",
            Level::High => "HIGH",
            Level::Medium => "MEDIUM",
            Level::Low => "LOW",
            Level::None => "NONE",
        }
    }

    /// The scale's numeric rank (`LEVEL_RANK`), for sorting: `Critical` 0 … `None` 4.
    pub fn rank(self) -> u8 {
        match self {
            Level::Critical => 0,
            Level::High => 1,
            Level::Medium => 2,
            Level::Low => 3,
            Level::None => 4,
        }
    }

    fn from_name(name: &str) -> Option<Level> {
        match name {
            "CRITICAL" => Some(Level::Critical),
            "HIGH" => Some(Level::High),
            "MEDIUM" => Some(Level::Medium),
            "LOW" => Some(Level::Low),
            "NONE" => Some(Level::None),
            _ => None,
        }
    }
}

/// SQL order: CRITICAL first, NONE last; a caller adds its own tiebreak after this.
pub fn level_rank_sql(column: &str) -> String {
    format!(
        "CASE {column} WHEN 'CRITICAL' THEN 0 WHEN 'HIGH' THEN 1 WHEN 'MEDIUM' THEN 2 WHEN 'LOW' THEN 3 ELSE 4 END"
    )
}

/// A level argument, refused with the five names when it is anything else.
pub fn parse_level(value: &str) -> Result<Level, Error> {
    Level::from_name(&js_trim(value).to_uppercase()).ok_or_else(|| {
        Error::refused(format!(
            "--level {} is not one of {}",
            repr(value),
            LEVELS.join(", ")
        ))
    })
}

/// The plan's `levels` cases (no TS test file covers `levels.ts` directly).
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::{LEVELS, Level, level_rank_sql, parse_level};
    use crate::Error;

    #[test]
    fn parses_trimmed_any_case_and_refuses_the_rest() {
        assert_eq!(parse_level(" high "), Ok(Level::High));
        assert_eq!(parse_level("none"), Ok(Level::None));
        assert_eq!(
            parse_level("urgent"),
            Err(Error::refused(
                "--level 'urgent' is not one of CRITICAL, HIGH, MEDIUM, LOW, NONE"
            ))
        );
    }

    #[test]
    fn ranks_follow_the_scale() {
        for (i, name) in LEVELS.iter().enumerate() {
            let level = parse_level(name).unwrap();
            assert_eq!(level.as_str(), *name);
            assert_eq!(usize::from(level.rank()), i);
        }
        assert!(Level::Critical < Level::None);
        assert_eq!(
            level_rank_sql("t.level"),
            "CASE t.level WHEN 'CRITICAL' THEN 0 WHEN 'HIGH' THEN 1 WHEN 'MEDIUM' THEN 2 WHEN 'LOW' THEN 3 ELSE 4 END"
        );
    }
}
