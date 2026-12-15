//! `config/mcp.json`, read for the HTTP servers MCP OAuth logs in to: the servers are `mcpServers`, or `servers` when
//! `mcpServers` is absent or empty. An entry with `url` (and no `command`, or `type: "http"`) is a Streamable HTTP
//! server; `enabled: false`, a stdio entry and any other `type` (`sse`) are skipped. Values are read as written: no
//! `${VAR}` replacement, no `!cmd` header.

use std::path::Path;

use serde_json::{Map, Value};

/// An HTTP entry's `oauth` object: the client an MCP OAuth login uses. `clientId` is a client registered by hand that
/// lists Vigie's redirect URI (without one, Vigie registers its own, which a server with no dynamic registration, like
/// Slack's, refuses); `clientSecret` is its secret as written (a `!cmd` runs at login), and `scopes` what the login asks
/// for (without any, the server's own list).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpOAuth {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub scopes: Vec<String>,
}

/// One HTTP server of `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpServer {
    pub name: String,
    pub url: String,
    /// Whether the entry sends an `Authorization` header of its own, so it needs no login.
    pub authorized: bool,
    pub oauth: Option<McpOAuth>,
}

/// The HTTP servers of the `mcp.json` at `file`, in the file's order. A missing file, a file that is not JSON, and an
/// entry that is no HTTP server are no server.
pub fn http_servers(file: &Path) -> Vec<HttpServer> {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    ["mcpServers", "servers"]
        .iter()
        .filter_map(|key| parsed.get(*key)?.as_object())
        .find(|servers| !servers.is_empty())
        .into_iter()
        .flatten()
        .filter_map(|(name, entry)| http_server(name, entry.as_object()?))
        .collect()
}

/// One entry of `mcpServers`: `None` when disabled or not an HTTP server.
fn http_server(name: &str, entry: &Map<String, Value>) -> Option<HttpServer> {
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let kind = entry.get("type").and_then(Value::as_str);
    let command = entry.get("command").and_then(Value::as_str);
    let url = entry.get("url").and_then(Value::as_str);
    let ((Some("http"), _, Some(url)) | (None, None, Some(url))) = (kind, command, url) else {
        return None;
    };
    let authorized = entry
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| {
            headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        });
    Some(HttpServer {
        name: name.to_owned(),
        url: url.to_owned(),
        authorized,
        oauth: entry.get("oauth").and_then(Value::as_object).map(oauth_of),
    })
}

fn oauth_of(object: &Map<String, Value>) -> McpOAuth {
    McpOAuth {
        client_id: object
            .get("clientId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        client_secret: object
            .get("clientSecret")
            .and_then(Value::as_str)
            .map(str::to_owned),
        scopes: object
            .get("scopes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use serde_json::json;

    use super::{HttpServer, McpOAuth, http_servers};

    fn load(content: &str) -> Vec<HttpServer> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("mcp.json");
        std::fs::write(&file, content).unwrap();
        http_servers(&file)
    }

    #[test]
    fn entries_pick_the_http_servers_and_skip_what_is_not_one() {
        let servers = load(
            &json!({"mcpServers": {
                "s": {"command": "srv", "args": ["-x"]},
                "h": {"type": "http", "url": "http://h", "headers": {"A": "!echo a"}, "oauth": {"clientId": "c", "clientSecret": "!pass show c", "scopes": ["a:read", 7, "b:write"]}},
                "bare": {"url": "http://b", "headers": {"authorization": "Bearer x"}},
                "off": {"url": "http://off", "enabled": false},
                "old": {"type": "sse", "url": "http://s"},
                "both": {"command": "x", "url": "http://both"},
                "none": {"type": "http"},
            }})
            .to_string(),
        );
        assert_eq!(
            servers,
            [
                HttpServer {
                    name: "h".to_owned(),
                    url: "http://h".to_owned(),
                    authorized: false,
                    oauth: Some(McpOAuth {
                        client_id: Some("c".to_owned()),
                        client_secret: Some("!pass show c".to_owned()),
                        scopes: vec!["a:read".to_owned(), "b:write".to_owned()],
                    }),
                },
                HttpServer {
                    name: "bare".to_owned(),
                    url: "http://b".to_owned(),
                    authorized: true,
                    oauth: None,
                },
            ]
        );
    }

    #[test]
    fn servers_is_read_when_mcp_servers_is_absent_or_empty() {
        let only = load(&json!({"servers": {"a": {"url": "http://a"}}}).to_string());
        assert_eq!(only[0].name, "a");
        let empty =
            load(&json!({"mcpServers": {}, "servers": {"a": {"url": "http://a"}}}).to_string());
        assert_eq!(empty[0].name, "a");
    }

    #[test]
    fn a_missing_file_and_a_broken_one_are_no_server() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(http_servers(&dir.path().join("mcp.json")), []);
        assert_eq!(load("{nope"), []);
    }

    #[test]
    fn an_authorization_command_counts_as_the_entrys_own() {
        let servers = load(
            &json!({"mcpServers": {
                "theirs": {"type": "http", "url": "http://t", "headers": {"Authorization": "!sops -d token.enc"}},
                "oauth": {"type": "http", "url": "http://o", "oauth": {}},
            }})
            .to_string(),
        );
        assert_eq!(
            servers
                .iter()
                .map(|s| (s.name.as_str(), s.authorized, s.oauth.is_some()))
                .collect::<Vec<_>>(),
            [("theirs", true, false), ("oauth", false, true)]
        );
    }
}
