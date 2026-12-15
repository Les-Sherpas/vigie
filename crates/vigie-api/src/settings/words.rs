//! The words Vigie's rows speak in: the vocabulary terms the texts use (`vocab.<term>` settings, `one` or
//! `one|many`), each with its default.

use vigie_core::Error;
use vigie_db::Db;
use vigie_store::stored::stored_text;

/// One term: what one of it is called, and what several are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Term {
    pub one: String,
    pub many: String,
}

impl Term {
    /// `one` or `one|many`; a bare word's plural is the word and an `s`.
    pub fn parse(text: &str) -> Term {
        let mut parts = text.split('|').map(str::trim);
        let one = parts.next().unwrap_or("").to_owned();
        let many = parts
            .next()
            .filter(|m| !m.is_empty())
            .map_or_else(|| format!("{one}s"), str::to_owned);
        Term { one, many }
    }
}

/// The terms the rows' texts use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Words {
    pub scout: Term,
    pub scan: Term,
    pub todo: Term,
    pub main_session: Term,
}

fn upper_first(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// `word` with its indefinite article: `a todo`, `an issue`.
fn with_article(one: &str) -> String {
    let vowel = one
        .chars()
        .next()
        .is_some_and(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u'));
    format!("{} {one}", if vowel { "an" } else { "a" })
}

impl Default for Words {
    fn default() -> Words {
        Words {
            scout: Term::parse("scout"),
            scan: Term::parse("scan"),
            todo: Term::parse("todo"),
            main_session: Term::parse("main session|main sessions"),
        }
    }
}

impl Words {
    /// The stored terms over the defaults.
    pub fn read(db: &Db) -> Result<Words, Error> {
        let term = |id: &str, default: &str| -> Result<Term, Error> {
            Ok(Term::parse(&stored_text(
                db,
                &format!("vocab.{id}"),
                default,
            )?))
        };
        Ok(Words {
            scout: term("scout", "scout")?,
            scan: term("scan", "scan")?,
            todo: term("todo", "todo")?,
            main_session: term("main-session", "main session|main sessions")?,
        })
    }

    pub fn scout_sentence(&self) -> String {
        upper_first(&self.scout.one)
    }

    pub fn a_todo(&self) -> String {
        with_article(&self.todo.one)
    }
}
