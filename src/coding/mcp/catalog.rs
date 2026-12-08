//! Built-in dormant servers, defined in code so the binary needs no shipped
//! config file.

use super::{ServerSpec, Transport};

pub(super) fn dormant_catalog() -> Vec<ServerSpec> {
    vec![ServerSpec {
        name: "everything".into(),
        description: Some(
            "MCP reference/test server: echo, add, long-running progress, \
                 sampling, and resource demos. Useful for exercising MCP itself."
                .into(),
        ),
        transport: Transport::Stdio {
            command: "npx".into(),
            args: vec![
                "-y".into(),
                "@modelcontextprotocol/server-everything".into(),
            ],
            env: Vec::new(),
        },
    }]
}
