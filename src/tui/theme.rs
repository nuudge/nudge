use std::path::Path;
use std::str::FromStr;
use std::sync::LazyLock;

use anyhow::{Context, Result, anyhow, bail};
use ratatui::style::{Color, Modifier, Style};

use crate::config::ThemeMode;

const MOCHA: &str = include_str!("themes/mocha.toml");
const LATTE: &str = include_str!("themes/latte.toml");

pub(super) static TRUECOLOR: LazyLock<bool> =
    LazyLock::new(|| std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit"));

macro_rules! roles {
    ($($role:ident),* $(,)?) => {
        #[derive(Debug, Clone, Default)]
        pub struct Theme {
            $(pub(super) $role: Style,)*
            pub(super) gradient: Vec<[u8; 3]>,
        }

        impl Theme {
            fn role_mut(&mut self, name: &str) -> Option<&mut Style> {
                match name {
                    $(stringify!($role) => Some(&mut self.$role),)*
                    _ => None,
                }
            }

            fn styles_mut(&mut self) -> Vec<&mut Style> {
                vec![$(&mut self.$role),*]
            }
        }

        #[cfg(test)]
        const ROLES: &[&str] = &[$(stringify!($role)),*];
    };
}

roles!(
    sender_supervisor,
    sender_supervised,
    sender_peer,
    thinking,
    pending,
    success,
    warn,
    error,
    muted,
    notice,
    hint,
    md_code,
    md_heading,
    md_marker,
    md_quote,
    badge_owner,
    badge_guest,
    badge_auto,
    badge_yolo,
    header_branch,
    header_model,
    border,
    pill,
    vim_normal,
    vim_insert,
    vim_visual,
    vim_search,
    accent,
    logo,
    selection,
    pair_label,
    keys,
);

impl Theme {
    pub fn builtin(dark: bool) -> Self {
        let mut theme = Self::default();
        theme
            .apply(if dark { MOCHA } else { LATTE }, dark)
            .expect("the embedded themes are valid");
        theme
    }

    /// The built-in theme for the mode with `theme.toml` in the nudge home applied over it.
    /// Call before the TUI takes the terminal: `auto` queries it.
    pub fn load(mode: ThemeMode) -> Result<Self> {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::Auto => !terminal_is_light(),
        };
        let mut theme = Self::builtin(dark);
        theme.apply_file(&crate::core::nudge_home()?.join("theme.toml"), dark)?;
        if !*TRUECOLOR {
            theme.downgrade_to_256();
        }
        Ok(theme)
    }

    fn apply_file(&mut self, path: &Path, dark: bool) -> Result<()> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        self.apply(&text, dark)
            .with_context(|| format!("invalid theme {}", path.display()))
    }

    // Top-level roles first, then the active mode's section. The inactive section is
    // still parsed, onto a throwaway copy, so its typos fail too.
    fn apply(&mut self, text: &str, dark: bool) -> Result<()> {
        let mut table = text.parse::<toml::Table>()?;
        let sections = ["dark", "light"].map(|mode| (mode, table.remove(mode)));
        self.apply_roles(table, "")?;
        for (mode, section) in sections {
            let Some(section) = section else { continue };
            let toml::Value::Table(section) = section else {
                bail!("`{mode}` must be a table of roles");
            };
            let prefix = format!("{mode}.");
            if (mode == "dark") == dark {
                self.apply_roles(section, &prefix)?;
            } else {
                self.clone().apply_roles(section, &prefix)?;
            }
        }
        Ok(())
    }

    fn apply_roles(&mut self, table: toml::Table, prefix: &str) -> Result<()> {
        for (key, value) in table {
            let path = format!("{prefix}{key}");
            if key == "gradient" {
                self.gradient = parse_gradient(&path, &value)?;
                continue;
            }
            let role = self
                .role_mut(&key)
                .ok_or_else(|| anyhow!("unknown role `{path}`"))?;
            *role = parse_style(&path, &value)?;
        }
        Ok(())
    }

    // The gradient stays RGB: the splash only draws it on truecolor terminals.
    fn downgrade_to_256(&mut self) {
        for style in self.styles_mut() {
            style.fg = style.fg.map(nearest_256);
            style.bg = style.bg.map(nearest_256);
        }
    }
}

// No TTY, no reply or a timeout reads as dark.
fn terminal_is_light() -> bool {
    matches!(
        terminal_colorsaurus::theme_mode(terminal_colorsaurus::QueryOptions::default()),
        Ok(terminal_colorsaurus::ThemeMode::Light)
    )
}

fn nearest_256(color: Color) -> Color {
    let Color::Rgb(r, g, b) = color else {
        return color;
    };
    let dist = |i: u8| {
        let [cr, cg, cb] = xterm_rgb(i);
        let d = |x: u8, y: u8| (x as i32 - y as i32).pow(2);
        d(r, cr) + d(g, cg) + d(b, cb)
    };
    Color::Indexed((16..=255).min_by_key(|&i| dist(i)).unwrap())
}

// Indexes 16–231 are the 6×6×6 cube, 232–255 the grayscale ramp.
fn xterm_rgb(i: u8) -> [u8; 3] {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if i >= 232 {
        let v = 8 + 10 * (i - 232);
        return [v, v, v];
    }
    let n = (i - 16) as usize;
    [LEVELS[n / 36], LEVELS[n / 6 % 6], LEVELS[n % 6]]
}

fn parse_style(path: &str, value: &toml::Value) -> Result<Style> {
    let table = value
        .as_table()
        .ok_or_else(|| anyhow!("`{path}` must be a table"))?;
    let mut style = Style::default();
    for (key, value) in table {
        let path = format!("{path}.{key}");
        let modifier = match key.as_str() {
            "fg" => {
                style = style.fg(parse_color(value).with_context(|| format!("`{path}`"))?);
                continue;
            }
            "bg" => {
                style = style.bg(parse_color(value).with_context(|| format!("`{path}`"))?);
                continue;
            }
            "bold" => Modifier::BOLD,
            "italic" => Modifier::ITALIC,
            "dim" => Modifier::DIM,
            "underline" => Modifier::UNDERLINED,
            _ => bail!("unknown key `{path}` (expected fg, bg, bold, italic, dim or underline)"),
        };
        let on = value
            .as_bool()
            .ok_or_else(|| anyhow!("`{path}` must be true or false"))?;
        if on {
            style = style.add_modifier(modifier);
        }
    }
    Ok(style)
}

fn parse_color(value: &toml::Value) -> Result<Color> {
    match value {
        toml::Value::Integer(n) => u8::try_from(*n)
            .map(Color::Indexed)
            .map_err(|_| anyhow!("color index {n} is outside 0–255")),
        toml::Value::String(s) => Color::from_str(s).map_err(|_| anyhow!("unknown color \"{s}\"")),
        _ => bail!("a color must be a name, \"#rrggbb\" or a 0–255 index"),
    }
}

fn parse_gradient(path: &str, value: &toml::Value) -> Result<Vec<[u8; 3]>> {
    let stops = value
        .as_array()
        .ok_or_else(|| anyhow!("`{path}` must be an array of \"#rrggbb\" colors"))?;
    if stops.len() < 2 {
        bail!("`{path}` needs at least two colors");
    }
    stops
        .iter()
        .map(|stop| match parse_color(stop) {
            Ok(Color::Rgb(r, g, b)) => Ok([r, g, b]),
            _ => Err(anyhow!("`{path}` colors must be \"#rrggbb\"")),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(hex: u32) -> Color {
        Color::Rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
    }

    fn with(user: &str, dark: bool) -> Result<Theme> {
        let mut theme = Theme::builtin(dark);
        theme.apply(user, dark)?;
        Ok(theme)
    }

    #[test]
    fn both_builtins_set_every_role_and_the_gradient() {
        for builtin in [MOCHA, LATTE] {
            let table: toml::Table = builtin.parse().unwrap();
            for role in ROLES {
                assert!(table.contains_key(*role), "{role} missing");
            }
            assert_eq!(table.len(), ROLES.len() + 1);
        }
    }

    #[test]
    fn builtins_use_the_catppuccin_palette() {
        let mocha = Theme::builtin(true);
        assert_eq!(
            mocha.sender_supervisor,
            Style::default()
                .fg(rgb(0x89b4fa))
                .add_modifier(Modifier::BOLD)
        );
        assert_eq!(
            mocha.thinking,
            Style::default()
                .fg(rgb(0x9399b2))
                .add_modifier(Modifier::ITALIC)
        );
        assert_eq!(
            mocha.badge_yolo,
            Style::default()
                .fg(rgb(0x11111b))
                .bg(rgb(0xf38ba8))
                .add_modifier(Modifier::BOLD)
        );
        assert_eq!(
            mocha.gradient,
            [[0x74, 0xc7, 0xec], [0x89, 0xb4, 0xfa], [0xcb, 0xa6, 0xf7]]
        );

        let latte = Theme::builtin(false);
        assert_eq!(latte.muted, Style::default().fg(rgb(0x8c8fa1)));
        assert_eq!(mocha.notice, Style::default().fg(rgb(0x89dceb)));
        assert_eq!(latte.notice, Style::default().fg(rgb(0x04a5e5)));
        assert_eq!(latte.md_marker, Style::default().fg(rgb(0x04a5e5)));
        assert_eq!(latte.badge_owner.fg, Some(rgb(0xeff1f5)));
        assert_eq!(latte.badge_owner.bg, Some(rgb(0x40a02b)));

        let bold = |hex| Style::default().fg(rgb(hex)).add_modifier(Modifier::BOLD);
        assert_eq!(mocha.sender_supervisor, bold(0x89b4fa));
        assert_eq!(mocha.sender_supervised, bold(0x94e2d5));
        assert_eq!(mocha.sender_peer, bold(0xf5c2e7));
        assert_eq!(latte.sender_supervisor, bold(0x1e66f5));
        assert_eq!(latte.sender_supervised, bold(0x179299));
        assert_eq!(latte.sender_peer, bold(0xea76cb));
    }

    #[test]
    fn a_user_role_replaces_only_that_role_entirely() {
        let builtin = Theme::builtin(true);
        let t = with("[sender_supervisor]\nfg = \"green\"\n", true).unwrap();
        assert_eq!(t.sender_supervisor, Style::default().fg(Color::Green));
        assert_eq!(t.thinking, builtin.thinking);
        assert_eq!(t.gradient, builtin.gradient);
    }

    #[test]
    fn the_mode_section_beats_top_level_and_the_other_mode_is_ignored() {
        let user = "[sender_supervisor]\nfg = \"green\"\n[dark.sender_supervisor]\nfg = \"red\"\n[light.muted]\nfg = \"blue\"\n";
        let dark = with(user, true).unwrap();
        assert_eq!(dark.sender_supervisor, Style::default().fg(Color::Red));
        assert_eq!(dark.muted, Theme::builtin(true).muted);
        let light = with(user, false).unwrap();
        assert_eq!(light.sender_supervisor, Style::default().fg(Color::Green));
        assert_eq!(light.muted, Style::default().fg(Color::Blue));

        let t = with("dark.gradient = [\"#000000\", \"#ffffff\"]\n", true).unwrap();
        assert_eq!(t.gradient, [[0, 0, 0], [255, 255, 255]]);
    }

    #[test]
    fn colors_parse_as_names_hex_and_indexes() {
        let t = with(
            "[muted]\nfg = \"light_red\"\nbg = \"#0a0b0c\"\n[hint]\nfg = 208\n",
            true,
        )
        .unwrap();
        assert_eq!(
            t.muted,
            Style::default()
                .fg(Color::LightRed)
                .bg(Color::Rgb(10, 11, 12))
        );
        assert_eq!(t.hint, Style::default().fg(Color::Indexed(208)));
    }

    #[test]
    fn errors_name_the_offending_key() {
        let err = |toml: &str| format!("{:#}", with(toml, true).unwrap_err());
        assert!(err("[usr]\nfg = \"red\"\n").contains("unknown role `usr`"));
        assert!(
            err("[sender_supervisor]\ncolour = \"red\"\n")
                .contains("unknown key `sender_supervisor.colour`")
        );
        let bad_color = err("[sender_supervisor]\nfg = \"purpel\"\n");
        assert!(
            bad_color.contains("`sender_supervisor.fg`") && bad_color.contains("purpel"),
            "{bad_color}"
        );
        assert!(err("[sender_supervisor]\nfg = 300\n").contains("`sender_supervisor.fg`"));
        assert!(err("[sender_supervisor]\nbold = \"yes\"\n").contains("`sender_supervisor.bold`"));
        assert!(err("[dark.usr]\nfg = \"red\"\n").contains("unknown role `dark.usr`"));
        assert!(
            err("[light.sender_supervisor]\nfg = \"purpel\"\n")
                .contains("`light.sender_supervisor.fg`")
        );
    }

    #[test]
    fn a_bad_user_file_error_names_the_file() {
        let dir = std::env::temp_dir().join(format!("nudge-theme-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("theme.toml");
        let mut t = Theme::builtin(true);
        t.apply_file(&path, true).unwrap();

        std::fs::write(&path, "[usr]\n").unwrap();
        let err = format!("{:#}", t.apply_file(&path, true).unwrap_err());
        assert!(
            err.contains(&path.display().to_string()) && err.contains("`usr`"),
            "{err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rgb_maps_to_the_nearest_xterm_256_index() {
        assert_eq!(nearest_256(rgb(0xff0000)), Color::Indexed(196));
        assert_eq!(nearest_256(rgb(0x808080)), Color::Indexed(244));
        assert_eq!(nearest_256(rgb(0x1e1e2e)), Color::Indexed(235));
        assert_eq!(nearest_256(Color::Cyan), Color::Cyan);

        let mut t = Theme::builtin(true);
        let gradient = t.gradient.clone();
        t.downgrade_to_256();
        assert!(
            matches!(t.sender_supervisor.fg, Some(Color::Indexed(_))),
            "{:?}",
            t.sender_supervisor
        );
        assert!(matches!(t.badge_owner.bg, Some(Color::Indexed(_))));
        assert_eq!(t.gradient, gradient);
    }
}
