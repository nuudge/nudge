use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Result, anyhow};
use rmcp::{
    model::{CallToolRequestParams, Tool},
    service::{RoleClient, RunningService},
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::catalog;
use super::config::ServerSpec;
use super::connect::{connect_one, flatten_content, sanitize, tool_to_schema};
use crate::core::{AgentEvent, McpControl, McpServerInfo};

/// The API restricts tool names to `^[a-zA-Z0-9_-]{1,64}$`, so no `.` or `/`.
const SEP: &str = "__";

pub const LOAD_TOOL_NAME: &str = "load_tool";

// A tool call can't be broken by max_iterations; dropping the call on overrun leaves the
// service usable (rmcp discards the late response).
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

pub(super) type Client = RunningService<RoleClient, ()>;

struct ServerConn {
    // Shared with in-flight calls, so an unload lets them finish; the last drop closes
    // the transport / kills the child.
    client: Arc<Client>,
    schemas: Vec<Value>,
}

struct Route {
    /// A name key, not an index, so unloading a server doesn't invalidate other routes.
    server: String,
    /// Un-namespaced tool name on the server.
    tool: String,
    read_only: bool,
}

struct Registry {
    servers: BTreeMap<String, ServerConn>,
    /// Keyed by namespaced tool name.
    routes: HashMap<String, Route>,
    available: BTreeMap<String, Arc<ServerSpec>>,
    /// Connecting now. A second load of the same server waits on this for the first
    /// one's outcome instead of connecting again.
    loading: HashMap<String, watch::Receiver<Option<LoadOutcome>>>,
}

// The error as text, so every waiter gets the same message.
type LoadOutcome = std::result::Result<usize, String>;

// Clears the `loading` entry if the connecting load is dropped mid-connect; the dropped
// sender then tells waiters it was cancelled.
struct Connecting<'a> {
    registry: &'a McpRegistry,
    name: &'a str,
    armed: bool,
}

impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.registry.lock().loading.remove(self.name);
        }
    }
}

/// One registry shared by the loop (tool calls, `load_tool`) and the control plane
/// (`/mcp`). The lock is never held across an await, so neither waits on the other's
/// connects or calls.
#[derive(Clone)]
pub struct McpRegistry {
    inner: Arc<Mutex<Registry>>,
}

impl McpRegistry {
    /// Connects nothing; a config server replaces a built-in of the same name.
    pub fn new(config: Vec<ServerSpec>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Registry {
                servers: BTreeMap::new(),
                routes: HashMap::new(),
                available: catalog::dormant_catalog()
                    .into_iter()
                    .chain(config)
                    .map(|s| (s.name.clone(), Arc::new(s)))
                    .collect(),
                loading: HashMap::new(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.inner.lock().unwrap()
    }

    /// `notify` carries an OAuth authorize URL out to the TUI. A load racing one that's
    /// already connecting shares its outcome.
    pub async fn load(&self, name: &str, notify: &mpsc::Sender<AgentEvent>) -> Result<usize> {
        let started = {
            let mut reg = self.lock();
            if reg.servers.contains_key(name) {
                return Err(anyhow!("server '{name}' is already loaded"));
            }
            match reg.loading.get(name) {
                Some(outcome) => Err(outcome.clone()),
                None => {
                    let spec = reg
                        .available
                        .get(name)
                        .cloned()
                        .ok_or_else(|| anyhow!("no MCP server named '{name}'"))?;
                    let (published, outcome) = watch::channel(None);
                    reg.loading.insert(name.to_string(), outcome);
                    Ok((spec, published))
                }
            }
        };
        let (spec, published) = match started {
            Ok(started) => started,
            Err(outcome) => return Self::wait_for(outcome, name).await,
        };
        let mut connecting = Connecting {
            registry: self,
            name,
            armed: true,
        };
        let connected = connect_one(&spec, notify).await;
        let outcome = {
            let mut reg = self.lock();
            connecting.armed = false;
            reg.loading.remove(name);
            connected
                .map(|(client, tools)| reg.register(name, client, &tools))
                .map_err(|e| format!("{e:#}"))
        };
        published.send_replace(Some(outcome.clone()));
        outcome.map_err(|e| anyhow!(e))
    }

    async fn wait_for(
        mut outcome: watch::Receiver<Option<LoadOutcome>>,
        name: &str,
    ) -> Result<usize> {
        match outcome.wait_for(Option::is_some).await {
            Ok(done) => done.clone().unwrap().map_err(|e| anyhow!(e)),
            Err(_) => Err(anyhow!("loading '{name}' was cancelled")),
        }
    }

    pub fn unload(&self, name: &str) -> Result<()> {
        let mut reg = self.lock();
        if reg.servers.remove(name).is_none() {
            return Err(anyhow!("server '{name}' is not loaded"));
        }
        reg.routes.retain(|_, r| r.server != name);
        Ok(())
    }

    pub fn status_lines(&self) -> Vec<String> {
        let reg = self.lock();
        let mut lines = Vec::new();
        for (name, conn) in &reg.servers {
            lines.push(format!("  {name} — loaded ({} tools)", conn.schemas.len()));
        }
        for name in reg.available.keys() {
            if !reg.servers.contains_key(name) {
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
        let reg = self.lock();
        reg.available
            .iter()
            .map(|(name, spec)| {
                (
                    name.clone(),
                    Some(spec.description.clone()),
                    reg.servers.contains_key(name),
                )
            })
            .collect()
    }

    /// Byte-stable across the session (built from the fixed, sorted `available`
    /// map, not `servers`), so it stays in the cached tool prefix.
    pub fn load_tool_schema(&self) -> Option<Value> {
        let reg = self.lock();
        if reg.available.is_empty() {
            return None;
        }
        let mut listing = String::new();
        for (name, spec) in &reg.available {
            listing.push_str(&format!("\n- {name}: {}", spec.description));
        }
        Some(json!({
            "name": LOAD_TOOL_NAME,
            "description": format!(
                "Connect a dormant MCP server so its tools become callable. Use \
                 this when the task needs a capability the current tools don't \
                 cover but one of the dormant servers below provides — loading is \
                 cheap and keeps unused tools out of context until needed. The \
                 server's tools appear in your tool list from your next response; call \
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
        self.lock()
            .servers
            .values()
            .flat_map(|s| s.schemas.iter().cloned())
            .collect()
    }

    pub fn is_mcp_tool(&self, name: &str) -> bool {
        self.lock().routes.contains_key(name)
    }

    /// `readOnlyHint` comes from an untrusted server, which could under-report a
    /// destructive tool; unhinted tools gate.
    pub fn requires_permission(&self, name: &str) -> bool {
        self.lock()
            .routes
            .get(name)
            .map(|r| !r.read_only)
            .unwrap_or(true)
    }

    /// An `is_error` result returns `Err` so it flows through the tool_result error path.
    pub async fn call(&self, name: &str, input: &Value) -> Result<String> {
        self.call_within(name, input, CALL_TIMEOUT).await
    }

    async fn call_within(&self, name: &str, input: &Value, deadline: Duration) -> Result<String> {
        let (client, server, tool) = {
            let reg = self.lock();
            let route = reg
                .routes
                .get(name)
                .ok_or_else(|| anyhow!("unknown MCP tool: {name}"))?;
            let conn = reg
                .servers
                .get(&route.server)
                .ok_or_else(|| anyhow!("MCP tool '{name}' routes to a disconnected server"))?;
            (
                conn.client.clone(),
                route.server.clone(),
                route.tool.clone(),
            )
        };
        let args = input.as_object().cloned().unwrap_or_default();
        // `RunningService::call_tool`, not `Peer::call_tool`: only the former drives MRTR rounds.
        let call = client.call_tool(CallToolRequestParams::new(tool.clone()).with_arguments(args));
        let result = tokio::time::timeout(deadline, call).await.map_err(|_| {
            anyhow!(
                "MCP server '{server}' did not answer tool '{tool}' within {}s",
                deadline.as_secs()
            )
        })??;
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

impl McpControl for McpRegistry {
    fn catalog(&self) -> Vec<McpServerInfo> {
        self.catalog()
            .into_iter()
            .map(|(name, description, loaded)| McpServerInfo {
                name,
                description,
                loaded,
            })
            .collect()
    }

    fn status(&self) -> String {
        format!("[mcp] servers:\n{}", self.status_lines().join("\n"))
    }

    fn unload(&self, name: &str) -> String {
        match McpRegistry::unload(self, name) {
            Ok(()) => format!("[mcp] unloaded '{name}'"),
            Err(e) => format!("[mcp] unload '{name}' failed: {e:#}"),
        }
    }

    fn load(
        &self,
        name: String,
        notify: mpsc::Sender<AgentEvent>,
    ) -> Pin<Box<dyn Future<Output = String> + Send>> {
        let registry = self.clone();
        Box::pin(async move {
            match registry.load(&name, &notify).await {
                Ok(n) => format!(
                    "[mcp] loaded '{name}' ({n} tools) — available from the agent's next request"
                ),
                Err(e) => format!("[mcp] load '{name}' failed: {e:#}"),
            }
        })
    }
}

impl Registry {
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
        self.servers.insert(
            name.to_string(),
            ServerConn {
                client: Arc::new(client),
                schemas,
            },
        );
        tools.len()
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

// A minimal stdio MCP server named `srv` with one tool, `srv__wait`, whose call answers
// only once the `gate` file exists. It logs `started` and each `called` to `log`.
#[cfg(test)]
pub(crate) mod fake {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::json;

    use crate::coding::mcp::config::{ServerSpec, tests::spec};

    const SCRIPT: &str = r#"echo started >> "$STARTS"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      v=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"0"}}}\n' "$id" "$v" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"wait","description":"waits for the gate","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      echo called >> "$STARTS"
      while [ ! -e "$GATE" ]; do sleep 0.02; done
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"done"}]}}\n' "$id" ;;
  esac
done"#;

    pub(crate) fn server(gate: &Path, log: &Path) -> ServerSpec {
        spec(json!({
            "command": "sh",
            "args": ["-c", SCRIPT],
            "env": { "GATE": gate.display().to_string(), "STARTS": log.display().to_string() }
        }))
        .unwrap()
    }

    pub(crate) fn count(log: &Path, entry: &str) -> usize {
        std::fs::read_to_string(log).map_or(0, |s| s.lines().filter(|l| *l == entry).count())
    }

    pub(crate) async fn until_called(log: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while count(log, "called") == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the tool call never reached the server");
    }
}

#[cfg(test)]
mod shared_tests {
    use std::time::Duration;

    use super::*;
    use crate::coding::mcp::config::tests::{spec, tmp};

    async fn loaded(dir: &std::path::Path) -> McpRegistry {
        let reg = McpRegistry::new(vec![fake::server(&dir.join("gate"), &dir.join("log"))]);
        let (notify, _) = mpsc::channel(8);
        reg.load("srv", &notify).await.unwrap();
        reg
    }

    // The lock is released for the call, so the registry answers while a call is out,
    // and an unload lets that call finish on its server.
    #[tokio::test]
    async fn an_in_flight_call_blocks_nothing_and_survives_an_unload() {
        let dir = tmp();
        let reg = loaded(&dir).await;
        let call = tokio::spawn({
            let reg = reg.clone();
            async move { reg.call("srv__wait", &json!({})).await }
        });
        fake::until_called(&dir.join("log")).await;

        tokio::time::timeout(Duration::from_secs(1), async {
            assert!(reg.status_lines()[0].contains("srv — loaded"));
            reg.unload("srv").unwrap();
        })
        .await
        .expect("the registry waited on the in-flight call");
        assert!(
            reg.loaded_schemas().is_empty(),
            "gone from the next request"
        );
        assert!(!reg.is_mcp_tool("srv__wait"));

        std::fs::write(dir.join("gate"), "").unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .expect("the in-flight call never finished")
            .unwrap();
        assert_eq!(out.unwrap(), "done");
        std::fs::remove_dir_all(&dir).ok();
    }

    // The server stays usable: once it answers again, the next call goes through.
    #[tokio::test]
    async fn a_hung_call_times_out_naming_server_and_tool() {
        let dir = tmp();
        let reg = loaded(&dir).await;
        let started = std::time::Instant::now();
        let err = reg
            .call_within("srv__wait", &json!({}), Duration::from_millis(300))
            .await
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            err.contains("'srv'") && err.contains("'wait'") && err.contains("did not answer"),
            "{err}"
        );

        std::fs::write(dir.join("gate"), "").unwrap();
        let out = tokio::time::timeout(Duration::from_secs(5), reg.call("srv__wait", &json!({})))
            .await
            .expect("the service was wedged by the dropped call");
        assert_eq!(out.unwrap(), "done");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn concurrent_loads_of_one_server_connect_once() {
        let dir = tmp();
        let reg = McpRegistry::new(vec![fake::server(&dir.join("gate"), &dir.join("log"))]);
        let (notify, _) = mpsc::channel(8);
        let (a, b) = tokio::join!(reg.load("srv", &notify), reg.load("srv", &notify));
        assert_eq!(a.unwrap(), 1);
        assert_eq!(b.unwrap(), 1, "the second load shares the first's outcome");
        assert_eq!(fake::count(&dir.join("log"), "started"), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    // A server that exits at once, so its handshake fails.
    fn dead_server(log: &std::path::Path) -> ServerSpec {
        spec(json!({
            "command": "sh",
            "args": ["-c", format!("echo started >> {}", log.display())]
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn a_failed_connect_gives_the_waiter_the_same_error() {
        let dir = tmp();
        let reg = McpRegistry::new(vec![dead_server(&dir.join("log"))]);
        let (notify, _) = mpsc::channel(8);
        let (a, b) = tokio::join!(reg.load("srv", &notify), reg.load("srv", &notify));
        let (a, b) = (a.unwrap_err().to_string(), b.unwrap_err().to_string());
        assert_eq!(a, b);
        assert_eq!(fake::count(&dir.join("log"), "started"), 1);
        assert!(reg.lock().loading.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    // The connecting load can be dropped (e.g. at shutdown); a waiter must not hang.
    #[tokio::test]
    async fn a_dropped_connect_tells_the_waiter_it_was_cancelled() {
        let dir = tmp();
        let reg = McpRegistry::new(vec![fake::server(&dir.join("gate"), &dir.join("log"))]);
        let (notify, _) = mpsc::channel(8);
        let mut first = Box::pin(reg.load("srv", &notify));
        assert!(futures::poll!(&mut first).is_pending());
        let mut second = Box::pin(reg.load("srv", &notify));
        assert!(
            futures::poll!(&mut second).is_pending(),
            "it waits on the first"
        );

        drop(first);
        assert!(reg.lock().loading.is_empty());
        let err = tokio::time::timeout(Duration::from_secs(5), second)
            .await
            .expect("the waiter hung")
            .unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn load_and_unload_change_the_tool_list() {
        let dir = tmp();
        let reg = McpRegistry::new(vec![fake::server(&dir.join("gate"), &dir.join("log"))]);
        assert!(reg.loaded_schemas().is_empty());
        let (notify, _) = mpsc::channel(8);
        reg.load("srv", &notify).await.unwrap();
        let names: Vec<_> = reg
            .loaded_schemas()
            .iter()
            .map(|s| s["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["srv__wait"]);
        reg.unload("srv").unwrap();
        assert!(reg.loaded_schemas().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
