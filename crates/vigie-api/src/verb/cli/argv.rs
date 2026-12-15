//! A leaf's options as the verbs declare them ([`Opt`]), each one a `clap` argument (`arg`), and the values `clap`
//! matched, read back in declaration order (`parsed`): `--flag value` and `--flag=value`, repeated options, choices,
//! ints (negative ones too) and `--` ending the options.

use clap::builder::PossibleValuesParser;
use clap::{Arg, ArgAction, ArgMatches, value_parser};

/// What an option is, and the settings that kind takes.
#[derive(Clone, Debug, PartialEq)]
pub enum OptKind {
    /// `--x VALUE`: absent, it reads [`ArgValue::Absent`].
    String {
        required: bool,
        choices: Option<Vec<String>>,
    },
    /// Repeatable: absent, it reads [`ArgValue::Absent`].
    Strings { choices: Option<Vec<String>> },
    /// `--x`: false unless given.
    Flag,
    /// `--x N`.
    Int { required: bool },
}

/// One option of a leaf, keyed as the handlers read it (`dryRun`, `sender`, `names`).
#[derive(Clone, Debug, PartialEq)]
pub struct Opt {
    pub key: String,
    pub kind: OptKind,
    pub help: String,
}

impl Opt {
    fn new(key: &str, kind: OptKind) -> Opt {
        Opt {
            key: key.to_owned(),
            kind,
            help: String::new(),
        }
    }

    pub fn string(key: &str) -> Opt {
        Opt::new(
            key,
            OptKind::String {
                required: false,
                choices: None,
            },
        )
    }

    pub fn strings(key: &str) -> Opt {
        Opt::new(key, OptKind::Strings { choices: None })
    }

    pub fn flag(key: &str) -> Opt {
        Opt::new(key, OptKind::Flag)
    }

    pub fn int(key: &str) -> Opt {
        Opt::new(key, OptKind::Int { required: false })
    }

    #[must_use]
    pub fn help(mut self, text: impl Into<String>) -> Opt {
        self.help = text.into();
        self
    }

    /// String and Int only; on any other kind it is a declaration bug (debug builds assert).
    #[must_use]
    pub fn required(mut self) -> Opt {
        match &mut self.kind {
            OptKind::String { required, .. } | OptKind::Int { required } => *required = true,
            OptKind::Strings { .. } | OptKind::Flag => {
                debug_assert!(false, "required() on {:?} {}", self.kind, self.key);
            }
        }
        self
    }

    /// String and Strings only.
    #[must_use]
    pub fn choices<I: IntoIterator<Item = S>, S: Into<String>>(mut self, c: I) -> Opt {
        match &mut self.kind {
            OptKind::String { choices, .. } | OptKind::Strings { choices } => {
                *choices = Some(c.into_iter().map(Into::into).collect());
            }
            OptKind::Flag | OptKind::Int { .. } => {
                debug_assert!(false, "choices() on {:?} {}", self.kind, self.key);
            }
        }
        self
    }

    /// The kind as `GET /v1/verbs` names it.
    pub fn kind_name(&self) -> &'static str {
        match self.kind {
            OptKind::String { .. } => "string",
            OptKind::Strings { .. } => "strings",
            OptKind::Flag => "flag",
            OptKind::Int { .. } => "int",
        }
    }

    /// Whether `clap` refuses a run without it.
    pub fn is_required(&self) -> bool {
        matches!(
            self.kind,
            OptKind::String { required: true, .. } | OptKind::Int { required: true }
        )
    }

    /// The values it is limited to, if any.
    pub fn choice_list(&self) -> Option<&[String]> {
        match &self.kind {
            OptKind::String { choices, .. } | OptKind::Strings { choices } => choices.as_deref(),
            OptKind::Flag | OptKind::Int { .. } => None,
        }
    }
}

pub type Opts = Vec<Opt>;

/// One parsed value: `Absent` for an option not given.
#[derive(Clone, Debug, PartialEq)]
pub enum ArgValue {
    Absent,
    Str(String),
    Strs(Vec<String>),
    Int(i64),
    Bool(bool),
}

/// A leaf's parsed options, in declaration order.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ParsedArgs(pub Vec<(String, ArgValue)>);

impl ParsedArgs {
    /// [`ArgValue::Absent`] for an unknown key.
    pub fn get(&self, key: &str) -> &ArgValue {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map_or(&ArgValue::Absent, |(_, v)| v)
    }

    /// A string option.
    pub fn str(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            ArgValue::Str(s) => Some(s),
            _ => None,
        }
    }

    /// An `append` option.
    pub fn strs(&self, key: &str) -> Option<&[String]> {
        match self.get(key) {
            ArgValue::Strs(v) => Some(v),
            _ => None,
        }
    }

    pub fn int(&self, key: &str) -> Option<i64> {
        match self.get(key) {
            ArgValue::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn flag(&self, key: &str) -> bool {
        matches!(self.get(key), ArgValue::Bool(true))
    }
}

/// `--` and the key in kebab-case (`dryRun` → `--dry-run`).
pub fn flag_of(opt: &Opt) -> String {
    let mut out = String::with_capacity(opt.key.len() + 4);
    out.push_str("--");
    for c in opt.key.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The value's name in help: the key upper-cased, a `_` before each capital (`dryRun` → `DRY_RUN`).
pub(crate) fn metavar_of(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    for c in key.chars() {
        if c.is_ascii_uppercase() {
            out.push('_');
        }
        out.extend(c.to_uppercase());
    }
    out
}

/// `opt` as a `clap` argument.
pub(crate) fn arg(opt: &Opt) -> Arg {
    let arg = Arg::new(opt.key.clone()).help(opt.help.clone());
    let choices = |arg: Arg, choices: &Option<Vec<String>>| match choices {
        Some(choices) => arg.value_parser(PossibleValuesParser::new(choices.clone())),
        None => arg,
    };
    let flag = flag_of(opt);
    let arg = arg.long(flag.trim_start_matches('-').to_owned());
    match &opt.kind {
        OptKind::Flag => arg.action(ArgAction::SetTrue),
        OptKind::String {
            required,
            choices: listed,
        } => choices(
            arg.value_name(metavar_of(&opt.key))
                .action(ArgAction::Set)
                .required(*required),
            listed,
        ),
        OptKind::Strings { choices: listed } => choices(
            arg.value_name(metavar_of(&opt.key))
                .action(ArgAction::Append),
            listed,
        ),
        OptKind::Int { required } => arg
            .value_name(metavar_of(&opt.key))
            .action(ArgAction::Set)
            .required(*required)
            .allow_negative_numbers(true)
            .value_parser(value_parser!(i64)),
    }
}

/// The values `matches` holds for `opts`, in declaration order.
pub(crate) fn parsed(opts: &[Opt], matches: &ArgMatches) -> ParsedArgs {
    ParsedArgs(
        opts.iter()
            .map(|opt| {
                let key = opt.key.as_str();
                let value = match &opt.kind {
                    OptKind::Flag => ArgValue::Bool(matches.get_flag(key)),
                    OptKind::Int { .. } => matches
                        .get_one::<i64>(key)
                        .map_or(ArgValue::Absent, |n| ArgValue::Int(*n)),
                    OptKind::Strings { .. } => matches
                        .get_many::<String>(key)
                        .map_or(ArgValue::Absent, |values| {
                            ArgValue::Strs(values.cloned().collect())
                        }),
                    OptKind::String { .. } => matches
                        .get_one::<String>(key)
                        .map_or(ArgValue::Absent, |s| ArgValue::Str(s.clone())),
                };
                (opt.key.clone(), value)
            })
            .collect(),
    )
}
