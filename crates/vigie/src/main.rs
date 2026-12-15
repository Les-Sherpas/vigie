//! `vigie`, Vigie's CLI (spec §1.3): local commands that open the state dir themselves, and (as later steps add them)
//! the leaves that call `vigied`. Each subcommand is one [`Sub`] variant and one arm of [`run`].

mod backup;
mod health;
mod import;
mod init;
mod leaves;
mod mcp_auth;
mod outbox;
mod secret;
mod service;

use std::io::IsTerminal as _;
use std::process::ExitCode;

use clap::{Arg, ArgAction, Command};
use serde_json::json;
use vigie_core::json::{dumps, print_line};
use vigie_core::{Env, Error};

/// What the command line asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Sub {
    Init(init::Options),
    Import(import::Cmd),
    Secret(secret::Cmd),
    McpAuth(mcp_auth::Cmd),
    Health,
    Outbox(outbox::Cmd),
    Backup,
    /// A leaf of `todo|scout|notify|notify-sync`, its argv whole: `vigied` parses and runs it.
    Verb(Vec<String>),
}

fn server_arg() -> Arg {
    Arg::new("server")
        .required(true)
        .help("the server's name in config/mcp.json")
}

fn place_arg() -> Arg {
    Arg::new("secret")
        .value_name("scope/NAME")
        .required(true)
        .help("the secret: its scope (perso or work), a slash, its name")
}

fn command() -> Command {
    Command::new("vigie")
        .about("Vigie: the user's inbox of to-dos from their channels")
        .version(env!("CARGO_PKG_VERSION"))
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("init")
                .about(
                    "Create the state dir, the config, vigie.db, the service and CLI tokens and the webhook key; print the \
                     service token and the webhook key once",
                )
                .arg(
                    Arg::new("service")
                        .long("service")
                        .action(ArgAction::SetTrue)
                        .help(
                            "write the unit that keeps vigied running (a launchd agent on macOS, a systemd user unit \
                             elsewhere); on an install that exists, only that",
                        ),
                ),
        )
        .subcommand(
            Command::new("import")
                .about("Import an exported bundle (a tar) into vigied's database, through vigied; deletes the bundle once it is in")
                .arg(
                    Arg::new("bundle")
                        .long("bundle")
                        .value_name("tar")
                        .required(true)
                        .help("the exported bundle"),
                )
                .arg(
                    Arg::new("dry-run")
                        .long("dry-run")
                        .action(ArgAction::SetTrue)
                        .help("import into a temporary database, check counts, integrity and the 12 Inbox reads, and change nothing"),
                )
                .arg(
                    Arg::new("replace")
                        .long("replace")
                        .action(ArgAction::SetTrue)
                        .help("import into a database that is not empty: back vigie.db up, clear what the import owns, import again"),
                )
                .arg(
                    Arg::new("config-only")
                        .long("config-only")
                        .action(ArgAction::SetTrue)
                        .conflicts_with_all(["dry-run", "replace"])
                        .help("write only config/mcp.json, state/mimic-key and vigie.json's mimic.url (what the host needs before the MCP logins), no row"),
                ),
        )
        .subcommand(
            Command::new("secret")
                .about("The host's sealed secrets, on this state dir's vigie.db (no daemon needed)")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("set")
                        .about("Seal a secret, its value read on stdin (typed without echo from a terminal)")
                        .arg(place_arg()),
                )
                .subcommand(Command::new("delete").about("Delete a secret").arg(place_arg()))
                .subcommand(
                    Command::new("list")
                        .about("List the secrets: names, hints (the last 4 characters of a value of 20 or more) and times, never a value"),
                ),
        )
        .subcommand(
            Command::new("mcp-auth")
                .about("The MCP servers' OAuth logins, through vigied")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("login")
                        .about("Log in to an MCP server: prints its authorization URL (and opens it at a terminal); the browser comes back to vigied, which stores the tokens")
                        .arg(server_arg())
                        .arg(
                            Arg::new("redirected")
                                .long("redirected")
                                .value_name("URL")
                                .help("finish a login whose browser could not reach vigied: the address its redirect failed to load"),
                        )
                        .arg(
                            Arg::new("no-open")
                                .long("no-open")
                                .action(ArgAction::SetTrue)
                                .help("print the URL without opening it"),
                        ),
                )
                .subcommand(
                    Command::new("logout")
                        .about("Forget an MCP server's OAuth tokens")
                        .arg(server_arg()),
                )
                .subcommand(
                    Command::new("status")
                        .about("Probe each HTTP server of mcp.json: ok, login needed or unreachable"),
                ),
        )
        .subcommand(Command::new("health").about(
            "vigied's health: db, scheduler, outbox (pending, stuck, oldest), Mimic, and this clock's skew",
        ))
        .subcommand(
            Command::new("outbox")
                .about("The webhooks vigied has not delivered to a receiver")
                .subcommand_required(true)
                .arg_required_else_help(true)
                .subcommand(
                    Command::new("list")
                        .about("List the undelivered webhooks, a stuck one (rejected for good) included, in the order they go")
                        .arg(
                            Arg::new("all")
                                .long("all")
                                .action(ArgAction::SetTrue)
                                .help("the delivered ones too"),
                        ),
                )
                .subcommand(
                    Command::new("retry")
                        .about("Send an undelivered webhook again now, its attempts from zero")
                        .arg(Arg::new("id").required(true).help("the webhook's id, as `outbox list` shows it")),
                ),
        )
        .subcommand(Command::new("backup").about(
            "Write a sealed backup now (vigie-<date>.tar.age: the db, the config and the state files, sealed to age.recipient) and prune past backup.keep",
        ))
        .subcommands(leaves::ROOTS.iter().map(|(name, about)| {
            Command::new(*name)
                .about(*about)
                .disable_help_flag(true)
                .arg(
                    Arg::new("argv")
                        .num_args(0..)
                        .trailing_var_arg(true)
                        .allow_hyphen_values(true),
                )
        }))
}

fn parse<T: Into<std::ffi::OsString> + Clone>(
    argv: impl IntoIterator<Item = T>,
) -> Result<Sub, clap::Error> {
    let matches = command().try_get_matches_from(argv)?;
    let text =
        |m: &clap::ArgMatches, name: &str| m.get_one::<String>(name).cloned().unwrap_or_default();
    match matches.subcommand() {
        Some(("init", m)) => Ok(Sub::Init(init::Options {
            service: m.get_flag("service"),
        })),
        Some(("import", m)) => Ok(Sub::Import(import::Cmd {
            bundle: std::path::PathBuf::from(text(m, "bundle")),
            dry_run: m.get_flag("dry-run"),
            config_only: m.get_flag("config-only"),
            replace: m.get_flag("replace"),
        })),
        Some(("secret", m)) => match m.subcommand() {
            Some(("set", m)) => Ok(Sub::Secret(secret::Cmd::Set(text(m, "secret")))),
            Some(("delete", m)) => Ok(Sub::Secret(secret::Cmd::Delete(text(m, "secret")))),
            Some(("list", _)) => Ok(Sub::Secret(secret::Cmd::List)),
            _ => Err(command().error(
                clap::error::ErrorKind::InvalidSubcommand,
                "unknown subcommand",
            )),
        },
        Some(("mcp-auth", m)) => match m.subcommand() {
            Some(("login", m)) => Ok(Sub::McpAuth(mcp_auth::Cmd::Login {
                server: text(m, "server"),
                redirected: m.get_one::<String>("redirected").cloned(),
                no_open: m.get_flag("no-open"),
            })),
            Some(("logout", m)) => Ok(Sub::McpAuth(mcp_auth::Cmd::Logout(text(m, "server")))),
            Some(("status", _)) => Ok(Sub::McpAuth(mcp_auth::Cmd::Status)),
            _ => Err(command().error(
                clap::error::ErrorKind::InvalidSubcommand,
                "unknown subcommand",
            )),
        },
        Some((root, m)) if leaves::is_root(root) => Ok(Sub::Verb(
            std::iter::once(root.to_owned())
                .chain(m.get_many::<String>("argv").into_iter().flatten().cloned())
                .collect(),
        )),
        Some(("health", _)) => Ok(Sub::Health),
        Some(("backup", _)) => Ok(Sub::Backup),
        Some(("outbox", m)) => match m.subcommand() {
            Some(("list", m)) => Ok(Sub::Outbox(outbox::Cmd::List {
                all: m.get_flag("all"),
            })),
            Some(("retry", m)) => Ok(Sub::Outbox(outbox::Cmd::Retry(text(m, "id")))),
            _ => Err(command().error(
                clap::error::ErrorKind::InvalidSubcommand,
                "unknown subcommand",
            )),
        },
        _ => Err(command().error(
            clap::error::ErrorKind::InvalidSubcommand,
            "unknown subcommand",
        )),
    }
}

/// Run `sub`: its exit code (a verb's is `vigied`'s, any other command's 0).
fn run(sub: &Sub, env: &Env) -> Result<i32, Error> {
    match sub {
        Sub::Verb(argv) => {
            return leaves::run(
                argv,
                env,
                &mut std::io::stdout().lock(),
                &mut std::io::stderr().lock(),
            );
        }
        Sub::Init(options) => init::run(env, &mut std::io::stdout().lock(), *options),
        Sub::Import(cmd) => {
            return import::run(
                cmd,
                env,
                &mut std::io::stdout().lock(),
                &mut std::io::stderr().lock(),
            );
        }
        Sub::Secret(cmd) => secret::run(
            cmd,
            env,
            &mut std::io::stdin().lock(),
            std::io::stdin().is_terminal(),
            &mut std::io::stdout().lock(),
        ),
        Sub::McpAuth(cmd) => mcp_auth::run(cmd, env, &mut std::io::stdout().lock()),
        Sub::Health => health::run(env, &mut std::io::stdout().lock()),
        Sub::Outbox(cmd) => outbox::run(cmd, env, &mut std::io::stdout().lock()),
        Sub::Backup => backup::run(env, &mut std::io::stdout().lock()),
    }
    .map(|()| 0)
}

fn main() -> ExitCode {
    let sub = match parse(std::env::args_os()) {
        Ok(sub) => sub,
        Err(e) => e.exit(),
    };
    match run(&sub, &Env::process()) {
        Ok(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        // A refusal is the CLI's JSON on stdout, exit code its own; a crash is a line on stderr.
        Err(e) if e.is_refusal() => {
            print_line(&dumps(&json!({ "error": e.message() })));
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(1))
        }
        Err(e) => {
            eprintln!("vigie: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::{Sub, command, parse};

    #[test]
    fn the_command_tree_is_well_formed() {
        command().debug_assert();
    }

    #[test]
    fn secret_and_mcp_auth_parse_their_leaves_and_never_take_a_value_in_argv() {
        use super::{mcp_auth::Cmd as Login, secret::Cmd as Secret};
        assert_eq!(
            parse(["vigie", "secret", "set", "perso/FOO"]).unwrap(),
            Sub::Secret(Secret::Set("perso/FOO".to_owned()))
        );
        assert_eq!(
            parse(["vigie", "secret", "delete", "work/BAR"]).unwrap(),
            Sub::Secret(Secret::Delete("work/BAR".to_owned()))
        );
        assert_eq!(
            parse(["vigie", "secret", "list"]).unwrap(),
            Sub::Secret(Secret::List)
        );
        assert!(parse(["vigie", "secret", "set", "perso/FOO", "the-value"]).is_err());
        assert!(parse(["vigie", "secret", "set", "--scope", "perso", "FOO"]).is_err());
        assert_eq!(
            parse(["vigie", "mcp-auth", "login", "google-perso"]).unwrap(),
            Sub::McpAuth(Login::Login {
                server: "google-perso".to_owned(),
                redirected: None,
                no_open: false
            })
        );
        assert_eq!(
            parse([
                "vigie",
                "mcp-auth",
                "login",
                "g",
                "--redirected",
                "http://x/cb?code=c&state=s",
                "--no-open"
            ])
            .unwrap(),
            Sub::McpAuth(Login::Login {
                server: "g".to_owned(),
                redirected: Some("http://x/cb?code=c&state=s".to_owned()),
                no_open: true
            })
        );
        assert_eq!(
            parse(["vigie", "mcp-auth", "logout", "g"]).unwrap(),
            Sub::McpAuth(Login::Logout("g".to_owned()))
        );
        assert_eq!(
            parse(["vigie", "mcp-auth", "status"]).unwrap(),
            Sub::McpAuth(Login::Status)
        );
        assert!(parse(["vigie", "mcp-auth", "login"]).is_err());
    }

    #[test]
    fn health_and_outbox_parse_their_leaves() {
        use super::outbox::Cmd;
        assert_eq!(parse(["vigie", "health"]).unwrap(), Sub::Health);
        assert_eq!(
            parse(["vigie", "outbox", "list"]).unwrap(),
            Sub::Outbox(Cmd::List { all: false })
        );
        assert_eq!(
            parse(["vigie", "outbox", "list", "--all"]).unwrap(),
            Sub::Outbox(Cmd::List { all: true })
        );
        assert_eq!(
            parse(["vigie", "outbox", "retry", "01K"]).unwrap(),
            Sub::Outbox(Cmd::Retry("01K".to_owned()))
        );
        assert!(parse(["vigie", "outbox", "retry"]).is_err());
        assert!(parse(["vigie", "outbox"]).is_err());
    }

    #[test]
    fn backup_parses_and_takes_no_argument() {
        assert_eq!(parse(["vigie", "backup"]).unwrap(), Sub::Backup);
        assert!(parse(["vigie", "backup", "now"]).is_err());
    }

    #[test]
    fn init_parses_and_anything_else_is_a_usage_error() {
        use super::init::Options;
        assert_eq!(
            parse(["vigie", "init"]).unwrap(),
            Sub::Init(Options::default())
        );
        assert_eq!(
            parse(["vigie", "init", "--service"]).unwrap(),
            Sub::Init(Options { service: true })
        );
        assert!(parse(["vigie", "nope"]).is_err());
        assert!(parse(["vigie", "init", "--force"]).is_err());
        assert!(parse(["vigie"]).is_err());
    }

    #[test]
    fn import_parses_its_flags() {
        use super::import::Cmd;
        assert_eq!(
            parse(["vigie", "import", "--bundle", "/t/b.tar"]).unwrap(),
            Sub::Import(Cmd {
                bundle: "/t/b.tar".into(),
                dry_run: false,
                replace: false,
                config_only: false
            })
        );
        assert_eq!(
            parse([
                "vigie",
                "import",
                "--bundle",
                "b.tar",
                "--dry-run",
                "--replace"
            ])
            .unwrap(),
            Sub::Import(Cmd {
                bundle: "b.tar".into(),
                dry_run: true,
                replace: true,
                config_only: false
            })
        );
        assert_eq!(
            parse(["vigie", "import", "--bundle", "b.tar", "--config-only"]).unwrap(),
            Sub::Import(Cmd {
                bundle: "b.tar".into(),
                dry_run: false,
                replace: false,
                config_only: true
            })
        );
        assert!(
            parse([
                "vigie",
                "import",
                "--bundle",
                "b.tar",
                "--config-only",
                "--dry-run"
            ])
            .is_err()
        );
        assert!(parse(["vigie", "import"]).is_err());
        assert!(parse(["vigie", "import", "b.tar"]).is_err());
    }
}
