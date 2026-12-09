use std::collections::{BTreeMap, HashMap};

use anyhow::{Result, anyhow};
use rmcp::{
    model::{CallToolRequestParams, Tool},
    service::{RoleClient, RunningService},
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::catalog;
use super::config::ServerSpec;
use super::connect::{connect_one, flatten_content, sanitize, tool_to_schema};
use crate::core::AgentEvent;

/// The API restricts tool names to `^[a-zA-Z0-9_-]{1,64}$`, so no `.` or `/`.
const SEP: &str = "__";

pub const LOAD_TOOL_NAME: &str = "load_tool";

pub(super) type Client = RunningService<RoleClient, ()>;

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::mcp::config::tests::{spec, tmp};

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
}
