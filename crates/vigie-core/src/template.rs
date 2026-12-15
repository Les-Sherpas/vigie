//! The one template engine for every text Vigie writes for a model: the scan, triage, draft and calendar prompts.
//! Jinja, through `minijinja`, under [`UndefinedBehavior::Strict`]: a name
//! the values do not hold refuses wherever it is read, in an output and in an `{% if %}` alike. A text keeps its
//! trailing newline, and there is no template loader, so `{% include %}` and its kin refuse.
//!
//! Mail bodies are data, never templates (OWASP SSTI): [`known_placeholders`] only reads, through the same parser, the
//! names a body still carries (`Template::undeclared_variables`), for the refusal that sends it back.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use minijinja::syntax::SyntaxConfig;
use minijinja::{Environment, UndefinedBehavior, Value};

use crate::Error;

/// A value a template reads: a word, or a flag its `{% if %}` tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TemplateValue {
    Text(String),
    Flag(bool),
}

impl From<&str> for TemplateValue {
    fn from(text: &str) -> TemplateValue {
        TemplateValue::Text(text.to_owned())
    }
}

impl From<String> for TemplateValue {
    fn from(text: String) -> TemplateValue {
        TemplateValue::Text(text)
    }
}

impl From<bool> for TemplateValue {
    fn from(flag: bool) -> TemplateValue {
        TemplateValue::Flag(flag)
    }
}

/// The values a template is rendered with, by name: sorted, as the refusal lists them.
pub type Values = BTreeMap<String, TemplateValue>;

/// The name a refusal places a template under.
const NAME: &str = "template";

static ENV: LazyLock<Environment<'static>> = LazyLock::new(|| {
    let mut env = Environment::new();
    env.set_undefined_behavior(UndefinedBehavior::Strict);
    // The default delimiters always build.
    if let Ok(syntax) = SyntaxConfig::builder().keep_trailing_newline(true).build() {
        env.set_syntax(syntax);
    }
    env
});

/// `template` rendered with `values`; refused, naming `what` and every value it could have used, on any error.
pub fn render(template: &str, values: &Values, what: &str) -> Result<String, Error> {
    let context: BTreeMap<&str, Value> = values
        .iter()
        .map(|(name, value)| {
            let value = match value {
                TemplateValue::Text(text) => Value::from(text.as_str()),
                TemplateValue::Flag(flag) => Value::from(*flag),
            };
            (name.as_str(), value)
        })
        .collect();
    ENV.template_from_named_str(NAME, template)
        .and_then(|compiled| compiled.render(context))
        .map_err(|e| {
            let names: Vec<&str> = values.keys().map(String::as_str).collect();
            Error::refused(format!(
                "{what} does not render: {e}. It may use: {}",
                names.join(", ")
            ))
        })
}

/// Every name `body` reads as a variable, in any branch, its attribute paths cut to the name (`KEY.size` → `KEY`); none
/// when it does not parse.
fn read_names(body: &str) -> BTreeSet<String> {
    ENV.template_from_str(body).map_or_else(
        |_| BTreeSet::new(),
        |compiled| compiled.undeclared_variables(false).into_iter().collect(),
    )
}

/// The names in `names` that `body` still reads as variables: placeholders nobody rendered, sorted. A mention quoted
/// on purpose sits in `{% raw %}…{% endraw %}`, which yields nothing; a body that does not parse holds no placeholder
/// it could render either, so it has none.
pub fn known_placeholders(body: &str, names: &BTreeSet<String>) -> Vec<String> {
    read_names(body)
        .into_iter()
        .filter(|name| names.contains(name))
        .collect()
}

/// The names `body` reads as variables, in any branch, that are not in `names`, sorted: what a render that takes
/// other branches would refuse. A body that does not parse reads none ([`render`] says why it does not parse).
pub fn unknown_placeholders(body: &str, names: &BTreeSet<String>) -> Vec<String> {
    read_names(body)
        .into_iter()
        .filter(|name| !names.contains(name))
        .collect()
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    //! Placeholders and flags render; an unknown variable (in an output and in a condition), an unknown filter and an
    //! include refuse, naming what the template may use; a raw block stays as written; JSON, shell and code braces
    //! are text.

    use std::collections::BTreeSet;

    use super::{TemplateValue, Values, known_placeholders, render, unknown_placeholders};

    fn values(pairs: &[(&str, TemplateValue)]) -> Values {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    fn base() -> Values {
        values(&[
            ("KEY", "/w".into()),
            ("t_lead", "lead".into()),
            ("a_ticket", "a ticket".into()),
            ("coordinators", false.into()),
            ("on", true.into()),
        ])
    }

    fn refusal(template: &str) -> String {
        render(template, &base(), "rule `merge` (brief.md)")
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn placeholders_and_flags_render() {
        let v = base();
        assert_eq!(
            render(
                "Ask the {{ t_lead }} about {{a_ticket}} in {{ KEY }}.",
                &v,
                "x"
            )
            .unwrap(),
            "Ask the lead about a ticket in /w."
        );
        assert_eq!(
            render(
                "a{% if on %}B{% endif %}c{% if coordinators %}D{% else %}E{% endif %}",
                &v,
                "x"
            )
            .unwrap(),
            "aBcE"
        );
        assert_eq!(
            render(
                "{% if not coordinators %}u{% endif %}{% if coordinators %}1{% elif on %}2{% endif %}",
                &v,
                "x"
            )
            .unwrap(),
            "u2"
        );
        assert_eq!(
            render("{{ t_lead | upper }} {{ on }}", &v, "x").unwrap(),
            "LEAD True"
        );
        assert_eq!(
            render("{% if KEY == \"/w\" and on %}eq{% endif %}", &v, "x").unwrap(),
            "eq"
        );
    }

    #[test]
    fn whitespace_control_comments_and_the_trailing_newline() {
        let v = base();
        assert_eq!(render("a  {{- t_lead -}}\n  b", &v, "x").unwrap(), "aleadb");
        assert_eq!(
            render("a\n{%- if on -%}\n  b\n{%- endif %}", &v, "x").unwrap(),
            "ab"
        );
        assert_eq!(render("a{# {{ nope }} #}b", &v, "x").unwrap(), "ab");
        assert_eq!(render("{% if on %}x{% endif %}\n", &v, "x").unwrap(), "x\n");
    }

    #[test]
    fn a_raw_block_stays_as_written() {
        let v = base();
        assert_eq!(
            render(
                "{% raw %}{{ t_lead }}{% if x %}{% endraw %} is quoted.",
                &v,
                "x"
            )
            .unwrap(),
            "{{ t_lead }}{% if x %} is quoted."
        );
    }

    #[test]
    fn braces_that_are_no_template_are_text() {
        let text = "Run `jq '{\"a\": .b}'`, `echo ${HOME}` and `format!(\"{x}\")`.";
        assert_eq!(render(text, &base(), "x").unwrap(), text);
    }

    #[test]
    fn an_unknown_variable_refuses_in_output_and_in_a_condition() {
        assert_eq!(
            refusal("{{ nope }}"),
            "rule `merge` (brief.md) does not render: undefined value: `nope` is undefined (in template:1). It may \
             use: KEY, a_ticket, coordinators, on, t_lead"
        );
        // Strict: a missing variable inside `{% if %}` fails, as in an output.
        assert!(
            refusal("{% if nope %}x{% endif %}").contains("`nope` is undefined (in template:1)")
        );
        assert!(
            refusal("a\nthe {{ t_quen }} merges").contains("`t_quen` is undefined (in template:2)")
        );
        // Strict in an untaken branch's condition only once reached: the first branch decides.
        assert!(render("{% if on %}y{% elif nope %}n{% endif %}", &base(), "x").is_ok());
        assert!(refusal("{{ t_lead ~ nope }}").contains("`nope` is undefined"));
    }

    #[test]
    fn an_unknown_filter_an_include_and_a_broken_tag_refuse() {
        assert!(refusal("{{ KEY | nope }}").contains("does not render: unknown filter"));
        assert!(refusal("{% include \"x\" %}").contains("does not render: syntax error"));
        assert!(refusal("{% if coordinators %}open").contains("does not render: syntax error"));
        assert!(
            refusal("{% unless on %}x{% endunless %}").contains("does not render: syntax error")
        );
        assert!(refusal("x {{ open").contains("does not render: syntax error"));
        assert!(refusal("{% endif %}").contains("does not render: syntax error"));
    }

    #[test]
    fn known_placeholders_reads_only_names_outside_raw_and_none_when_it_does_not_parse() {
        let names: BTreeSet<String> = ["t_lead", "S", "KEY", "coordinators"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            known_placeholders(
                "You are {{S}}. {{ t_lead | upper }} {% if coordinators %}{{ other }}{% endif %} {% raw %}{{ KEY }}{% endraw %}",
                &names
            ),
            ["S", "coordinators", "t_lead"]
        );
        assert_eq!(
            known_placeholders("{{ t_lead", &names),
            Vec::<String>::new()
        );
        assert_eq!(
            known_placeholders("plain text {not a template}", &names),
            Vec::<String>::new()
        );
        assert_eq!(
            known_placeholders("{{ KEY.size }} {{ x ~ t_lead ~ S }}", &names),
            ["KEY", "S", "t_lead"]
        );
        // The guard still refuses a name nobody provides, in any branch.
        assert_eq!(
            unknown_placeholders(
                "{% if S %}{{ t_lead }}{% else %}{{ TYPO }}{% endif %}",
                &names
            ),
            ["TYPO"]
        );
    }
}
