//! `vigie init --service` (spec §2.5): the unit that keeps `vigied` running, a launchd agent on macOS and a systemd
//! user unit elsewhere. [`render`] is the whole content of either file, a pure function of the `vigied` path, the logs
//! dir and the variables it carries; [`install`] writes it at [`Flavor::path`] and nothing else, replacing a file only
//! when its content differs. Neither runs `launchctl` or `systemctl`: [`run`] prints the command that loads the unit.

use std::fmt::Write as _;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use vigie_core::state::{CONFIG_TAIL, live_state_dir};
use vigie_core::{ConfigDir, Env, Error, StateDir};

/// The launchd label, which names the plist. It keeps the repository's first owner: an installed agent under a renamed
/// label would keep running beside the new one, and Overlord's upgrade kickstarts the job by this label.
pub const LABEL: &str = "com.spare-cycles.vigied";

/// What launchd's `PATH` lacks: the Homebrew prefixes, where the `sops` of an `!sops -d …` header (spec §2.2) lives.
const LAUNCHD_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// Which service manager the unit is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flavor {
    Launchd,
    Systemd,
}

impl Flavor {
    /// The manager of the host: launchd on macOS, systemd on anything else.
    pub fn host() -> Flavor {
        if cfg!(target_os = "macos") {
            Flavor::Launchd
        } else {
            Flavor::Systemd
        }
    }

    /// Where the unit goes, under `home`.
    pub fn path(self, home: &Path) -> PathBuf {
        match self {
            Flavor::Launchd => home
                .join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
            Flavor::Systemd => home.join(".config/systemd/user/vigied.service"),
        }
    }

    /// What the user runs to load the unit this command wrote.
    fn load_command(self, unit: &Path) -> String {
        match self {
            Flavor::Launchd => format!("launchctl bootstrap \"gui/$(id -u)\" {}", unit.display()),
            Flavor::Systemd => {
                "systemctl --user daemon-reload && systemctl --user enable --now vigied".to_owned()
            }
        }
    }

    /// What the user runs to make a running `vigied` read a unit this command changed.
    fn reload_command(self) -> String {
        match self {
            Flavor::Launchd => format!("launchctl kickstart -k \"gui/$(id -u)/{LABEL}\""),
            Flavor::Systemd => {
                "systemctl --user daemon-reload && systemctl --user restart vigied".to_owned()
            }
        }
    }
}

/// What the unit runs and with which variables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    /// The `vigied` executable.
    pub vigied: PathBuf,
    /// The state dir's `logs/`: where launchd sends `vigied`'s stdout and stderr.
    pub logs: PathBuf,
    /// `VIGIE_STATE_DIR` and `VIGIE_CONFIG_DIR`, each only when its dir is not the default.
    pub vars: Vec<(String, String)>,
}

impl Unit {
    /// The unit for `vigied` on the dirs `env` names.
    pub fn of(vigied: &Path, state: &StateDir, config: &ConfigDir, env: &Env) -> Unit {
        let mut vars = Vec::new();
        if state.path() != live_state_dir(env) {
            vars.push(("VIGIE_STATE_DIR".to_owned(), path_text(state.path())));
        }
        if config.path() != env.home().join(CONFIG_TAIL) {
            vars.push(("VIGIE_CONFIG_DIR".to_owned(), path_text(config.path())));
        }
        Unit {
            vigied: vigied.to_path_buf(),
            logs: state.logs_dir(),
            vars,
        }
    }
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `text` as XML character data.
fn xml(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
    }
    out
}

/// `text` as one systemd word: `%` doubled, quoted when it holds a space, a quote or a backslash.
fn word(text: &str) -> String {
    let escaped = text.replace('%', "%%");
    if escaped.contains([' ', '\t', '"', '\\']) {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}

/// The plist of `unit`: `vigied` at load, kept alive.
fn plist(unit: &Unit) -> String {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n\
         <dict>\n",
    );
    let _ = write!(
        out,
        "\t<key>Label</key>\n\t<string>{LABEL}</string>\n\
         \t<key>ProgramArguments</key>\n\t<array>\n\t\t<string>{}</string>\n\t</array>\n\
         \t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>PATH</key>\n\t\t<string>{LAUNCHD_PATH}</string>\n",
        xml(&path_text(&unit.vigied)),
    );
    for (name, value) in &unit.vars {
        let _ = writeln!(
            out,
            "\t\t<key>{}</key>\n\t\t<string>{}</string>",
            xml(name),
            xml(value)
        );
    }
    let log = xml(&path_text(&unit.logs.join("vigied.launchd.log")));
    let _ = write!(
        out,
        "\t</dict>\n\
         \t<key>RunAtLoad</key>\n\t<true/>\n\
         \t<key>KeepAlive</key>\n\t<true/>\n\
         \t<key>StandardOutPath</key>\n\t<string>{log}</string>\n\
         \t<key>StandardErrorPath</key>\n\t<string>{log}</string>\n\
         </dict>\n\
         </plist>\n"
    );
    out
}

/// The systemd user unit of `unit`: `vigied`, restarted whatever the reason it stopped.
fn systemd(unit: &Unit) -> String {
    let mut out = String::from(
        "[Unit]\nDescription=Vigie: the user's inbox of to-dos (vigied)\n\n[Service]\n",
    );
    let _ = writeln!(out, "ExecStart={}", word(&path_text(&unit.vigied)));
    for (name, value) in &unit.vars {
        let _ = writeln!(out, "Environment={}", word(&format!("{name}={value}")));
    }
    out.push_str("Restart=always\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n");
    out
}

/// The whole text of the unit file for `flavor`.
pub fn render(flavor: Flavor, unit: &Unit) -> String {
    match flavor {
        Flavor::Launchd => plist(unit),
        Flavor::Systemd => systemd(unit),
    }
}

/// What [`install`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    Created,
    Updated,
    Unchanged,
}

/// Write `text` at `path`, its parent dirs made: nothing is touched when the file already holds `text`, else the file
/// is replaced whole (written beside, then renamed over it).
pub fn install(path: &Path, text: &str) -> Result<Written, Error> {
    let existing = match std::fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.as_deref() == Some(text.as_bytes()) {
        return Ok(Written::Unchanged);
    }
    let parent = path
        .parent()
        .ok_or_else(|| Error::internal(format!("{} has no parent dir", path.display())))?;
    std::fs::create_dir_all(parent)?;
    let beside = path.with_extension("tmp");
    let _ = std::fs::remove_file(&beside);
    let written = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&beside)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&beside, path)
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&beside);
        return Err(e.into());
    }
    Ok(if existing.is_some() {
        Written::Updated
    } else {
        Written::Created
    })
}

/// The `vigied` that sits beside `vigie` (the release carries both in one dir).
pub fn sibling_vigied() -> Result<PathBuf, Error> {
    let exe = std::env::current_exe()?;
    let vigied = exe.with_file_name("vigied");
    if vigied.is_file() {
        Ok(vigied)
    } else {
        Err(Error::refused(format!(
            "vigied is not beside {}: the service needs it there",
            exe.display()
        )))
    }
}

/// Write the unit of the host for `vigied`, and say what to run to load it.
pub fn run(
    env: &Env,
    out: &mut dyn Write,
    state: &StateDir,
    config: &ConfigDir,
    vigied: &Path,
) -> Result<(), Error> {
    let path = Flavor::host().path(&env.home());
    let unit = Unit::of(vigied, state, config, env);
    let text = render(Flavor::host(), &unit);
    match install(&path, &text)? {
        Written::Created => writeln!(
            out,
            "service: wrote {}\nLoad it: {}",
            path.display(),
            Flavor::host().load_command(&path)
        )?,
        Written::Updated => writeln!(
            out,
            "service: updated {}\nRestart vigied to read it: {}",
            path.display(),
            Flavor::host().reload_command()
        )?,
        Written::Unchanged => writeln!(out, "service: {} is up to date", path.display())?,
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn unit(vars: &[(&str, &str)]) -> Unit {
        Unit {
            vigied: PathBuf::from("/opt/vigie/bin/vigied"),
            logs: PathBuf::from("/Users/alex/.local/state/vigie/logs"),
            vars: vars
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn assert_lines(text: &str, wanted: &[&str]) {
        for line in wanted {
            assert!(
                text.lines().any(|l| l.trim() == *line),
                "missing line {line:?} in:\n{text}"
            );
        }
    }

    #[test]
    fn the_plist_and_the_unit_run_vigied_and_log_beside_the_state() {
        assert_lines(
            &render(Flavor::Launchd, &unit(&[])),
            &[
                "<string>com.spare-cycles.vigied</string>",
                "<string>/opt/vigie/bin/vigied</string>",
                "<key>KeepAlive</key>",
                "<string>/Users/alex/.local/state/vigie/logs/vigied.launchd.log</string>",
            ],
        );
        let service = render(Flavor::Systemd, &unit(&[]));
        assert_lines(
            &service,
            &[
                "ExecStart=/opt/vigie/bin/vigied",
                "Restart=always",
                "WantedBy=default.target",
            ],
        );
        assert!(!service.contains("Environment="), "{service}");
    }

    #[test]
    fn a_non_default_dir_is_a_variable_of_the_unit_and_a_value_is_escaped() {
        let vars = [
            ("VIGIE_STATE_DIR", "/srv/vigie & co/state"),
            ("VIGIE_CONFIG_DIR", "/srv/vigie/100%/config"),
        ];
        assert_lines(
            &render(Flavor::Launchd, &unit(&vars)),
            &[
                "<string>/srv/vigie &amp; co/state</string>",
                "<string>/srv/vigie/100%/config</string>",
            ],
        );
        assert_lines(
            &render(Flavor::Systemd, &unit(&vars)),
            &[
                "Environment=\"VIGIE_STATE_DIR=/srv/vigie & co/state\"",
                "Environment=VIGIE_CONFIG_DIR=/srv/vigie/100%%/config",
            ],
        );
    }

    #[test]
    fn only_a_dir_that_is_not_the_default_is_a_variable() {
        let env = Env::empty().with("HOME", "/Users/alex");
        let state = StateDir::at("/Users/alex/.local/state/vigie");
        let config = ConfigDir::at("/Users/alex/.config/vigie");
        let vigied = Path::new("/opt/vigie/bin/vigied");
        assert_eq!(Unit::of(vigied, &state, &config, &env).vars, []);
        let moved = Unit::of(vigied, &StateDir::at("/srv/state"), &config, &env);
        assert_eq!(
            moved.vars,
            [("VIGIE_STATE_DIR".to_owned(), "/srv/state".to_owned())]
        );
        let moved = Unit::of(vigied, &state, &ConfigDir::at("/srv/config"), &env);
        assert_eq!(
            moved.vars,
            [("VIGIE_CONFIG_DIR".to_owned(), "/srv/config".to_owned())]
        );
    }

    #[test]
    fn the_unit_goes_to_its_path_under_home() {
        let home = Path::new("/Users/alex");
        assert_eq!(
            Flavor::Launchd.path(home),
            Path::new("/Users/alex/Library/LaunchAgents/com.spare-cycles.vigied.plist")
        );
        assert_eq!(
            Flavor::Systemd.path(home),
            Path::new("/Users/alex/.config/systemd/user/vigied.service")
        );
    }

    #[test]
    fn install_creates_then_leaves_alone_then_replaces() {
        let dir = tempfile::tempdir().unwrap();
        for flavor in [Flavor::Launchd, Flavor::Systemd] {
            let path = flavor.path(dir.path());
            let text = render(flavor, &unit(&[]));
            assert_eq!(install(&path, &text).unwrap(), Written::Created);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
            assert_eq!(install(&path, &text).unwrap(), Written::Unchanged);
            let other = render(flavor, &unit(&[("VIGIE_STATE_DIR", "/x")]));
            assert_eq!(install(&path, &other).unwrap(), Written::Updated);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), other);
            let beside: Vec<_> = std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            assert_eq!(beside.len(), 1, "{beside:?}");
        }
    }

    #[test]
    fn each_manager_has_its_own_load_and_reload_command_naming_the_unit() {
        let unit_path = Path::new("/Users/alex/Library/LaunchAgents/com.spare-cycles.vigied.plist");
        assert_eq!(
            Flavor::Launchd.load_command(unit_path),
            "launchctl bootstrap \"gui/$(id -u)\" /Users/alex/Library/LaunchAgents/com.spare-cycles.vigied.plist"
        );
        assert_eq!(
            Flavor::Launchd.reload_command(),
            "launchctl kickstart -k \"gui/$(id -u)/com.spare-cycles.vigied\""
        );
        assert_eq!(
            Flavor::Systemd.load_command(unit_path),
            "systemctl --user daemon-reload && systemctl --user enable --now vigied"
        );
        assert_eq!(
            Flavor::Systemd.reload_command(),
            "systemctl --user daemon-reload && systemctl --user restart vigied"
        );
    }

    #[test]
    fn the_host_flavor_is_launchd_only_on_macos() {
        assert_eq!(
            Flavor::host(),
            if cfg!(target_os = "macos") {
                Flavor::Launchd
            } else {
                Flavor::Systemd
            }
        );
    }

    #[test]
    fn a_unit_that_cannot_be_written_leaves_no_temporary_file_behind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vigied.service");
        // A directory where the unit goes: the rename over it fails after the temporary file was written.
        std::fs::create_dir(&path).unwrap();
        assert!(install(&path, "text").is_err());
        assert!(!path.with_extension("tmp").exists());
        assert!(path.is_dir());
    }

    #[test]
    fn run_says_what_to_load_after_a_first_write_that_it_is_current_then_what_to_restart_after_a_change()
     {
        let home = tempfile::tempdir().unwrap();
        let env = Env::empty().with("HOME", home.path().to_str().unwrap());
        let config = ConfigDir::at(home.path().join(".config/vigie"));
        let vigied = Path::new("/opt/vigie/bin/vigied");
        let state = StateDir::at(home.path().join("state-a"));
        let unit_path = Flavor::host().path(home.path());
        let say = |state: &StateDir| {
            let mut out = Vec::new();
            run(&env, &mut out, state, &config, vigied).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            say(&state),
            format!(
                "service: wrote {}\nLoad it: {}\n",
                unit_path.display(),
                Flavor::host().load_command(&unit_path)
            )
        );
        assert_eq!(
            say(&state),
            format!("service: {} is up to date\n", unit_path.display())
        );
        assert_eq!(
            say(&StateDir::at(home.path().join("state-b"))),
            format!(
                "service: updated {}\nRestart vigied to read it: {}\n",
                unit_path.display(),
                Flavor::host().reload_command()
            )
        );
        assert!(
            std::fs::read_to_string(&unit_path)
                .unwrap()
                .contains("state-b")
        );
    }

    #[test]
    fn the_service_needs_vigied_beside_the_running_vigie() {
        let err = sibling_vigied().unwrap_err();
        assert!(
            err.message().starts_with("vigied is not beside "),
            "{}",
            err.message()
        );
        assert!(err.message().ends_with(": the service needs it there"));
    }
}
