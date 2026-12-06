use crate::core::events::CommandInfo;

// Internal; the wire carries only the raw line, so the grammar lives in one place.
pub(super) enum Command {
    SetModel(String),
    // None = let the loop derive a name.
    Rename(Option<String>),
    Mcp(McpCommand),
    Peers,
    // Human-only.
    ConnectPeer(String),
    Auto,
    Yolo,
    ModelUsage,
    Unknown(String),
}

pub enum McpCommand {
    List,
    Load(String),
    Unload(String),
    Usage,
}

pub(super) fn parse(line: &str) -> Command {
    let line = line.trim();
    let mut parts = line.split_whitespace();
    match parts.next() {
        Some("/model") => match parts.next() {
            Some(id) => Command::SetModel(id.to_string()),
            None => Command::ModelUsage,
        },
        Some("/session-rename") => {
            let arg = line["/session-rename".len()..].trim();
            Command::Rename((!arg.is_empty()).then(|| arg.to_string()))
        }
        Some("/mcp") => Command::Mcp(match (parts.next(), parts.next()) {
            (None, _) => McpCommand::List,
            (Some("load"), Some(name)) => McpCommand::Load(name.to_string()),
            (Some("unload"), Some(name)) => McpCommand::Unload(name.to_string()),
            _ => McpCommand::Usage,
        }),
        Some("/peers") => Command::Peers,
        Some("/connect-peer") => {
            let arg = line["/connect-peer".len()..].trim();
            Command::ConnectPeer(arg.to_string())
        }
        Some("/auto") => Command::Auto,
        Some("/yolo") => Command::Yolo,
        _ => Command::Unknown(line.to_string()),
    }
}

// Auto and yolo mode pre-approve future permission prompts, so the broker only lets a
// client that may answer permission prompts issue them.
pub(crate) fn pre_approves_permissions(line: &str) -> bool {
    matches!(parse(line), Command::Auto | Command::Yolo)
}

// A bare `/connect-peer` gets a picker sent only to the controller that typed it, so
// the broker records who asked.
pub(crate) fn requests_session_picker(line: &str) -> bool {
    matches!(parse(line), Command::ConnectPeer(target) if target.is_empty())
}

pub fn command_catalog() -> Vec<CommandInfo> {
    vec![
        CommandInfo {
            name: "/model".into(),
            usage: "/model <id> — switch the API model".into(),
        },
        CommandInfo {
            name: "/session-rename".into(),
            usage: "/session-rename [name] — rename the session (bare = derive one)".into(),
        },
        CommandInfo {
            name: "/mcp".into(),
            usage: "/mcp [load|unload <name>] — list MCP servers, or load / unload one".into(),
        },
        CommandInfo {
            name: "/peers".into(),
            usage: "/peers — list held peer agents".into(),
        },
        CommandInfo {
            name: "/connect-peer".into(),
            usage: "/connect-peer [session id|name|pairing-code] — make another session a peer (bare = pick one)"
                .into(),
        },
        CommandInfo {
            name: "/auto".into(),
            usage: "/auto — toggle auto mode (delegate work to a supervised subagent)".into(),
        },
        CommandInfo {
            name: "/yolo".into(),
            usage: "/yolo — toggle yolo mode (your agent's tool calls run without asking)".into(),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_connect_peer_with_and_without_code() {
        match parse("/connect-peer nudge:abc123") {
            Command::ConnectPeer(code) => assert_eq!(code, "nudge:abc123"),
            _ => panic!("expected ConnectPeer with the code"),
        }
        match parse("/connect-peer") {
            Command::ConnectPeer(code) => assert!(code.is_empty()),
            _ => panic!("expected ConnectPeer with an empty code"),
        }
    }

    #[test]
    fn catalog_advertises_connect_peer() {
        assert!(command_catalog().iter().any(|c| c.name == "/connect-peer"));
    }

    #[test]
    fn only_auto_and_yolo_pre_approve_permissions() {
        assert!(matches!(parse("/auto"), Command::Auto));
        assert!(matches!(parse("/yolo"), Command::Yolo));
        assert!(pre_approves_permissions(" /auto "));
        assert!(pre_approves_permissions(" /yolo "));
        assert!(!pre_approves_permissions("/peers"));
        assert!(!pre_approves_permissions("/automate"));
        assert!(!pre_approves_permissions("/yolomode"));
        assert!(command_catalog().iter().any(|c| c.name == "/auto"));
        assert!(command_catalog().iter().any(|c| c.name == "/yolo"));
    }

    #[test]
    fn only_a_bare_connect_peer_requests_the_picker() {
        assert!(requests_session_picker(" /connect-peer  "));
        assert!(!requests_session_picker("/connect-peer worker"));
        assert!(!requests_session_picker("/peers"));
    }
}
