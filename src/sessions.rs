use anyhow::{Context, Result};
use std::io::IsTerminal;
use std::time::{Duration, SystemTime};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::coding::{self, catalog};
use crate::logging;

pub fn prune_logs(older_than: Duration) -> Result<()> {
    let pruned = logging::prune(
        &coding::run_dir()?,
        older_than,
        SystemTime::now(),
        crate::core::is_listening,
    )?;
    println!(
        "Removed {} log file(s), freeing {:.1} MB.",
        pruned.files,
        pruned.bytes as f64 / (1024.0 * 1024.0)
    );
    Ok(())
}

pub fn print_log(reference: &str) -> Result<()> {
    let row = coding::find_session(reference)?;
    let path = coding::session_log_path(&row.id)?;
    let run = logging::read_current_run(&path)
        .with_context(|| format!("reading the log of session {}", row.id))?;
    for line in run {
        println!("{line}");
    }
    Ok(())
}

pub fn print_sessions() -> Result<()> {
    let cwd = std::env::current_dir().context("could not determine cwd")?;
    let store = coding::open_store()?;
    let page = catalog::recent(
        &store,
        Some(&cwd.display().to_string()),
        usize::MAX,
        coding::is_live,
    )?;
    if page.items.is_empty() {
        println!("No saved sessions for this directory.");
        return Ok(());
    }
    let width = if std::io::stdout().is_terminal() {
        crossterm::terminal::size().map_or(120, |(cols, _)| cols as usize)
    } else {
        120
    };
    for line in session_table(&page.items, width)? {
        println!("{line}");
    }
    println!("\nResume with: nudge --resume <name-or-id>");
    Ok(())
}

const NAME_MAX: usize = 24;
const NAME_MIN: usize = 9;
const BRANCH_MAX: usize = 20;
const BRANCH_MIN: usize = 6;
const WHEN_WIDTH: usize = 16;

fn session_table(cards: &[catalog::SessionCard], width: usize) -> Result<Vec<String>> {
    let turns_w = column_width(
        cards.iter().map(|c| c.turns.to_string()),
        "TURNS",
        usize::MAX,
    );
    let children_w = cards
        .iter()
        .map(|c| children_label(c.children).len())
        .max()
        .unwrap_or(0);
    let fixed = 8 + 5 + turns_w + WHEN_WIDTH + children_w + 2 * 5;
    let mut name_w = column_width(cards.iter().map(name_of), "NAME", NAME_MAX);
    let mut branch_w = column_width(
        cards.iter().map(|c| c.branch.as_deref().unwrap_or("-")),
        "LAST SEEN ON",
        BRANCH_MAX,
    );
    while fixed + name_w + branch_w > width && (name_w > NAME_MIN || branch_w > BRANCH_MIN) {
        if name_w > NAME_MIN && (name_w >= branch_w || branch_w <= BRANCH_MIN) {
            name_w -= 1;
        } else {
            branch_w -= 1;
        }
    }

    let mut lines = vec![format!(
        "{}  {:<8}  {}  {:<5}  {:>turns_w$}  LAST USED",
        fit("NAME", name_w),
        "ID",
        fit("LAST SEEN ON", branch_w),
        "STATE",
        "TURNS",
    )];
    for card in cards {
        let when = chrono::DateTime::parse_from_rfc3339(&card.last_activity)
            .with_context(|| format!("invalid last_activity on session {}", card.id))?
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M");
        lines.push(format!(
            "{}  {:<8}  {}  {:<5}  {:>turns_w$}  {when}{}",
            fit(name_of(card), name_w),
            card.id.chars().take(8).collect::<String>(),
            fit(card.branch.as_deref().unwrap_or("-"), branch_w),
            if card.live { "live" } else { "ended" },
            card.turns,
            children_label(card.children),
        ));
        if let Some(blurb) = card.summary.as_ref().or(card.first_prompt.as_ref()) {
            let text = catalog::one_line(blurb);
            lines.push(format!("  {}", clip(&text, width.saturating_sub(2))));
        }
    }
    Ok(lines)
}

fn name_of(card: &catalog::SessionCard) -> &str {
    card.name.as_deref().unwrap_or("(unnamed)")
}

fn children_label(children: usize) -> String {
    match children {
        0 => String::new(),
        n => format!("  +{n}"),
    }
}

fn column_width<S: AsRef<str>>(values: impl Iterator<Item = S>, header: &str, max: usize) -> usize {
    values
        .map(|v| v.as_ref().width())
        .chain([header.width()])
        .max()
        .unwrap_or(0)
        .min(max)
}

// Pads or clips to exactly `w` terminal cells.
fn fit(s: &str, w: usize) -> String {
    let clipped = clip(s, w);
    let pad = w.saturating_sub(clipped.width());
    format!("{clipped}{}", " ".repeat(pad))
}

fn clip(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw + 1 > w {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::store::SessionState;

    fn card(
        id: &str,
        name: Option<&str>,
        branch: Option<&str>,
        summary: &str,
    ) -> catalog::SessionCard {
        catalog::SessionCard {
            id: id.into(),
            name: name.map(Into::into),
            branch: branch.map(Into::into),
            cwd: "/p".into(),
            last_activity: "2026-12-22T09:00:00+00:00".into(),
            turns: 3014,
            state: SessionState::Ended,
            live: false,
            summary: Some(summary.into()),
            first_prompt: None,
            children: 12,
        }
    }

    #[test]
    fn the_table_fits_the_terminal_and_stays_aligned() {
        let cards = [
            card(
                "9ffcddaa-6bdb-4ac9-95c7-a2acd2623c9b",
                None,
                Some("feat/session-control-plane-and-more"),
                &"a long summary that keeps going ".repeat(10),
            ),
            card(
                "daefb189-b3f4-4d63-85f6-b472ca5a7732",
                Some("a-session-name-well-past-the-name-cap"),
                Some("main"),
                "short",
            ),
        ];
        for width in [80, 120, 200] {
            let lines = session_table(&cards, width).unwrap();
            for line in &lines {
                assert!(line.width() <= width, "{width}: {line:?}");
            }
            let col = |line: &str, needle: &str| line[..line.find(needle).unwrap()].width();
            let id_col = col(&lines[0], "ID");
            assert_eq!(col(&lines[1], "9ffcddaa"), id_col, "{lines:#?}");
            assert_eq!(col(&lines[3], "daefb189"), id_col, "{lines:#?}");
        }
        let wide = session_table(&cards, 200).unwrap();
        assert!(wide[1].contains("feat/session-contro…"), "{wide:#?}");
        assert!(wide[3].contains("a-session-name-well-pas…"), "{wide:#?}");
        assert_eq!(wide[4], "  short");
    }

    #[test]
    fn clip_counts_wide_characters() {
        assert_eq!(clip("日本語のテキスト", 7), "日本語…");
        assert_eq!(fit("ab", 4), "ab  ");
        assert_eq!(fit("abcdef", 4), "abc…");
    }
}
