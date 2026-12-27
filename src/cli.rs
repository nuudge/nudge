use clap::{Parser, ValueEnum};
use std::time::Duration;

/// Thinking display mode.
#[derive(Clone, ValueEnum)]
pub enum Thinking {
    /// See Claude's reasoning in the TUI.
    Summarized,
    /// No thinking text (signature only); faster TTFT, same cost.
    Omitted,
}

impl Thinking {
    pub fn as_display(&self) -> String {
        match self {
            Thinking::Summarized => "summarized",
            Thinking::Omitted => "omitted",
        }
        .to_string()
    }
}

/// A Claude-Code-style coding agent for your terminal.
///
/// With no mode flag it opens a greeting page to start or open a session; each session
/// runs in its own process, started by a background spawner. In a session, /background
/// dials the relay from $NUDGE_RELAY and shows a QR for a phone to attach. `--daemon` hosts
/// the session headless on its local session socket and over that relay, or only on the
/// socket with `--local`. `--attach` opens a TUI on a remote session by pairing code.
/// `--connect` makes another session a peer of this one at startup.
#[derive(Parser)]
#[command(name = "nudge", version)]
pub struct Cli {
    /// Resume a session by id, short id (its first 8 characters) or name, from any
    /// directory: it runs in its own, and a running one is joined as a guest. A name (set
    /// via /session-rename) matches only this directory's sessions.
    #[arg(long, value_name = "id-or-name")]
    pub resume: Option<String>,

    /// List this project's saved sessions (name, id, branch, state, turns, last used,
    /// subagents) and exit.
    #[arg(long)]
    pub list: bool,

    /// Thinking display (overrides NUDGE_THINKING; default: summarized).
    #[arg(long, value_name = "mode")]
    pub thinking: Option<Thinking>,

    /// Print the assembled system prompt + tool schemas and their token cost, then exit.
    #[arg(long)]
    pub print_prompt: bool,

    /// Host the session headless on its local socket and over $NUDGE_RELAY, which must
    /// be set unless --local is given. Runs until stopped; join it with --resume.
    #[arg(long, group = "run_mode")]
    pub daemon: bool,

    /// Attach a TUI to a remote session by the pairing code from its host's QR. Sessions
    /// on this machine open with --resume.
    #[arg(long, value_name = "pairing-code", group = "run_mode")]
    pub attach: Option<String>,

    /// At startup, make another session a peer of this one, exactly as `/connect-peer`
    /// does: an ended local session is resumed in the background first, and a failure
    /// shows up as a notice while the session starts anyway.
    #[arg(
        long,
        value_name = "id|name|pairing-code",
        conflicts_with_all = ["attach", "needs_answerer"]
    )]
    pub connect: Option<String>,

    /// (--daemon) Also mint a watch-only pairing code: a second QR whose holder observes
    /// the session but cannot drive it, run commands, answer prompts, or quit.
    #[arg(long, requires = "daemon")]
    pub watch: bool,

    /// (--daemon) Also mint an agent-peer pairing code: a remote nudge session dials it
    /// with `/connect-peer` to form a mutual, unsupervised peer edge.
    #[arg(long, requires = "daemon")]
    pub peer: bool,

    /// (--daemon) Serve only the session's local socket and open no relay legs, even
    /// with $NUDGE_RELAY set. Peers on this machine connect by session id or name.
    #[arg(long, requires = "daemon", conflicts_with_all = ["watch", "peer"])]
    pub local: bool,

    /// Internal: exit when no one is left who can answer its permission prompts (a human
    /// TUI or a supervising agent), or when none attaches within a grace period. Set on
    /// the host `/connect-peer` starts for an ended session.
    #[arg(long, hide = true, requires_all = ["daemon", "resume"])]
    pub needs_answerer: bool,

    /// Internal: host the session for the plain `nudge` TUI that started it, which holds
    /// its owner lease; the session ends when the lease closes.
    // Explicit conflicts: clap counts `--owned` toward the `run_mode` group, which lets
    // the daemon-only flags' `requires = "daemon"` pass.
    #[arg(
        long,
        hide = true,
        requires = "resume",
        group = "run_mode",
        conflicts_with_all = ["local", "watch", "peer", "needs_answerer"]
    )]
    pub owned: bool,

    /// Delete the logs of sessions that aren't running and haven't written for
    /// --older-than (default 14d), then exit.
    #[arg(long)]
    pub prune_logs: bool,

    /// (--prune-logs) Minimum age of a log to delete, e.g. 7d or 12h; 0d takes them all.
    #[arg(long, value_name = "age", requires = "prune_logs", value_parser = parse_age)]
    pub older_than: Option<Duration>,

    /// Print the current run's log of a session: an id or short id (any project) or name
    /// (this directory), then exit.
    #[arg(long, value_name = "id|name")]
    pub log: Option<String>,

    /// Internal: run the spawner, the background process that starts session hosts.
    #[arg(long, hide = true, group = "run_mode")]
    pub spawner: bool,

    /// Stop the background spawner, then exit. Running sessions keep running.
    #[arg(long, group = "run_mode")]
    pub spawner_stop: bool,
}

fn parse_age(s: &str) -> Result<Duration, String> {
    let (n, unit_secs) = if let Some(n) = s.strip_suffix('d') {
        (n, 24 * 60 * 60)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 60 * 60)
    } else {
        return Err(format!("expected a d or h suffix, e.g. 7d, got {s:?}"));
    };
    let n: u64 = n
        .parse()
        .map_err(|_| format!("expected a number then d or h, e.g. 7d, got {s:?}"))?;
    n.checked_mul(unit_secs)
        .map(Duration::from_secs)
        .ok_or_else(|| format!("{s:?} is too long"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("nudge").chain(args.iter().copied()))
    }

    #[test]
    fn attach_takes_one_target() {
        assert_eq!(
            parse(&["--attach", "worker"]).unwrap().attach.as_deref(),
            Some("worker")
        );
        assert!(parse(&["--attach"]).is_err());
        assert!(parse(&["--attach", "a", "--daemon"]).is_err());
    }

    #[test]
    fn connect_modifies_a_fresh_resumed_or_daemon_run() {
        assert_eq!(
            parse(&["--connect", "worker"]).unwrap().connect.as_deref(),
            Some("worker")
        );
        let cli = parse(&["--resume", "me", "--connect", "worker"]).unwrap();
        assert_eq!(cli.resume.as_deref(), Some("me"));
        let cli = parse(&["--owned", "--resume", "me", "--connect=-x y"]).unwrap();
        assert_eq!(
            cli.connect.as_deref(),
            Some("-x y"),
            "the spawner's joined form"
        );
        assert!(parse(&["--daemon", "--connect", "worker"]).unwrap().daemon);
        assert!(parse(&["--connect"]).is_err());
        assert!(parse(&["--connect", "w", "--attach", "x"]).is_err());
        assert!(
            parse(&[
                "--daemon",
                "--resume",
                "me",
                "--needs-answerer",
                "--connect",
                "w"
            ])
            .is_err()
        );
    }

    #[test]
    fn local_and_needs_answerer_flag_rules() {
        assert!(parse(&["--daemon", "--local", "--needs-answerer", "--resume", "x"]).is_ok());
        assert!(parse(&["--local"]).is_err());
        for relay_only in ["--watch", "--peer"] {
            assert!(parse(&["--daemon", "--local", relay_only]).is_err());
        }
        assert!(parse(&["--daemon", "--needs-answerer"]).is_err());
        assert!(parse(&["--needs-answerer", "--resume", "x"]).is_err());
    }

    #[test]
    fn prune_logs_takes_an_optional_age() {
        let day = Duration::from_secs(24 * 60 * 60);
        assert!(parse(&["--prune-logs"]).unwrap().older_than.is_none());
        let cli = parse(&["--prune-logs", "--older-than", "7d"]).unwrap();
        assert_eq!(cli.older_than, Some(7 * day));
        let cli = parse(&["--prune-logs", "--older-than", "12h"]).unwrap();
        assert_eq!(cli.older_than, Some(day / 2));
        let cli = parse(&["--prune-logs", "--older-than", "0d"]).unwrap();
        assert_eq!(cli.older_than, Some(Duration::ZERO));
        for bad in ["7", "d", "7w", "-1d", "", "7日", "99999999999999999d"] {
            assert!(
                parse(&["--prune-logs", "--older-than", bad]).is_err(),
                "{bad}"
            );
        }
        assert!(parse(&["--older-than", "7d"]).is_err());
    }

    #[test]
    fn owned_needs_a_resume_and_no_other_mode() {
        let cli = parse(&["--owned", "--resume", "x", "--connect", "w"]).unwrap();
        assert!(cli.owned);
        assert!(parse(&["--owned"]).is_err());
        assert!(parse(&["--owned", "--resume", "x", "--daemon"]).is_err());
        for daemon_only in ["--local", "--watch", "--peer", "--needs-answerer"] {
            assert!(
                parse(&["--owned", "--resume", "x", daemon_only]).is_err(),
                "{daemon_only}"
            );
        }
    }

    #[test]
    fn spawner_flags_stand_alone() {
        assert!(parse(&["--spawner"]).unwrap().spawner);
        assert!(parse(&["--spawner-stop"]).unwrap().spawner_stop);
        assert!(parse(&["--spawner", "--daemon"]).is_err());
        assert!(parse(&["--spawner-stop", "--attach", "x"]).is_err());
    }

    #[test]
    fn the_old_attach_flags_are_gone() {
        assert!(parse(&["--pair-code", "nudge:x"]).is_err());
        assert!(parse(&["--daemon", "--socket", "/tmp/s"]).is_err());
    }
}
