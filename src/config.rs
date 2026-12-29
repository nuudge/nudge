use anyhow::{Context, Result, bail};
use std::env;
use std::path::Path;

use crate::cli::Thinking;
use crate::run::MAX_ITERATIONS;

// Only for configs lacking NUDGE_MODEL; the template sets it explicitly.
const FALLBACK_MODEL: &str = "claude-fable-5";
const GREETING_MODEL: &str = "claude-haiku-5-5";

/// Precedence: shell env > project `.env` > `config.env` in the nudge home (dotenvy never
/// overrides a set var), so `NUDGE_HOME` itself comes from the shell or a project `.env`.
/// First run writes the global template: `cargo install` has no post-install hook.
pub fn load_dotenv() {
    let _ = dotenvy::dotenv();
    // An unusable NUDGE_HOME fails again, with the same message, at the first path use.
    if let Ok(dir) = crate::core::nudge_home() {
        if let Err(e) = ensure_private_dir(&dir) {
            eprintln!("[config] could not make {} private: {e:#}", dir.display());
        }
        let path = dir.join("config.env");
        if let Err(e) = ensure_global_config(&path) {
            eprintln!("[config] could not create {}: {e:#}", path.display());
        }
        let _ = dotenvy::from_path(path);
    }
}

// Everything in the nudge home (API key, transcripts, OAuth tokens) is guarded by the
// directory's mode alone; its files keep whatever modes their writers gave them.
#[cfg(unix)]
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    if std::fs::metadata(dir)?.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)
}

// An existing file is the user's and is never touched. The template's relay default
// is dialed only on explicit action, never ambiently.
fn ensure_global_config(path: &Path) -> Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, TEMPLATE)?;
    Ok(())
}

// The test below pins its values to the code constants.
const TEMPLATE: &str = include_str!("../config.env.example");

/// `NUDGE_THINKING` and `NUDGE_NAME` are read outside this struct because the TUI client
/// needs them without an API key.
pub struct Config {
    pub anthropic_api_key: String,
    pub relay: Option<String>,
    /// Not validated against the catalog: /model accepts arbitrary ids too.
    pub model: String,
    pub max_iterations: usize,
    pub web_search: bool,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Ok(Self {
            anthropic_api_key: env::var("ANTHROPIC_API_KEY").context(
                "ANTHROPIC_API_KEY not set (shell env, project .env, or ~/.nudge/config.env)",
            )?,
            relay: env::var("NUDGE_RELAY").ok(),
            model: default_model(),
            max_iterations: parse_max_iterations(nonempty_var("NUDGE_MAX_ITERATIONS").as_deref())?,
            web_search: parse_web_search(nonempty_var("NUDGE_WEB_SEARCH").as_deref())?,
        })
    }
}

/// A free function so the TUI client, which may have no API key, resolves it identically.
pub fn default_model() -> String {
    nonempty_var("NUDGE_MODEL").unwrap_or_else(|| FALLBACK_MODEL.into())
}

pub fn greeting_model() -> String {
    nonempty_var("NUDGE_GREETING_MODEL").unwrap_or_else(|| GREETING_MODEL.into())
}

/// CLI flag > `NUDGE_THINKING` > "summarized".
pub fn resolve_thinking(cli: Option<&Thinking>) -> Result<String> {
    if let Some(t) = cli {
        return Ok(t.as_display());
    }
    thinking_from(nonempty_var("NUDGE_THINKING").as_deref())
}

fn thinking_from(raw: Option<&str>) -> Result<String> {
    match raw {
        None => Ok("summarized".into()),
        Some("summarized") => Ok("summarized".into()),
        Some("omitted") => Ok("omitted".into()),
        Some(other) => bail!("NUDGE_THINKING must be 'summarized' or 'omitted', got '{other}'"),
    }
}

fn parse_max_iterations(raw: Option<&str>) -> Result<usize> {
    match raw {
        None => Ok(MAX_ITERATIONS),
        Some(s) => match s.parse::<usize>() {
            Ok(n) if n >= 1 => Ok(n),
            _ => bail!("NUDGE_MAX_ITERATIONS must be a positive integer, got '{s}'"),
        },
    }
}

fn parse_web_search(raw: Option<&str>) -> Result<bool> {
    match raw {
        None | Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(other) => bail!("NUDGE_WEB_SEARCH must be 'on' or 'off', got '{other}'"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeMode {
    Auto,
    Dark,
    Light,
}

/// A free function so the TUI client, which may have no API key, resolves it identically.
pub fn theme_mode() -> Result<ThemeMode> {
    parse_theme_mode(nonempty_var("NUDGE_THEME").as_deref())
}

fn parse_theme_mode(raw: Option<&str>) -> Result<ThemeMode> {
    match raw {
        None | Some("auto") => Ok(ThemeMode::Auto),
        Some("dark") => Ok(ThemeMode::Dark),
        Some("light") => Ok(ThemeMode::Light),
        Some(other) => bail!("NUDGE_THEME must be 'auto', 'dark' or 'light', got '{other}'"),
    }
}

// A set-but-empty var (e.g. the template's `NUDGE_NAME=` uncommented without a
// value) reads the same as unset.
fn nonempty_var(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A template default, not a code fallback; here only to pin the example file.
    const DEFAULT_RELAY: &str = "wss://35.244.115.57.sslip.io";

    #[test]
    fn template_is_created_once_and_never_overwritten() {
        let dir = std::env::temp_dir().join(format!("nudge-config-{}", uuid::Uuid::new_v4()));
        let path = dir.join(".nudge").join("config.env");

        ensure_global_config(&path).unwrap();
        let written = std::fs::read_to_string(&path).unwrap();
        // Pin the template's active lines to the code constants so they can't drift.
        let active: Vec<&str> = written
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect();
        assert_eq!(
            active,
            vec![
                format!("NUDGE_MODEL={FALLBACK_MODEL}"),
                format!("NUDGE_THINKING={}", thinking_from(None).unwrap()),
                format!("NUDGE_MAX_ITERATIONS={MAX_ITERATIONS}"),
                format!("NUDGE_RELAY={DEFAULT_RELAY}"),
            ],
            "{written}"
        );

        std::fs::write(&path, "NUDGE_MODEL=my-model\n").unwrap();
        ensure_global_config(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "NUDGE_MODEL=my-model\n"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_is_created_or_tightened_to_owner_only() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let root = std::env::temp_dir().join(format!("nudge-private-{}", uuid::Uuid::new_v4()));

        let fresh = root.join("fresh").join(".nudge");
        ensure_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);

        let open = root.join("open");
        std::fs::create_dir_all(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&open).unwrap();
        assert_eq!(mode(&open), 0o700);

        // A chmod bumps ctime even when the mode is unchanged.
        let ctime = |p: &Path| {
            let m = std::fs::metadata(p).unwrap();
            (m.ctime(), m.ctime_nsec())
        };
        let before = ctime(&open);
        ensure_private_dir(&open).unwrap();
        assert_eq!(mode(&open), 0o700);
        assert_eq!(ctime(&open), before);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn thinking_accepts_the_two_modes_and_defaults() {
        assert_eq!(thinking_from(None).unwrap(), "summarized");
        assert_eq!(thinking_from(Some("summarized")).unwrap(), "summarized");
        assert_eq!(thinking_from(Some("omitted")).unwrap(), "omitted");
        assert!(thinking_from(Some("loud")).is_err());
    }

    #[test]
    fn cli_thinking_overrides_the_environment() {
        assert_eq!(
            resolve_thinking(Some(&Thinking::Omitted)).unwrap(),
            "omitted"
        );
    }

    #[test]
    fn max_iterations_parses_and_rejects_garbage() {
        assert_eq!(parse_max_iterations(None).unwrap(), MAX_ITERATIONS);
        assert_eq!(parse_max_iterations(Some("100")).unwrap(), 100);
        assert!(parse_max_iterations(Some("0")).is_err());
        assert!(parse_max_iterations(Some("many")).is_err());
    }

    #[test]
    fn web_search_defaults_on_and_rejects_garbage() {
        assert!(parse_web_search(None).unwrap());
        assert!(parse_web_search(Some("on")).unwrap());
        assert!(!parse_web_search(Some("off")).unwrap());
        assert!(parse_web_search(Some("no")).is_err());
    }

    #[test]
    fn theme_mode_defaults_to_auto_and_names_the_valid_values() {
        assert_eq!(parse_theme_mode(None).unwrap(), ThemeMode::Auto);
        assert_eq!(parse_theme_mode(Some("auto")).unwrap(), ThemeMode::Auto);
        assert_eq!(parse_theme_mode(Some("dark")).unwrap(), ThemeMode::Dark);
        assert_eq!(parse_theme_mode(Some("light")).unwrap(), ThemeMode::Light);
        let err = parse_theme_mode(Some("solarized")).unwrap_err().to_string();
        assert!(err.contains("'auto', 'dark' or 'light'"), "{err}");
    }
}
