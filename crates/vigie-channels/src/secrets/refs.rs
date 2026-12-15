//! Which MCP servers read which secret, from `config/mcp-secret-refs.json`: names only, `name: "*"` for a server given
//! a whole scope. Absent or unreadable, the MCP consumers are unknown, never "none".

use std::path::PathBuf;

use serde::Deserialize;
use vigie_core::{ConfigDir, Env, Error};

use super::Scope;

/// How an MCP server receives a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Via {
    Header,
    Env,
    Oauth,
}

impl Via {
    pub const fn name(self) -> &'static str {
        match self {
            Via::Header => "header",
            Via::Env => "env",
            Via::Oauth => "oauth",
        }
    }
}

/// One server's use of one secret, or of its whole scope (`name` `*`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Ref {
    pub server: String,
    pub scope: Scope,
    pub name: String,
    pub via: Via,
}

pub fn refs_path(env: &Env) -> Result<PathBuf, Error> {
    Ok(ConfigDir::resolve(env)?.path().join("mcp-secret-refs.json"))
}

/// The refs, or none when the file is absent or not of `Ref`'s shape.
pub fn read_refs(env: &Env) -> Option<Vec<Ref>> {
    let text = std::fs::read_to_string(refs_path(env).ok()?).ok()?;
    serde_json::from_str(&text).ok()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use vigie_core::Env;

    use super::{Scope, Via, read_refs};

    #[test]
    fn the_refs_are_read_from_the_config_dir_and_unknown_when_absent_or_malformed() {
        let dir = tempfile::tempdir().unwrap();
        let env = Env::empty().with("VIGIE_CONFIG_DIR", dir.path().to_string_lossy());
        assert_eq!(read_refs(&env), None);
        let file = dir.path().join("mcp-secret-refs.json");
        std::fs::write(&file, "{").unwrap();
        assert_eq!(read_refs(&env), None);
        std::fs::write(
            &file,
            r#"[{"server":"whatsapp","scope":"perso","name":"*","via":"header"}]"#,
        )
        .unwrap();
        let refs = read_refs(&env).unwrap();
        assert_eq!(
            (refs[0].server.as_str(), refs[0].scope, refs[0].via),
            ("whatsapp", Scope::Perso, Via::Header)
        );
        assert_eq!(Via::Oauth.name(), "oauth");
    }
}
