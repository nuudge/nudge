use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};
use reqwest::header::{HeaderName, HeaderValue};
use serde::Deserialize;
use serde_json::Value;

const CONFIG_FILE: &str = ".mcp.json";

pub struct ServerSpec {
    pub name: String,
    /// Shown to the model in the `load_tool` schema.
    pub description: String,
    pub transport: Transport,
}

pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        auth: HttpAuth,
        /// Sent on MCP requests only, not on OAuth discovery or token requests.
        headers: HashMap<HeaderName, HeaderValue>,
    },
}

pub enum HttpAuth {
    /// Full `Authorization` header value, if any.
    Static(Option<String>),
    /// Empty `scopes` lets the server choose. No `client_id` ⇒ dynamic client
    /// registration (Google and others require a pre-registered client).
    OAuth {
        scopes: Vec<String>,
        client_id: Option<String>,
        client_secret: Option<String>,
    },
}

/// Matches Claude Code's `mcpServers` block for paste-compatibility. BTreeMap
/// keeps server order, and so the cached tool array, deterministic.
#[derive(Deserialize)]
struct ConfigFile {
    #[serde(rename = "mcpServers", default)]
    mcp_servers: BTreeMap<String, Value>,
}

/// `command` ⇒ stdio; `url` ⇒ remote HTTP.
#[derive(Deserialize)]
struct ServerEntry {
    description: Option<String>,
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    token: Option<String>,
    token_env: Option<String>,
    /// `"oauth"` runs the OAuth flow; anything else uses the static token.
    auth: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
    client_id: Option<String>,
    client_secret_env: Option<String>,
}

/// Reads `.mcp.json` in the nudge home, then in each directory from the root
/// down to `cwd`; a nearer file replaces same-named servers from farther ones.
/// A bad file or entry is reported and skipped; the rest still load.
pub fn load_config(cwd: &Path, nudge_home: Option<&Path>) -> (Vec<ServerSpec>, Vec<anyhow::Error>) {
    let mut paths: Vec<PathBuf> = nudge_home
        .map(|dir| dir.join(CONFIG_FILE))
        .into_iter()
        .collect();
    let mut ancestors: Vec<PathBuf> = cwd.ancestors().map(|d| d.join(CONFIG_FILE)).collect();
    ancestors.reverse();
    for path in ancestors {
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    let mut merged = BTreeMap::new();
    let mut errors = Vec::new();
    for path in paths {
        let entries = match load_file(&path) {
            Ok(entries) => entries,
            Err(e) => {
                errors.push(e.context(path.display().to_string()));
                continue;
            }
        };
        for entry in entries {
            match entry {
                Ok(spec) => {
                    merged.insert(spec.name.clone(), spec);
                }
                Err(e) => errors.push(e.context(path.display().to_string())),
            }
        }
    }
    (merged.into_values().collect(), errors)
}

/// The outer `Result` is the whole file; each inner one is a single entry.
fn load_file(path: &Path) -> Result<Vec<Result<ServerSpec>>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let cfg: ConfigFile = serde_json::from_str(&text)?;
    Ok(cfg
        .mcp_servers
        .into_iter()
        .map(|(name, raw)| {
            let entry = serde_json::from_value(raw).map_err(|e| anyhow!("server '{name}': {e}"))?;
            entry_to_spec(name, entry)
        })
        .collect())
}

fn entry_to_spec(name: String, e: ServerEntry) -> Result<ServerSpec> {
    // `url` wins if both are set.
    let transport = if let Some(url) = e.url {
        let headers = e
            .headers
            .iter()
            .map(|(k, v)| {
                let header = HeaderName::try_from(k.as_str())
                    .map_err(|err| anyhow!("server '{name}': invalid header name `{k}`: {err}"))?;
                let value = HeaderValue::try_from(v.as_str()).map_err(|err| {
                    anyhow!("server '{name}': invalid value for header `{k}`: {err}")
                })?;
                Ok((header, value))
            })
            .collect::<Result<_>>()?;
        let auth = if e.auth.as_deref() == Some("oauth") {
            let client_secret =
                match &e.client_secret_env {
                    Some(var) => Some(std::env::var(var).map_err(|_| {
                        anyhow!("server '{name}': client_secret_env `{var}` not set")
                    })?),
                    None => None,
                };
            HttpAuth::OAuth {
                scopes: e.scopes,
                client_id: e.client_id,
                client_secret,
            }
        } else {
            let token = match &e.token_env {
                Some(var) => Some(
                    std::env::var(var)
                        .map_err(|_| anyhow!("server '{name}': token_env `{var}` not set"))?,
                ),
                None => e.token,
            };
            HttpAuth::Static(token.map(|t| format!("Bearer {t}")))
        };
        Transport::Http { url, auth, headers }
    } else if let Some(command) = e.command {
        Transport::Stdio {
            command,
            args: e.args,
            env: e.env.into_iter().collect(),
        }
    } else {
        return Err(anyhow!(
            "server '{name}': set either `command` (stdio) or `url` (http)"
        ));
    };
    // The `load_tool` listing prefixes the name, so the fallback leaves it out.
    let description = e.description.unwrap_or_else(|| match &transport {
        Transport::Http { url, .. } => format!("MCP server at {url}"),
        Transport::Stdio { command, .. } => format!("MCP server ({command})"),
    });
    Ok(ServerSpec {
        name,
        description,
        transport,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;

    pub(in crate::coding::mcp) fn spec(entry: Value) -> Result<ServerSpec> {
        entry_to_spec("srv".into(), serde_json::from_value(entry).unwrap())
    }

    #[test]
    fn http_headers_are_parsed() {
        let s = spec(json!({
            "url": "https://example.com/mcp",
            "headers": { "X-Gitlab-Enabled-Mcp-Server-Toolsets": "core,orbit" }
        }))
        .unwrap();
        let Transport::Http { headers, .. } = s.transport else {
            panic!("expected http transport");
        };
        assert_eq!(headers.len(), 1);
        assert_eq!(
            headers[&HeaderName::from_static("x-gitlab-enabled-mcp-server-toolsets")],
            "core,orbit"
        );
    }

    #[test]
    fn invalid_header_name_is_rejected() {
        let err = spec(json!({
            "url": "https://example.com/mcp",
            "headers": { "Bad Name": "x" }
        }))
        .err()
        .unwrap();
        assert!(err.to_string().contains("server 'srv'"), "{err}");
        assert!(err.to_string().contains("Bad Name"), "{err}");
    }

    #[test]
    fn invalid_header_value_is_rejected() {
        let err = spec(json!({
            "url": "https://example.com/mcp",
            "headers": { "X-Ok": "line\nbreak" }
        }))
        .err()
        .unwrap();
        assert!(err.to_string().contains("server 'srv'"), "{err}");
        assert!(err.to_string().contains("X-Ok"), "{err}");
    }

    pub(in crate::coding::mcp) fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nudge-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_config(dir: &Path, servers: Value) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(CONFIG_FILE),
            json!({ "mcpServers": servers }).to_string(),
        )
        .unwrap();
    }

    fn by_name(specs: &[ServerSpec], name: &str) -> String {
        specs
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("no server {name}"))
            .description
            .clone()
    }

    #[test]
    fn nearer_config_overrides_farther_and_home() {
        let root = tmp();
        let home = root.join("home");
        let cwd = root.join("a/b");
        write_config(
            &home.join(".nudge"),
            json!({
                "only-home": { "command": "x", "description": "home" },
                "shared": { "command": "x", "description": "home" }
            }),
        );
        write_config(
            &root.join("a"),
            json!({
                "only-a": { "command": "x", "description": "a" },
                "shared": { "command": "x", "description": "a" }
            }),
        );
        write_config(
            &cwd,
            json!({ "shared": { "command": "x", "description": "b" } }),
        );

        let (specs, errors) = load_config(&cwd, Some(&home.join(".nudge")));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(by_name(&specs, "only-home"), "home");
        assert_eq!(by_name(&specs, "only-a"), "a");
        assert_eq!(by_name(&specs, "shared"), "b");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn nudge_home_as_cwd_is_read_once() {
        let root = tmp();
        let cwd = root.join(".nudge");
        write_config(&cwd, json!({ "bad": { "args": [] } }));

        let (_, errors) = load_config(&cwd, Some(&cwd));
        assert_eq!(errors.len(), 1, "{errors:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn malformed_file_is_reported_and_others_still_load() {
        let root = tmp();
        let cwd = root.join("a");
        write_config(&root, json!({ "outer": { "command": "x" } }));
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(cwd.join(CONFIG_FILE), "{ not json").unwrap();

        let (specs, errors) = load_config(&cwd, None);
        assert_eq!(errors.len(), 1, "{errors:?}");
        let msg = format!("{:#}", errors[0]);
        assert!(
            msg.contains(&cwd.join(CONFIG_FILE).display().to_string()),
            "{msg}"
        );
        assert!(specs.iter().any(|s| s.name == "outer"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn bad_entry_is_reported_and_its_file_still_loads() {
        let root = tmp();
        write_config(
            &root,
            json!({
                "good": { "command": "x" },
                "no-env": { "url": "https://example.com/mcp", "token_env": "NUDGE_TEST_UNSET_VAR" },
                "bad-type": { "command": "x", "args": "not-a-list" }
            }),
        );

        let (specs, errors) = load_config(&root, None);
        let msgs: Vec<String> = errors.iter().map(|e| format!("{e:#}")).collect();
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        let path = root.join(CONFIG_FILE).display().to_string();
        for (msg, name) in msgs.iter().zip(["bad-type", "no-env"]) {
            assert!(
                msg.starts_with(&format!("{path}: server '{name}'")),
                "{msg}"
            );
        }
        assert!(specs.iter().any(|s| s.name == "good"));
        assert!(
            !specs
                .iter()
                .any(|s| s.name == "no-env" || s.name == "bad-type")
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn missing_files_are_not_errors() {
        let root = tmp();
        let (specs, errors) = load_config(&root.join("nowhere"), Some(&root));
        assert!(errors.is_empty(), "{errors:?}");
        assert!(specs.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn description_falls_back_to_transport() {
        let http = spec(json!({ "url": "https://example.com/mcp" })).unwrap();
        assert_eq!(http.description, "MCP server at https://example.com/mcp");
        let stdio = spec(json!({ "command": "npx", "args": ["-y", "pkg"] })).unwrap();
        assert_eq!(stdio.description, "MCP server (npx)");
        let given = spec(json!({ "command": "npx", "description": "Docs search" })).unwrap();
        assert_eq!(given.description, "Docs search");
    }
}
