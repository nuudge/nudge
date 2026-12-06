use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{SystemTime, UNIX_EPOCH};

use super::app::LogEntry;

// Returns the markdown and the 1-based line of the last reply's heading (else the last
// line), or None when there is nothing to show.
pub(super) fn conversation_markdown(log: &[LogEntry], self_name: &str) -> Option<(String, usize)> {
    let mut lines: Vec<String> = Vec::new();
    let mut last_reply = None;
    let mut in_tools = false;
    for entry in log {
        let (heading, text) = match entry {
            LogEntry::User { text, sender, .. } => {
                let name = if sender.is_empty() { self_name } else { sender };
                (format!("## {name}"), text)
            }
            LogEntry::Assistant(text) => (String::from("## nudge"), text),
            LogEntry::ToolCall { name, summary, .. } => {
                if !in_tools && !lines.is_empty() {
                    lines.push(String::new());
                }
                let summary = summary.split_whitespace().collect::<Vec<_>>().join(" ");
                lines.push(format!("- {name}({summary})"));
                in_tools = true;
                continue;
            }
            _ => continue,
        };
        if !lines.is_empty() {
            lines.push(String::new());
        }
        if matches!(entry, LogEntry::Assistant(_)) {
            last_reply = Some(lines.len() + 1);
        }
        lines.push(heading);
        lines.push(String::new());
        lines.extend(text.trim_end().lines().map(String::from));
        in_tools = false;
    }
    if lines.is_empty() {
        return None;
    }
    let line = last_reply.unwrap_or(lines.len());
    Some((lines.join("\n") + "\n", line))
}

pub(super) enum Edited {
    Saved(String),
    // The editor exited non-zero; carries the message describing it.
    Cancelled(String),
}

// Opens `text` at `line` in the user's editor. The temp file is removed once the editor
// exits; on a zero exit its contents come back as `Saved`.
pub(super) async fn edit_in_editor(text: &str, line: usize, label: &str) -> Result<Edited, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path =
        std::env::temp_dir().join(format!("nudge-{label}-{}-{nanos}.md", std::process::id()));
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;

    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.trim().is_empty())
        .unwrap_or_else(|| fallback_editor(&std::env::var("PATH").unwrap_or_default()).into());
    // Through the shell so values with arguments (`nvim -R`, `code --wait`) work.
    let status = tokio::process::Command::new("sh")
        .arg("-c")
        .arg("$NUDGE_EDITOR \"$@\"")
        .arg("sh")
        .args(editor_args(&editor, &path.to_string_lossy(), line))
        .env("NUDGE_EDITOR", &editor)
        .status()
        .await;
    let result = match status {
        Ok(s) if s.success() => std::fs::read_to_string(&path)
            .map(Edited::Saved)
            .map_err(|e| format!("could not read {}: {e}", path.display())),
        Ok(s) => Ok(Edited::Cancelled(format!(
            "editor `{editor}` exited with {s}"
        ))),
        Err(e) => Err(format!("could not start editor `{editor}`: {e}")),
    };
    let _ = std::fs::remove_file(&path);
    result
}

// Files conventionally end in a newline that isn't part of the draft.
pub(super) fn draft_from_file(contents: String) -> String {
    match contents.strip_suffix('\n') {
        Some(stripped) => stripped.to_string(),
        None => contents,
    }
}

// `-nw` keeps a GUI Emacs inside the terminal. `vi` is the last resort even when absent,
// so a failure surfaces through the editor's exit status.
fn fallback_editor(path: &str) -> &'static str {
    [("nvim", "nvim"), ("vim", "vim"), ("emacs", "emacs -nw")]
        .into_iter()
        .find(|(bin, _)| std::env::split_paths(path).any(|dir| dir.join(bin).is_file()))
        .map_or("vi", |(_, cmd)| cmd)
}

// Arguments that open {path} at {line}, keyed by program name. GUI editors need their
// wait flag, or they return at once and the file is deleted before it's read.
const LINE_ARGS: &[(&str, &[&str])] = &[
    ("vi", &["+{line}", "{path}"]),
    ("vim", &["+{line}", "{path}"]),
    ("nvim", &["+{line}", "{path}"]),
    ("nano", &["+{line}", "{path}"]),
    ("emacs", &["+{line}", "{path}"]),
    ("code", &["--wait", "--goto", "{path}:{line}"]),
    ("subl", &["-w", "{path}:{line}"]),
];

fn editor_args(editor: &str, path: &str, line: usize) -> Vec<String> {
    let program = editor.split_whitespace().next().unwrap_or("");
    let program = program.rsplit('/').next().unwrap_or(program);
    let template: &[&str] = LINE_ARGS
        .iter()
        .find(|(name, _)| *name == program)
        .map_or(&["{path}"], |(_, args)| args);
    template
        .iter()
        .map(|a| {
            a.replace("{path}", path)
                .replace("{line}", &line.to_string())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::app::ToolOutcome;
    use super::*;

    fn user(text: &str, sender: &str) -> LogEntry {
        LogEntry::User {
            text: text.into(),
            sender: sender.into(),
            role: crate::core::SenderRole::Supervisor,
        }
    }

    fn tool(name: &str, summary: &str) -> LogEntry {
        LogEntry::ToolCall {
            id: "t".into(),
            name: name.into(),
            summary: summary.into(),
            result: Some(ToolOutcome {
                content: "output".into(),
                is_error: false,
            }),
        }
    }

    #[test]
    fn builds_markdown_and_points_at_the_last_reply() {
        let log = vec![
            user("fix the bug", ""),
            LogEntry::Thinking("hmm".into()),
            LogEntry::Assistant("Looking.".into()),
            tool("Read", "src/main.rs"),
            tool("Bash", "cargo\ntest"),
            LogEntry::Allow("Bash".into()),
            LogEntry::Usage {
                in_tokens: 1,
                out_tokens: 2,
                cache_write: 0,
                cache_read: 0,
            },
            LogEntry::Info("noise".into()),
            LogEntry::Assistant("Fixed:\n\n```rust\nlet x = 1;\n```\n".into()),
            user("thanks", "alice"),
        ];
        let (md, line) = conversation_markdown(&log, "bob").unwrap();
        assert_eq!(
            md,
            "## bob\n\nfix the bug\n\n## nudge\n\nLooking.\n\n- Read(src/main.rs)\n- Bash(cargo test)\n\n## nudge\n\nFixed:\n\n```rust\nlet x = 1;\n```\n\n## alice\n\nthanks\n"
        );
        assert_eq!(md.lines().nth(line - 1), Some("## nudge"));
        assert_eq!(line, 12);
    }

    #[test]
    fn without_a_reply_points_at_the_last_line() {
        let log = vec![user("one\ntwo", "bob")];
        let (md, line) = conversation_markdown(&log, "bob").unwrap();
        assert_eq!(md, "## bob\n\none\ntwo\n");
        assert_eq!(line, 4);
    }

    #[test]
    fn fallback_editor_takes_the_first_on_path_else_vi() {
        let root = std::env::temp_dir().join(format!("nudge-editor-test-{}", std::process::id()));
        let (empty, some) = (root.join("empty"), root.join("some"));
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::create_dir_all(&some).unwrap();
        for bin in ["vim", "emacs"] {
            std::fs::write(some.join(bin), "").unwrap();
        }
        let path =
            |dirs: &[&std::path::Path]| std::env::join_paths(dirs).unwrap().into_string().unwrap();

        assert_eq!(fallback_editor(&path(&[&empty])), "vi");
        assert_eq!(fallback_editor(&path(&[&empty, &some])), "vim");
        std::fs::remove_file(some.join("vim")).unwrap();
        assert_eq!(fallback_editor(&path(&[&some])), "emacs -nw");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn editor_args_jump_to_the_line_in_known_editors_only() {
        let args = |editor| editor_args(editor, "/tmp/v.md", 12);
        assert_eq!(args("nvim"), ["+12", "/tmp/v.md"]);
        assert_eq!(args("/usr/bin/vim -R"), ["+12", "/tmp/v.md"]);
        assert_eq!(args("emacs -nw"), ["+12", "/tmp/v.md"]);
        assert_eq!(args("code --wait"), ["--wait", "--goto", "/tmp/v.md:12"]);
        assert_eq!(args("subl"), ["-w", "/tmp/v.md:12"]);
        assert_eq!(args("hx"), ["/tmp/v.md"]);
    }

    #[test]
    fn draft_read_back_strips_exactly_one_trailing_newline() {
        assert_eq!(draft_from_file("fix it\n".into()), "fix it");
        assert_eq!(draft_from_file("fix it\n\n".into()), "fix it\n");
        assert_eq!(draft_from_file("fix it".into()), "fix it");
        assert_eq!(draft_from_file("\n".into()), "");
    }

    #[test]
    fn nothing_to_show_is_none() {
        let log = vec![LogEntry::Info("hi".into()), LogEntry::Blank];
        assert!(conversation_markdown(&log, "bob").is_none());
    }
}
