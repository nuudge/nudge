//! MCP client. Built-in and `.mcp.json` servers form one catalog; nothing
//! connects until a server is loaded mid-session, the only thing that changes
//! the tool surface after startup.

mod catalog;
mod config;
mod connect;
mod oauth;
mod registry;

pub use config::load_config;
pub use registry::{LOAD_TOOL_NAME, McpRegistry};
