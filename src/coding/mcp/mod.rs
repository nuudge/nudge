//! MCP client. Built-in and `.mcp.json` servers form one catalog; nothing
//! connects until a server is loaded mid-session, the only thing that changes
//! the tool surface after startup.

mod catalog;
mod oauth;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Result, anyhow};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ContentBlock, Tool},
    service::{RoleClient, RunningService},
    transport::{
        ConfigureCommandExt, StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;

use crate::core::AgentEvent;

/// The API restricts tool names to `^[a-zA-Z0-9_-]{1,64}$`, so no `.` or `/`.
const SEP: &str = "__";

const CONFIG_FILE: &str = ".mcp.json";

pub const LOAD_TOOL_NAME: &str = "load_tool";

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

/// Reads `~/.nudge/.mcp.json`, then `.mcp.json` in each directory from the root
/// down to `cwd`; a nearer file replaces same-named servers from farther ones.
/// A bad file or entry is reported and skipped; the rest still load.
pub fn load_config(cwd: &Path, home: Option<&Path>) -> (Vec<ServerSpec>, Vec<anyhow::Error>) {
    let mut paths: Vec<PathBuf> = home
        .map(|h| h.join(".nudge").join(CONFIG_FILE))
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

type Client = RunningService<RoleClient, ()>;

struct ServerConn {
    client: Client,
    schemas: Vec<Value>,
}

struct Route {
    /// A name key, not an index, so unloading a server doesn't invalidate other routes.
    server: String,
    /// Un-namespaced tool name on the server.
    tool: String,
    read_only: bool,
}

pub struct McpRegistry {
    servers: BTreeMap<String, ServerConn>,
    /// Keyed by namespaced tool name.
    routes: HashMap<String, Route>,
    available: BTreeMap<String, ServerSpec>,
}

impl McpRegistry {
    /// Connects nothing; a config server replaces a built-in of the same name.
    pub fn new(config: Vec<ServerSpec>) -> Self {
        Self {
            servers: BTreeMap::new(),
            routes: HashMap::new(),
            available: catalog::dormant_catalog()
                .into_iter()
                .chain(config)
                .map(|s| (s.name.clone(), s))
                .collect(),
        }
    }

    fn register(&mut self, name: &str, client: Client, tools: &[Tool]) -> usize {
        let prefix = sanitize(name);
        let mut schemas = Vec::with_capacity(tools.len());
        for tool in tools {
            let orig = tool.name.to_string();
            let namespaced = format!("{prefix}{SEP}{}", sanitize(&orig));
            let read_only = tool
                .annotations
                .as_ref()
                .and_then(|a| a.read_only_hint)
                .unwrap_or(false);
            self.routes.insert(
                namespaced.clone(),
                Route {
                    server: name.to_string(),
                    tool: orig,
                    read_only,
                },
            );
            schemas.push(tool_to_schema(&namespaced, tool));
        }
        self.servers
            .insert(name.to_string(), ServerConn { client, schemas });
        tools.len()
    }

    /// `notify` carries an OAuth authorize URL out to the TUI.
    pub async fn load(&mut self, name: &str, notify: &mpsc::Sender<AgentEvent>) -> Result<usize> {
        if self.servers.contains_key(name) {
            return Err(anyhow!("server '{name}' is already loaded"));
        }
        // Scope the catalog borrow so it ends before the `&mut self` register.
        let (client, tools) = {
            let spec = self
                .available
                .get(name)
                .ok_or_else(|| anyhow!("no MCP server named '{name}'"))?;
            connect_one(spec, notify).await?
        };
        Ok(self.register(name, client, &tools))
    }

    pub fn unload(&mut self, name: &str) -> Result<()> {
        // Drop closes the transport / kills the child.
        if self.servers.remove(name).is_none() {
            return Err(anyhow!("server '{name}' is not loaded"));
        }
        self.routes.retain(|_, r| r.server != name);
        Ok(())
    }

    pub fn status_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (name, conn) in &self.servers {
            lines.push(format!("  {name} — loaded ({} tools)", conn.schemas.len()));
        }
        for name in self.available.keys() {
            if !self.servers.contains_key(name) {
                lines.push(format!("  {name} — available"));
            }
        }
        if lines.is_empty() {
            lines.push("  (no MCP servers)".into());
        }
        lines
    }

    /// `(name, description, loaded)`, in stable order so clients render a steady menu.
    pub fn catalog(&self) -> Vec<(String, Option<String>, bool)> {
        self.available
            .iter()
            .map(|(name, spec)| {
                (
                    name.clone(),
                    Some(spec.description.clone()),
                    self.servers.contains_key(name),
                )
            })
            .collect()
    }

    /// Byte-stable across the session (built from the fixed, sorted `available`
    /// map, not `servers`), so it stays in the cached tool prefix.
    pub fn load_tool_schema(&self) -> Option<Value> {
        if self.available.is_empty() {
            return None;
        }
        let mut listing = String::new();
        for (name, spec) in &self.available {
            listing.push_str(&format!("\n- {name}: {}", spec.description));
        }
        Some(json!({
            "name": LOAD_TOOL_NAME,
            "description": format!(
                "Connect a dormant MCP server so its tools become callable. Use \
                 this when the task needs a capability the current tools don't \
                 cover but one of the dormant servers below provides — loading is \
                 cheap and keeps unused tools out of context until needed. The \
                 server's tools appear in your tool list on your next turn; call \
                 them then. Loading may require a one-time interactive \
                 authorization. Available dormant servers:{listing}"
            ),
            "input_schema": {
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Name of a dormant server listed in this tool's description."
                    }
                },
                "required": ["server"]
            }
        }))
    }

    pub fn loaded_schemas(&self) -> Vec<Value> {
        self.servers
            .values()
            .flat_map(|s| s.schemas.iter().cloned())
            .collect()
    }

    pub fn is_mcp_tool(&self, name: &str) -> bool {
        self.routes.contains_key(name)
    }

    /// `readOnlyHint` comes from an untrusted server, which could under-report a
    /// destructive tool; unhinted tools gate.
    pub fn requires_permission(&self, name: &str) -> bool {
        self.routes.get(name).map(|r| !r.read_only).unwrap_or(true)
    }

    /// An `is_error` result returns `Err` so it flows through the tool_result error path.
    pub async fn call(&self, name: &str, input: &Value) -> Result<String> {
        let route = self
            .routes
            .get(name)
            .ok_or_else(|| anyhow!("unknown MCP tool: {name}"))?;
        let args = input.as_object().cloned().unwrap_or_default();
        let conn = self
            .servers
            .get(&route.server)
            .ok_or_else(|| anyhow!("MCP tool '{name}' routes to a disconnected server"))?;
        let result = conn
            .client
            .call_tool(CallToolRequestParams::new(route.tool.clone()).with_arguments(args))
            .await?;
        let text = flatten_content(&result.content);
        if result.is_error.unwrap_or(false) {
            Err(anyhow!(if text.is_empty() {
                "MCP tool returned an error".to_string()
            } else {
                text
            }))
        } else {
            Ok(text)
        }
    }
}

async fn connect_one(
    spec: &ServerSpec,
    notify: &mpsc::Sender<AgentEvent>,
) -> Result<(Client, Vec<Tool>)> {
    let client = match &spec.transport {
        Transport::Stdio { command, args, env } => {
            let cmd = Command::new(command).configure(|c| {
                for a in args {
                    c.arg(a);
                }
                for (k, v) in env {
                    c.env(k, v);
                }
            });
            // Inherited stderr would draw over the TUI.
            let (proc, stderr) = TokioChildProcess::builder(cmd)
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(stderr) = stderr {
                let name = spec.name.clone();
                tokio::spawn(async move { forward_stderr(&name, stderr).await });
            }
            ().serve(proc).await?
        }
        Transport::Http { url, auth, headers } => match auth {
            HttpAuth::Static(auth_header) => {
                let mut config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers.clone());
                config.auth_header = auth_header.clone();
                ().serve(StreamableHttpClientTransport::from_config(config))
                    .await?
            }
            HttpAuth::OAuth {
                scopes,
                client_id,
                client_secret,
            } => {
                let transport = oauth::authorized_transport(
                    &spec.name,
                    url,
                    headers,
                    scopes,
                    client_id.as_deref(),
                    client_secret.as_deref(),
                    notify,
                )
                .await?;
                ().serve(transport).await?
            }
        },
    };
    let tools = client.list_all_tools().await?;
    Ok((client, tools))
}

/// Drains to EOF so a chatty server never blocks on a full pipe; bytes, not
/// `lines()`, so non-UTF-8 output can't stop the drain.
async fn forward_stderr(server: &str, stderr: impl AsyncRead + Unpin) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    while let Ok(n) = reader.read_until(b'\n', &mut line).await
        && n > 0
    {
        let text = String::from_utf8_lossy(&line);
        tracing::info!(server, "stderr: {}", text.trim_end());
        line.clear();
    }
}

fn tool_to_schema(namespaced: &str, tool: &Tool) -> Value {
    json!({
        "name": namespaced,
        "description": tool.description.as_deref().unwrap_or(""),
        "input_schema": Value::Object((*tool.input_schema).clone()),
    })
}

fn flatten_content(content: &[ContentBlock]) -> String {
    content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(entry: Value) -> Result<ServerSpec> {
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

    fn tmp() -> PathBuf {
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

        let (specs, errors) = load_config(&cwd, Some(&home));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(by_name(&specs, "only-home"), "home");
        assert_eq!(by_name(&specs, "only-a"), "a");
        assert_eq!(by_name(&specs, "shared"), "b");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn home_nudge_dir_as_cwd_is_read_once() {
        let root = tmp();
        let cwd = root.join(".nudge");
        write_config(&cwd, json!({ "bad": { "args": [] } }));

        let (_, errors) = load_config(&cwd, Some(&root));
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

    #[test]
    fn config_server_overrides_builtin() {
        let mut s = spec(json!({ "command": "mine", "description": "my everything" })).unwrap();
        s.name = "everything".into();
        let reg = McpRegistry::new(vec![s]);
        let entry = reg
            .catalog()
            .into_iter()
            .find(|(n, ..)| n == "everything")
            .unwrap();
        assert_eq!(entry.1.as_deref(), Some("my everything"));
    }

    #[test]
    fn new_connects_nothing_and_lists_every_server() {
        let root = tmp();
        let marker = root.join("spawned");
        let s = spec(json!({
            "command": "sh",
            "args": ["-c", format!("touch {}", marker.display())]
        }))
        .unwrap();
        let reg = McpRegistry::new(vec![s]);

        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!marker.exists(), "a server was launched at startup");
        assert!(reg.loaded_schemas().is_empty());
        assert!(reg.catalog().iter().all(|(.., loaded)| !loaded));
        let desc = reg.load_tool_schema().unwrap()["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(desc.contains("- srv: MCP server (sh)"), "{desc}");
        assert!(desc.contains("- everything: "), "{desc}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[derive(Clone, Default)]
    struct Captured(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn forward_stderr_drains_a_full_pipe_into_the_log() {
        let captured = Captured::default();
        let writer = captured.clone();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .finish(),
        );
        // ~120 KB overflows the pipe buffer, so the child only exits if it is drained.
        let script = r#"printf 'bad \377 byte\n' >&2
            i=0; while [ $i -lt 2000 ]; do
              echo "line $i padding padding padding padding padding" >&2; i=$((i+1))
            done
            printf 'no newline' >&2"#;
        let mut child = Command::new("sh")
            .args(["-c", script])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            forward_stderr("srv", stderr).await;
            child.wait().await.unwrap();
        })
        .await
        .expect("stderr was not drained");

        let log = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        assert_eq!(log.matches("server=\"srv\"").count(), 2002, "{log}");
        assert!(log.contains("stderr: bad \u{FFFD} byte"));
        assert!(log.contains("stderr: line 1999 padding"));
        assert!(log.contains("stderr: no newline"));
    }
}
