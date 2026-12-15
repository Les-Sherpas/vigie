//! The environment, as a value.
//!
//! Edition 2024 makes `std::env::set_var` unsafe, and the workspace forbids `unsafe`: nothing may change the process
//! environment, so nothing reads it either but
//! [`Env::process`]. Every function that needs a variable takes an `&Env`; a test builds its own instead of editing
//! the process's.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// A snapshot of environment variables.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Env {
    vars: BTreeMap<String, String>,
}

impl Env {
    /// The process's environment, read once: variables whose name or value is not UTF-8 are left out.
    pub fn process() -> Env {
        std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .collect()
    }

    /// No variable at all.
    pub fn empty() -> Env {
        Env::default()
    }

    /// This environment with `name` set to `value`.
    #[must_use]
    pub fn with(mut self, name: &str, value: impl Into<String>) -> Env {
        self.vars.insert(name.to_owned(), value.into());
        self
    }

    /// This environment without `name`.
    #[must_use]
    pub fn without(mut self, name: &str) -> Env {
        self.vars.remove(name);
        self
    }

    /// One variable; unset and empty are both absent, as Python's `environ.get(x) or …`.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.raw(name).filter(|value| !value.is_empty())
    }

    /// One variable as set, empty included.
    pub fn raw(&self, name: &str) -> Option<&str> {
        self.vars.get(name).map(String::as_str)
    }

    /// Every variable, sorted by name: what a spawned command inherits.
    pub fn vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
    }

    /// `$HOME`, else the platform's home directory, else `/`.
    pub fn home(&self) -> PathBuf {
        self.get("HOME")
            .map(PathBuf::from)
            .or_else(std::env::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"))
    }

    /// Node's `os.tmpdir()`: `$TMPDIR`, `$TMP` or `$TEMP`, a trailing `/` dropped, else `/tmp`.
    pub fn tmpdir(&self) -> PathBuf {
        let dir = ["TMPDIR", "TMP", "TEMP"]
            .into_iter()
            .find_map(|name| self.get(name))
            .unwrap_or("/tmp");
        let trimmed = if dir.len() > 1 {
            dir.strip_suffix('/').unwrap_or(dir)
        } else {
            dir
        };
        PathBuf::from(trimmed)
    }
}

impl<K: Into<String>, V: Into<String>> FromIterator<(K, V)> for Env {
    fn from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Env {
        Env {
            vars: iter
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Env;
    use std::path::PathBuf;

    #[test]
    fn unset_and_empty_are_both_absent() {
        let env = Env::empty().with("SET", "x").with("EMPTY", "");
        assert_eq!(env.get("SET"), Some("x"));
        assert_eq!(env.get("EMPTY"), None);
        assert_eq!(env.raw("EMPTY"), Some(""));
        assert_eq!(env.get("UNSET"), None);
    }

    #[test]
    fn with_and_without_build_a_new_world() {
        let env: Env = [("A", "1"), ("B", "2")].into_iter().collect();
        let env = env.with("C", "3").without("A");
        assert_eq!(env.vars().collect::<Vec<_>>(), vec![("B", "2"), ("C", "3")]);
    }

    #[test]
    fn home_is_home() {
        assert_eq!(Env::empty().with("HOME", "/h").home(), PathBuf::from("/h"));
    }

    #[test]
    fn tmpdir_is_nodes() {
        assert_eq!(Env::empty().tmpdir(), PathBuf::from("/tmp"));
        assert_eq!(
            Env::empty().with("TMPDIR", "/var/x/").tmpdir(),
            PathBuf::from("/var/x")
        );
        assert_eq!(
            Env::empty().with("TMPDIR", "").with("TEMP", "/t").tmpdir(),
            PathBuf::from("/t")
        );
        assert_eq!(
            Env::empty().with("TMPDIR", "/").tmpdir(),
            PathBuf::from("/")
        );
    }
}
