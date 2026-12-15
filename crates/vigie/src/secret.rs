//! `vigie secret set|delete|list` (spec §2.2): the host's sealed secrets, edited on the state dir's own `vigie.db`, no
//! daemon needed. The value comes on stdin (typed without echo from a terminal), never in argv; nothing printed or
//! refused names one.

use std::io::{Read as _, Write};

use serde_json::json;
use vigie_channels::secrets::store::place;
use vigie_channels::secrets::{Scope, SecretStore, parse_place};
use vigie_core::iso::iso;
use vigie_core::json::dumps;
use vigie_core::{Env, Error, StateDir, clock_from_env};
use vigie_db::Db;

/// What the command line asks of the secrets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// `set <scope>/<NAME>`: the value read from stdin.
    Set(String),
    /// `delete <scope>/<NAME>`
    Delete(String),
    List,
}

/// `vigie.db` of the state dir, which must exist: `vigie init` makes it, and a secret set before it would be sealed
/// into a db nobody opens.
fn open_db(env: &Env) -> Result<Db, Error> {
    let file = StateDir::resolve(env)?.db_file();
    if !file.exists() {
        return Err(Error::refused(format!(
            "{} is missing: run `vigie init` first",
            file.display()
        )));
    }
    Db::open(&file, env)
}

/// The value from a terminal, without echo: what is typed up to Enter (Ctrl-D too); Ctrl-C cancels. The terminal is
/// restored however the input ends, a failed read included.
fn prompt_hidden(label: &str) -> Result<String, Error> {
    use rustix::termios::{LocalModes, OptionalActions, SpecialCodeIndex, tcgetattr, tcsetattr};
    let stdin = std::io::stdin();
    let saved = tcgetattr(&stdin).map_err(Error::internal)?;
    let mut raw = saved.clone();
    raw.local_modes
        .remove(LocalModes::ECHO | LocalModes::ICANON | LocalModes::ISIG);
    raw.special_codes[SpecialCodeIndex::VMIN] = 1;
    raw.special_codes[SpecialCodeIndex::VTIME] = 0;
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(label.as_bytes());
    let _ = stderr.flush();
    tcsetattr(&stdin, OptionalActions::Now, &raw).map_err(Error::internal)?;
    let typed = edit_hidden(stdin.lock().bytes());
    let restored = tcsetattr(&stdin, OptionalActions::Now, &saved);
    let _ = stderr.write_all(b"\n");
    restored.map_err(Error::internal)?;
    typed
}

/// The raw terminal's bytes as the value typed: up to Enter or Ctrl-D; backspace drops one whole UTF-8 character;
/// Ctrl-C cancels; a failed read is the error; what is kept must be UTF-8.
fn edit_hidden(bytes: impl Iterator<Item = std::io::Result<u8>>) -> Result<String, Error> {
    let mut typed: Vec<u8> = Vec::new();
    for byte in bytes {
        match byte? {
            b'\r' | b'\n' | 0x04 => break,
            0x03 => return Err(Error::refused("cancelled")),
            0x7f | 0x08 => {
                // One character back: drop the UTF-8 continuation bytes with their leading byte.
                while typed.pop().is_some_and(|b| b & 0xC0 == 0x80) {}
            }
            other => typed.push(other),
        }
    }
    String::from_utf8(typed).map_err(|_| Error::refused("the value typed is not UTF-8"))
}

/// The value `set` stores: stdin whole, one trailing newline off; from a terminal, prompted without echo.
fn read_value(
    stdin: &mut dyn std::io::Read,
    is_terminal: bool,
    scope: Scope,
    name: &str,
) -> Result<String, Error> {
    if is_terminal {
        return prompt_hidden(&format!("value for {} (not echoed): ", place(scope, name)));
    }
    let mut bytes = Vec::new();
    stdin.read_to_end(&mut bytes)?;
    let text = String::from_utf8(bytes).map_err(|_| {
        Error::refused(format!(
            "{}: the value on stdin is not UTF-8",
            place(scope, name)
        ))
    })?;
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(&text);
    Ok(text.to_owned())
}

fn mask(hint: Option<&str>) -> String {
    hint.map_or_else(|| "••••••••".to_owned(), |hint| format!("••••{hint}"))
}

#[allow(
    clippy::as_conversions,
    clippy::cast_precision_loss,
    reason = "an epoch timestamp in seconds: far below 2^53"
)]
fn when(ts: i64) -> String {
    iso(Some(ts as f64)).unwrap_or_default()
}

/// Run one secrets command: its answer on `out`. `stdin` is where `set` reads the value, `is_terminal` whether that is
/// a terminal.
pub fn run(
    cmd: &Cmd,
    env: &Env,
    stdin: &mut dyn std::io::Read,
    is_terminal: bool,
    out: &mut dyn Write,
) -> Result<(), Error> {
    let clock = clock_from_env(env)?;
    match cmd {
        Cmd::Set(text) => {
            let (scope, name) = parse_place(text)?;
            let value = read_value(stdin, is_terminal, scope, name)?;
            let db = open_db(env)?;
            let store = SecretStore::new(&db, env);
            let outcome = store.put(scope, name, &value, clock.now())?;
            let hint = store.stored_one(scope, name)?.and_then(|row| row.hint);
            writeln!(
                out,
                "{}",
                dumps(&json!({
                    "hint": hint,
                    "name": name,
                    "result": outcome.name(),
                    "scope": scope.name(),
                }))
            )?;
        }
        Cmd::Delete(text) => {
            let (scope, name) = parse_place(text)?;
            let db = open_db(env)?;
            if !SecretStore::new(&db, env).remove(scope, name)? {
                return Err(Error::refused(format!("{} is not set", place(scope, name))));
            }
            writeln!(
                out,
                "{}",
                dumps(&json!({"name": name, "result": "deleted", "scope": scope.name()}))
            )?;
        }
        Cmd::List => {
            let db = open_db(env)?;
            let rows = SecretStore::new(&db, env).stored(None)?;
            if rows.is_empty() {
                writeln!(out, "no secret is set")?;
            }
            for scope in Scope::ALL {
                let mine: Vec<_> = rows.iter().filter(|row| row.scope == scope).collect();
                if mine.is_empty() {
                    continue;
                }
                writeln!(out, "{}", scope.name())?;
                for row in mine {
                    let read = row
                        .last_read_ts
                        .map_or_else(String::new, |ts| format!("  read {}", when(ts)));
                    writeln!(
                        out,
                        "  {}  {}  set {}  rotated {}{read}",
                        row.name,
                        mask(row.hint.as_deref()),
                        when(row.set_ts),
                        when(row.rotated_ts),
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use std::path::Path;

    use serde_json::Value;
    use vigie_channels::secrets::{Scope, SecretStore};
    use vigie_core::{Env, StateDir};
    use vigie_db::Db;

    use super::{Cmd, edit_hidden, run};

    const LONG: &str = "sk-live-0123456789-abcdef";

    /// An env whose state dir holds an initialised `vigie.db` and whose config names a fresh age key.
    fn world(root: &Path, with_db: bool) -> Env {
        #[expect(
            deprecated,
            reason = "the code under test opens X25519 identities only, so test keys are X25519"
        )]
        let identity = age::x25519::Identity::generate();
        let (state, config) = (root.join("state"), root.join("config"));
        std::fs::create_dir_all(&state).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        let key_file = root.join("keys.txt");
        std::fs::write(
            &key_file,
            format!(
                "{}\n",
                age::secrecy::ExposeSecret::expose_secret(&identity.to_string())
            ),
        )
        .unwrap();
        std::fs::write(
            config.join("vigie.json"),
            serde_json::json!({"age": {"recipient": identity.to_public().to_string(), "identity": key_file}})
                .to_string(),
        )
        .unwrap();
        let env = Env::empty()
            .with("HOME", root.join("home").to_string_lossy())
            .with("VIGIE_UNDER_TEST", "1")
            .with("VIGIE_NOW", "1800000000")
            .with("VIGIE_STATE_DIR", state.to_string_lossy())
            .with("VIGIE_CONFIG_DIR", config.to_string_lossy());
        if with_db {
            Db::open(&StateDir::at(&state).db_file(), &env).unwrap();
        }
        env
    }

    fn run_text(cmd: &Cmd, env: &Env, stdin: &[u8]) -> Result<String, vigie_core::Error> {
        let mut out = Vec::new();
        run(cmd, env, &mut &stdin[..], false, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    fn set(place: &str) -> Cmd {
        Cmd::Set(place.to_owned())
    }

    #[test]
    fn set_seals_the_value_without_its_final_newline_and_prints_name_scope_and_hint_only() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), true);
        let printed = run_text(
            &set("perso/API_KEY"),
            &env,
            format!("{LONG}\r\n").as_bytes(),
        )
        .unwrap();
        assert!(!printed.contains(LONG), "{printed}");
        let printed: Value = serde_json::from_str(&printed).unwrap();
        assert_eq!(
            printed,
            serde_json::json!({"hint": "cdef", "name": "API_KEY", "result": "set", "scope": "perso"})
        );
        let db = Db::open(&StateDir::resolve(&env).unwrap().db_file(), &env).unwrap();
        let store = SecretStore::new(&db, &env);
        let row = store.stored_one(Scope::Perso, "API_KEY").unwrap().unwrap();
        assert_eq!(store.open(&row).unwrap(), LONG);
    }

    #[test]
    fn setting_the_same_value_again_is_unchanged_and_a_new_one_is_rotated() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), true);
        let result = |value: &str| {
            let printed = run_text(&set("work/TOKEN"), &env, value.as_bytes()).unwrap();
            serde_json::from_str::<Value>(&printed).unwrap()["result"].clone()
        };
        assert_eq!(result("first"), "set");
        assert_eq!(result("first\n"), "unchanged");
        assert_eq!(result("second"), "rotated");
    }

    #[test]
    fn set_refuses_a_bad_place_an_empty_value_or_a_value_that_is_not_utf8() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), true);
        let bad_place = run_text(&set("home/KEY"), &env, b"v").unwrap_err();
        assert!(
            bad_place.message().contains("<scope>/<NAME>"),
            "{}",
            bad_place.message()
        );
        let bad_name = run_text(&set("perso/lower"), &env, b"v").unwrap_err();
        assert!(
            bad_name.message().contains("A-Z, 0-9 and _"),
            "{}",
            bad_name.message()
        );
        let empty = run_text(&set("perso/KEY"), &env, b"\n").unwrap_err();
        assert_eq!(empty.message(), "the value is empty");
        let binary = run_text(&set("perso/KEY"), &env, &[0xff, 0xfe]).unwrap_err();
        assert_eq!(
            binary.message(),
            "perso/KEY: the value on stdin is not UTF-8"
        );
    }

    #[test]
    fn a_secret_before_vigie_init_is_refused_naming_the_missing_db() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), false);
        for cmd in [
            set("perso/KEY"),
            Cmd::Delete("perso/KEY".to_owned()),
            Cmd::List,
        ] {
            let err = run_text(&cmd, &env, b"v").unwrap_err();
            assert!(
                err.message()
                    .ends_with("vigie.db is missing: run `vigie init` first"),
                "{}",
                err.message()
            );
        }
    }

    #[test]
    fn delete_removes_the_secret_and_a_second_delete_says_it_is_not_set() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), true);
        run_text(&set("work/OLD"), &env, b"v").unwrap();
        let gone = run_text(&Cmd::Delete("work/OLD".to_owned()), &env, b"").unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&gone).unwrap(),
            serde_json::json!({"name": "OLD", "result": "deleted", "scope": "work"})
        );
        let again = run_text(&Cmd::Delete("work/OLD".to_owned()), &env, b"").unwrap_err();
        assert_eq!(again.message(), "work/OLD is not set");
    }

    #[test]
    fn list_groups_by_scope_masks_values_and_shows_the_hint_of_a_long_one() {
        let root = tempfile::tempdir().unwrap();
        let env = world(root.path(), true);
        assert_eq!(
            run_text(&Cmd::List, &env, b"").unwrap(),
            "no secret is set\n"
        );
        run_text(&set("work/SHORT"), &env, b"abc").unwrap();
        run_text(&set("perso/LONG"), &env, LONG.as_bytes()).unwrap();
        let listed = run_text(&Cmd::List, &env, b"").unwrap();
        let lines: Vec<&str> = listed.lines().collect();
        assert_eq!(lines.len(), 4, "{listed}");
        assert_eq!(lines[0], "perso");
        assert!(
            lines[1].starts_with(
                "  LONG  \u{2022}\u{2022}\u{2022}\u{2022}cdef  set 2027-01-15T08:00:00"
            ),
            "{}",
            lines[1]
        );
        assert!(
            lines[1].contains("  rotated 2027-01-15T08:00:00"),
            "{}",
            lines[1]
        );
        assert!(!lines[1].contains("read"), "{}", lines[1]);
        assert_eq!(lines[2], "work");
        assert!(
            lines[3].starts_with(
                "  SHORT  \u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}  set "
            ),
            "{}",
            lines[3]
        );
        assert!(!listed.contains(LONG));
    }

    fn typed(bytes: &[u8]) -> Result<String, vigie_core::Error> {
        edit_hidden(bytes.iter().map(|b| Ok(*b)))
    }

    #[test]
    fn a_typed_value_ends_at_enter_and_backspace_takes_a_whole_character() {
        assert_eq!(typed(b"abc\r").unwrap(), "abc");
        assert_eq!(typed(b"abc\x04ignored").unwrap(), "abc");
        assert_eq!(typed("ab\u{e9}\x7f\x08c\n".as_bytes()).unwrap(), "ac");
        assert_eq!(typed("a\u{9375}\x7f".as_bytes()).unwrap(), "a");
        assert!(
            typed(b"ab\x03")
                .unwrap_err()
                .message()
                .contains("cancelled")
        );
        assert!(typed(&[0xff, 0xfe, b'\n']).is_err());
    }
}
