//! The command tree without IO, and where an argv lands in it (help, a usage error, or a leaf). The tree is the verbs'
//! own ([`Group`], [`Leaf`], [`Opt`]); parsing, help and usage errors are `clap`'s, over a `Command` built from it at
//! each run. Only the groups an argv walks through are built whole: every other entry is its name and blurb, all help
//! and usage errors need of it.

pub mod argv;

use clap::error::ErrorKind;

pub use argv::{ArgValue, Opt, OptKind, Opts, ParsedArgs, flag_of};

/// A verb: its blurb in the parent's listing, its options, and what the caller runs it with.
#[derive(Debug)]
pub struct Leaf<L> {
    pub help: String,
    pub opts: Opts,
    pub data: L,
}

/// One named child of a group.
#[derive(Debug)]
pub struct Entry<L> {
    pub name: String,
    pub command: Command<L>,
}

#[derive(Debug)]
pub struct Group<L> {
    pub help: String,
    pub commands: Vec<Entry<L>>,
}

#[derive(Debug)]
pub enum Command<L> {
    Group(Group<L>),
    Leaf(Leaf<L>),
}

impl<L> Command<L> {
    pub fn help(&self) -> &str {
        match self {
            Command::Group(group) => &group.help,
            Command::Leaf(leaf) => &leaf.help,
        }
    }
}

impl<L> Group<L> {
    /// The entry named `name`.
    pub fn find(&self, name: &str) -> Option<&Entry<L>> {
        self.commands.iter().find(|entry| entry.name == name)
    }
}

/// Where an argv lands.
#[derive(Debug)]
pub enum Resolved<'a, L> {
    /// stdout, exit 0.
    Help(String),
    /// stderr text, exit 2.
    Usage(String),
    Run {
        path: Vec<String>,
        leaf: &'a Leaf<L>,
        args: ParsedArgs,
    },
}

/// An entry off the argv's walk: its name and blurb, all a listing or a choice list reads.
fn listed<L>(entry: &Entry<L>) -> clap::Command {
    clap::Command::new(entry.name.clone()).about(entry.command.help().to_owned())
}

/// A group's entries as `clap` commands: the one `walk` names next built whole, every other [`listed`].
fn children<L>(group: &Group<L>, walk: &[String]) -> Vec<clap::Command> {
    let (head, rest) = walk
        .split_first()
        .map_or((None, &[][..]), |(head, rest)| (Some(head), rest));
    group
        .commands
        .iter()
        .map(|entry| {
            if head == Some(&entry.name) {
                build(entry, rest)
            } else {
                listed(entry)
            }
        })
        .collect()
}

/// `entry` as a `clap` command, `walk` the argv after its name.
fn build<L>(entry: &Entry<L>, walk: &[String]) -> clap::Command {
    let cmd = listed(entry);
    match &entry.command {
        Command::Leaf(leaf) => cmd
            .args_override_self(true)
            .args(leaf.opts.iter().map(argv::arg)),
        Command::Group(group) => cmd
            .subcommand_required(true)
            .subcommands(children(group, walk)),
    }
}

/// The tree as `clap` reads an argv that walks through `walk`, laid out at `width` columns, built (bin names set).
fn root_command<L>(root: &Group<L>, prog: &str, walk: &[String], width: usize) -> clap::Command {
    let mut cmd = clap::Command::new(prog.to_owned())
        .bin_name(prog.to_owned())
        .about(root.help.clone())
        .subcommand_required(true)
        .disable_help_subcommand(true)
        .term_width(width)
        .subcommands(children(root, walk));
    cmd.build();
    cmd
}

/// How far `argv` walks into the tree from `root`: the names of the groups and leaf it enters, and the leaf when it
/// ends on one.
fn walk<'a, 'v, L>(root: &'a Group<L>, argv: &'v [String]) -> (&'v [String], Option<&'a Leaf<L>>) {
    let mut group = root;
    for (depth, word) in argv.iter().enumerate() {
        let Some(entry) = group.find(word) else {
            return (argv.get(..depth).unwrap_or_default(), None);
        };
        match &entry.command {
            Command::Group(next) => group = next,
            Command::Leaf(leaf) => return (argv.get(..=depth).unwrap_or_default(), Some(leaf)),
        }
    }
    (argv, None)
}

/// The words of `argv` up to the first one the tree does not name, when that word is a subcommand (not an option):
/// the verb the tree does not have.
pub fn unknown_verb<L>(root: &Group<L>, argv: &[String]) -> Option<String> {
    let mut group = root;
    for (depth, word) in argv.iter().enumerate() {
        if word.starts_with('-') {
            return None;
        }
        let Some(entry) = group.find(word) else {
            return Some(argv.get(..=depth).unwrap_or_default().join(" "));
        };
        match &entry.command {
            Command::Group(next) => group = next,
            Command::Leaf(_) => return None,
        }
    }
    None
}

/// The built command at `names` under `cmd` (as far as they name one), owned: `clap` formats with a `&mut`.
fn descend(cmd: &clap::Command, names: &[String]) -> clap::Command {
    let mut at = cmd;
    for name in names {
        match at.find_subcommand(name) {
            Some(sub) => at = sub,
            None => break,
        }
    }
    at.clone()
}

/// `message` as a usage error of the command at `names` (`["todo", "add"]`): its usage line follows.
fn usage_error(cmd: &clap::Command, names: &[String], kind: ErrorKind, message: &str) -> String {
    clap::Error::raw(kind, message)
        .format(&mut descend(cmd, names))
        .render()
        .to_string()
}

/// Walk `argv` from `root` (named `prog`) and parse the leaf it ends on: help, a usage error (naming the group or leaf
/// the walk stopped in), or the leaf with its values.
pub fn resolve<'a, L>(
    root: &'a Group<L>,
    prog: &str,
    argv: &[String],
    width: usize,
) -> Resolved<'a, L> {
    let (names, leaf) = walk(root, argv);
    let cmd = root_command(root, prog, names, width);
    let matches = match cmd
        .clone()
        .try_get_matches_from(std::iter::once(prog.to_owned()).chain(argv.iter().cloned()))
    {
        Ok(matches) => matches,
        Err(e) if e.kind() == ErrorKind::DisplayHelp => {
            return Resolved::Help(e.render().to_string());
        }
        Err(e) => return Resolved::Usage(e.render().to_string()),
    };
    let mut at = &matches;
    for name in names {
        match at.subcommand_matches(name) {
            Some(sub) => at = sub,
            None => break,
        }
    }
    match leaf {
        Some(leaf) => Resolved::Run {
            path: std::iter::once(prog.to_owned())
                .chain(names.iter().cloned())
                .collect(),
            leaf,
            args: argv::parsed(&leaf.opts, at),
        },
        // `subcommand_required` on every group: a parse that succeeded ended on a leaf.
        None => Resolved::Usage(usage_error(
            &cmd,
            names,
            ErrorKind::MissingSubcommand,
            "a subcommand is required",
        )),
    }
}

/// A usage error a leaf's own code found (`message`), as a parse error of the leaf at `path` (`["todo", "add"]`)
/// prints: `error: <message>`, then its usage line, laid out at `width` columns.
pub fn leaf_usage_error<L>(
    root: &Group<L>,
    prog: &str,
    path: &[String],
    message: &str,
    width: usize,
) -> String {
    let (names, _) = walk(root, path);
    let cmd = root_command(root, prog, names, width);
    usage_error(&cmd, names, ErrorKind::ValueValidation, message)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    fn argv(tokens: &[&str]) -> Vec<String> {
        tokens.iter().map(|t| (*t).to_owned()).collect()
    }

    fn entry(name: &str, command: Command<()>) -> Entry<()> {
        Entry {
            name: name.to_owned(),
            command,
        }
    }

    fn group(help: &str, commands: Vec<Entry<()>>) -> Command<()> {
        Command::Group(Group {
            help: help.to_owned(),
            commands,
        })
    }

    fn leaf(help: &str, opts: Opts) -> Command<()> {
        Command::Leaf(Leaf {
            help: help.to_owned(),
            opts,
            data: (),
        })
    }

    fn opts() -> Opts {
        vec![
            Opt::string("name").required(),
            Opt::strings("state").choices(["a", "b"]),
            Opt::flag("all"),
            Opt::int("limit"),
        ]
    }

    fn tree() -> Group<()> {
        Group {
            help: "the tool".to_owned(),
            commands: vec![
                entry("go", leaf("go somewhere", opts())),
                entry(
                    "inner",
                    group(
                        "an inner group",
                        vec![entry(
                            "deep",
                            group("deeper", vec![entry("go", leaf("go", Vec::new()))]),
                        )],
                    ),
                ),
            ],
        }
    }

    fn run(t: &Group<()>, tokens: &[&str]) -> ParsedArgs {
        match resolve(t, "vigie", &argv(tokens), 80) {
            Resolved::Run { args, .. } => args,
            other => panic!("{tokens:?}: {other:?}"),
        }
    }

    fn usage(t: &Group<()>, tokens: &[&str]) -> String {
        match resolve(t, "vigie", &argv(tokens), 80) {
            Resolved::Usage(text) => text,
            other => panic!("{tokens:?}: {other:?}"),
        }
    }

    fn help_of(t: &Group<()>, tokens: &[&str]) -> String {
        match resolve(t, "vigie", &argv(tokens), 80) {
            Resolved::Help(text) => text,
            other => panic!("{tokens:?}: {other:?}"),
        }
    }

    fn strs(values: &[&str]) -> ArgValue {
        ArgValue::Strs(argv(values))
    }

    #[test]
    fn every_form_of_option_parses_in_declaration_order() {
        let t = tree();
        let parsed = run(
            &t,
            &["go", "--name=n", "--state", "a", "--state", "b", "--all"],
        );
        assert_eq!(
            parsed,
            ParsedArgs(vec![
                ("name".into(), ArgValue::Str("n".into())),
                ("state".into(), strs(&["a", "b"])),
                ("all".into(), ArgValue::Bool(true)),
                ("limit".into(), ArgValue::Absent),
            ])
        );
        let parsed = run(&t, &["go", "--name", "a", "--name", "b", "--limit", "-3"]);
        assert_eq!(parsed.str("name"), Some("b"));
        assert_eq!(parsed.int("limit"), Some(-3));
        assert_eq!(parsed.get("state"), &ArgValue::Absent);
        assert!(!parsed.flag("all"));
    }

    #[test]
    fn a_bad_argv_is_a_usage_error_naming_what_is_wrong() {
        let t = tree();
        for (tokens, said, with_usage) in [
            (&["go", "x"][..], "unexpected argument 'x'", true),
            (&["go"], "--name <NAME>", true),
            (
                &["go", "--name", "n", "--bogus"],
                "unexpected argument '--bogus'",
                true,
            ),
            (
                &["go", "--name", "n", "--state", "c"],
                "invalid value 'c' for '--state <STATE>'",
                false,
            ),
            (
                &["go", "--name", "n", "--limit", "x"],
                "invalid value 'x' for '--limit <LIMIT>'",
                false,
            ),
            (
                &["go", "--name", "n", "--all=yes"],
                "unexpected value 'yes' for '--all'",
                true,
            ),
        ] {
            let text = usage(&t, tokens);
            assert!(text.starts_with("error: "), "{tokens:?}: {text}");
            assert!(text.contains(said), "{tokens:?}: {text}");
            assert_eq!(
                text.contains("Usage: vigie go "),
                with_usage,
                "{tokens:?}: {text}"
            );
        }
    }

    #[test]
    fn a_usage_error_inside_a_group_names_that_group() {
        let t = tree();
        let missing = usage(&t, &["inner"]);
        assert!(
            missing.contains("Usage: vigie inner <COMMAND>"),
            "{missing}"
        );
        let unknown = usage(&t, &["inner", "deep", "nope"]);
        assert!(
            unknown.contains("unrecognized subcommand 'nope'"),
            "{unknown}"
        );
        assert!(
            unknown.contains("Usage: vigie inner deep <COMMAND>"),
            "{unknown}"
        );
        assert!(usage(&t, &[]).contains("Usage: vigie <COMMAND>"));
    }

    #[test]
    fn help_behind_a_group_prints_that_groups_help_at_any_depth() {
        let t = tree();
        let root = help_of(&t, &["-h"]);
        assert!(root.contains("Usage: vigie <COMMAND>"), "{root}");
        assert!(root.contains("go     go somewhere"), "{root}");
        let deep = help_of(&t, &["inner", "deep", "--help"]);
        assert!(
            deep.starts_with("deeper\n\nUsage: vigie inner deep <COMMAND>"),
            "{deep}"
        );
        let go = help_of(&t, &["go", "-h"]);
        assert!(go.contains("--state <STATE>"), "{go}");
        assert!(go.contains("[possible values: a, b]"), "{go}");
    }

    #[test]
    fn a_verb_the_tree_does_not_have_is_named_up_to_its_first_unknown_word() {
        let t = tree();
        assert_eq!(unknown_verb(&t, &argv(&["bogus"])), Some("bogus".into()));
        assert_eq!(
            unknown_verb(&t, &argv(&["inner", "deep", "nope", "--x"])),
            Some("inner deep nope".into())
        );
        assert_eq!(unknown_verb(&t, &argv(&["go", "--name", "n"])), None);
        assert_eq!(unknown_verb(&t, &argv(&["inner"])), None);
        assert_eq!(unknown_verb(&t, &argv(&["-h"])), None);
        assert_eq!(unknown_verb(&t, &argv(&[])), None);
    }

    #[test]
    fn a_leafs_own_usage_error_prints_its_usage_line() {
        let text = leaf_usage_error(&tree(), "vigie", &argv(&["go"]), "--from takes a name", 80);
        assert!(text.starts_with("error: --from takes a name\n"), "{text}");
        assert!(text.contains("Usage: vigie go "), "{text}");
    }
}
