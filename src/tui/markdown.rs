//! CommonMark → styled ratatui lines. `render_log` shows them as they are and the log
//! wraps them; only tables use the width, wrapping inside cells to keep the grid intact.

use pulldown_cmark::{Alignment, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::theme::Theme;

const RULE: &str = "────────────────────";
const MIN_COL: usize = 8;

struct Renderer<'a> {
    theme: &'a Theme,
    width: usize,
    out: Vec<Line<'static>>,
    cur: Vec<Span<'static>>,
    bold: u32,
    italic: u32,
    strike: u32,
    in_code_block: bool,
    heading: Option<HeadingLevel>,
    // One entry per open list: Some(next_number) for ordered, None for bullet.
    lists: Vec<Option<u64>>,
    in_quote: u32,
    // Marker emitted at the next line start; deferred so loose lists (item wrapped
    // in a paragraph) still get it.
    pending_marker: Option<String>,
    // Buffered: column widths need every row, so cells accumulate and the grid emits
    // on the closing tag. Cell styling is flattened to plain text.
    table: Option<Table>,
}

struct Table {
    aligns: Vec<Alignment>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    cur_row: Vec<String>,
    cur_cell: String,
    in_head: bool,
}

impl<'a> Renderer<'a> {
    fn new(theme: &'a Theme, width: usize) -> Self {
        Self {
            theme,
            width,
            out: Vec::new(),
            cur: Vec::new(),
            bold: 0,
            italic: 0,
            strike: 0,
            in_code_block: false,
            heading: None,
            lists: Vec::new(),
            in_quote: 0,
            pending_marker: None,
            table: None,
        }
    }

    fn line_prefix(&self) -> String {
        let mut p = String::new();
        for _ in 0..self.in_quote {
            p.push_str("│ ");
        }
        for _ in 0..self.lists.len().saturating_sub(1) {
            p.push_str("  ");
        }
        p
    }

    fn inline_style(&self) -> Style {
        let mut s = Style::default();
        if self.bold > 0 {
            s = s.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            s = s.add_modifier(Modifier::ITALIC);
        }
        if self.strike > 0 {
            s = s.add_modifier(Modifier::CROSSED_OUT);
        }
        if self.in_quote > 0 {
            s = s.patch(self.theme.md_quote);
        }
        if let Some(level) = self.heading {
            s = s.patch(self.theme.md_heading);
            if level == HeadingLevel::H1 {
                s = s.add_modifier(Modifier::UNDERLINED);
            }
        }
        s
    }

    // Idempotent: only fires when `cur` is empty.
    fn ensure_line_start(&mut self) {
        if !self.cur.is_empty() {
            return;
        }
        let prefix = self.line_prefix();
        if !prefix.is_empty() {
            let style = if self.in_quote > 0 {
                self.theme.md_quote
            } else {
                Style::default()
            };
            self.cur.push(Span::styled(prefix, style));
        }
        if let Some(marker) = self.pending_marker.take() {
            self.cur.push(Span::styled(marker, self.theme.md_marker));
        }
    }

    fn push_span(&mut self, text: String, style: Style) {
        if text.is_empty() {
            return;
        }
        self.ensure_line_start();
        self.cur.push(Span::styled(text, style));
    }

    // Flush spans as a line; an empty buffer becomes a blank row (paragraph/block break).
    fn flush(&mut self) {
        if self.cur.is_empty() {
            self.out.push(Line::from(""));
        } else {
            self.out.push(Line::from(std::mem::take(&mut self.cur)));
        }
    }

    // Flush only if a line is in progress (no manufactured blank row).
    fn flush_soft(&mut self) {
        if !self.cur.is_empty() {
            self.out.push(Line::from(std::mem::take(&mut self.cur)));
        }
    }

    fn handle(&mut self, ev: Event<'_>) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => {
                if let Some(table) = &mut self.table {
                    table.cur_cell.push_str(&sanitize(&t));
                } else if self.in_code_block {
                    self.emit_code_lines(&t);
                } else {
                    let style = self.inline_style();
                    self.push_span(sanitize(&t), style);
                }
            }
            Event::Code(t) => {
                if let Some(table) = &mut self.table {
                    table.cur_cell.push_str(&sanitize(&t));
                } else {
                    self.push_span(sanitize(&t), self.theme.md_code);
                }
            }
            // Soft break (source newline in a paragraph) → space; the outer Paragraph
            // re-wraps. Hard break → flush.
            Event::SoftBreak => {
                if let Some(table) = &mut self.table {
                    table.cur_cell.push(' ');
                } else {
                    let style = self.inline_style();
                    self.push_span(" ".into(), style);
                }
            }
            Event::HardBreak => self.flush_soft(),
            Event::Rule => {
                self.flush_soft();
                self.out
                    .push(Line::from(Span::styled(RULE, self.theme.md_quote)));
            }
            Event::TaskListMarker(done) => {
                let mark = if done { "[x] " } else { "[ ] " };
                self.push_span(mark.into(), self.theme.md_marker);
            }
            // Render raw HTML/math text rather than dropping it.
            Event::Html(t) | Event::InlineHtml(t) => {
                let style = self.inline_style();
                self.push_span(sanitize(&t), style);
            }
            Event::InlineMath(t) | Event::DisplayMath(t) => {
                self.push_span(sanitize(&t), self.theme.md_code);
            }
            Event::FootnoteReference(_) => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => self.flush_soft(),
            Tag::Heading { level, .. } => {
                self.flush_soft();
                self.heading = Some(level);
            }
            Tag::BlockQuote(_) => {
                self.flush_soft();
                self.in_quote += 1;
            }
            Tag::CodeBlock(_) => {
                self.flush_soft();
                self.in_code_block = true;
            }
            Tag::List(start) => {
                self.flush_soft();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush_soft();
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let m = format!("{n}. ");
                        *n += 1;
                        m
                    }
                    _ => "• ".to_string(),
                };
                self.pending_marker = Some(marker);
            }
            Tag::Table(aligns) => {
                self.flush_soft();
                self.table = Some(Table {
                    aligns,
                    header: Vec::new(),
                    rows: Vec::new(),
                    cur_row: Vec::new(),
                    cur_cell: String::new(),
                    in_head: false,
                });
            }
            Tag::TableHead => {
                if let Some(t) = &mut self.table {
                    t.in_head = true;
                    t.cur_row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(t) = &mut self.table {
                    t.cur_row.clear();
                }
            }
            Tag::TableCell => {
                if let Some(t) = &mut self.table {
                    t.cur_cell.clear();
                }
            }
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            // Links/images: keep the visible text (child Text events); drop the URL.
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush(),
            TagEnd::Heading(_) => {
                self.flush_soft();
                self.heading = None;
                self.out.push(Line::from(""));
            }
            TagEnd::BlockQuote(_) => {
                self.flush_soft();
                self.in_quote = self.in_quote.saturating_sub(1);
                self.out.push(Line::from(""));
            }
            TagEnd::CodeBlock => {
                self.flush_soft();
                self.in_code_block = false;
                self.out.push(Line::from(""));
            }
            TagEnd::List(_) => {
                self.lists.pop();
                if self.lists.is_empty() {
                    self.out.push(Line::from(""));
                }
            }
            TagEnd::Item => self.flush_soft(),
            TagEnd::TableCell => {
                if let Some(t) = &mut self.table {
                    let cell = std::mem::take(&mut t.cur_cell).trim().to_string();
                    t.cur_row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.header = std::mem::take(&mut t.cur_row);
                    t.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = &mut self.table
                    && !t.in_head
                {
                    let row = std::mem::take(&mut t.cur_row);
                    t.rows.push(row);
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            _ => {}
        }
    }

    // One Text event spans multiple lines; split so each becomes its own indented row.
    fn emit_code_lines(&mut self, text: &str) {
        let style = self.theme.md_code;
        // Drop the block's trailing newline so there's no spurious blank code row.
        for line in text.trim_end_matches('\n').split('\n') {
            self.out.push(Line::from(Span::styled(
                format!("  {}", sanitize(line)),
                style,
            )));
        }
    }

    // Cells wrap within their columns so the grid survives a narrow viewport. When even
    // MIN_COL-wide columns don't fit, rows overflow and the log wraps them.
    fn render_table(&mut self, t: Table) {
        let cols = t
            .aligns
            .len()
            .max(t.header.len())
            .max(t.rows.iter().map(Vec::len).max().unwrap_or(0));
        if cols == 0 {
            return;
        }
        let mut natural = vec![0usize; cols];
        let mut measure = |row: &[String]| {
            for (i, c) in row.iter().enumerate() {
                natural[i] = natural[i].max(c.width());
            }
        };
        measure(&t.header);
        for row in &t.rows {
            measure(row);
        }

        let prefix = self.line_prefix();
        let budget = self.width.saturating_sub(prefix.width() + 3 * (cols - 1));
        let widths = fit_widths(&natural, budget);
        let rule = widths
            .iter()
            .map(|w| "─".repeat(*w))
            .collect::<Vec<_>>()
            .join("─┼─");
        let rule = Line::from(Span::styled(format!("{prefix}{rule}"), self.theme.md_quote));

        if !t.header.is_empty() {
            for line in row_lines(&t.header, &widths, &t.aligns) {
                self.out.push(Line::from(Span::styled(
                    format!("{prefix}{line}"),
                    self.theme.md_heading,
                )));
            }
            self.out.push(rule.clone());
        }
        let body: Vec<Vec<String>> = t
            .rows
            .iter()
            .map(|row| row_lines(row, &widths, &t.aligns))
            .collect();
        let ruled = body.iter().any(|lines| lines.len() > 1);
        for (i, lines) in body.into_iter().enumerate() {
            if ruled && i > 0 {
                self.out.push(rule.clone());
            }
            for line in lines {
                self.out.push(Line::from(format!("{prefix}{line}")));
            }
        }
        self.out.push(Line::from(""));
    }
}

// Water-fill: columns narrower than the shared cap keep their natural width, the rest
// split what's left, with rounding leftovers going to the widest.
fn fit_widths(natural: &[usize], budget: usize) -> Vec<usize> {
    if natural.iter().sum::<usize>() <= budget {
        return natural.to_vec();
    }
    let mut order: Vec<usize> = (0..natural.len()).collect();
    order.sort_by_key(|&i| natural[i]);
    let mut widths = natural.to_vec();
    let mut remaining = budget;
    for (k, &i) in order.iter().enumerate() {
        let left = natural.len() - k;
        if natural[i] * left <= remaining {
            remaining -= natural[i];
            continue;
        }
        let (cap, extra) = (remaining / left, remaining % left);
        for (j, &i) in order[k..].iter().enumerate() {
            widths[i] = cap + usize::from(j >= left - extra);
        }
        break;
    }
    for (w, n) in widths.iter_mut().zip(natural) {
        *w = (*w).max(MIN_COL.min(*n));
    }
    widths
}

// Greedy word wrap; a word wider than the column is broken at character boundaries.
fn wrap_cell(s: &str, width: usize) -> Vec<String> {
    if s.width() <= width {
        return vec![s.to_string()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    for word in s.split_whitespace() {
        if !cur.is_empty() && cur.width() + 1 + word.width() <= width {
            cur.push(' ');
            cur.push_str(word);
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
        }
        if word.width() <= width {
            cur.push_str(word);
            continue;
        }
        for c in word.chars() {
            if !cur.is_empty() && cur.width() + c.width().unwrap_or(0) > width {
                lines.push(std::mem::take(&mut cur));
            }
            cur.push(c);
        }
    }
    lines.push(cur);
    lines
}

fn row_lines(cells: &[String], widths: &[usize], aligns: &[Alignment]) -> Vec<String> {
    let wrapped: Vec<Vec<String>> = widths
        .iter()
        .enumerate()
        .map(|(i, w)| wrap_cell(cells.get(i).map(String::as_str).unwrap_or(""), *w))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    (0..height)
        .map(|l| {
            wrapped
                .iter()
                .zip(widths)
                .enumerate()
                .map(|(i, (cell, w))| {
                    let text = cell.get(l).map(String::as_str).unwrap_or("");
                    let align = aligns.get(i).copied().unwrap_or(Alignment::None);
                    pad_cell(text, *w, align)
                })
                .collect::<Vec<_>>()
                .join(" │ ")
        })
        .collect()
}

fn pad_cell(s: &str, width: usize, align: Alignment) -> String {
    let pad = width.saturating_sub(s.width());
    match align {
        Alignment::Right => format!("{}{s}", " ".repeat(pad)),
        Alignment::Center => {
            let left = pad / 2;
            format!("{}{s}{}", " ".repeat(left), " ".repeat(pad - left))
        }
        _ => format!("{s}{}", " ".repeat(pad)),
    }
}

// ratatui garbles a literal tab/newline/control char on repaint.
fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\n' => out.push(' '),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Parse `text` as CommonMark and render to styled lines, trimming the trailing
/// blank so the caller's inter-entry spacing isn't doubled. `width` is the log
/// viewport's inner width.
pub fn render(text: &str, theme: &Theme, width: usize) -> Vec<Line<'static>> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    let mut r = Renderer::new(theme, width);
    for ev in Parser::new_ext(text, opts) {
        r.handle(ev);
    }
    r.flush_soft();
    while matches!(r.out.last(), Some(l) if line_is_blank(l)) {
        r.out.pop();
    }
    r.out
}

fn line_is_blank(line: &Line<'_>) -> bool {
    line.spans.iter().all(|s| s.content.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: &str = "\
| | GDK | Caproni |
|---|---|---|
| Invocation | gdk rails runner /scripts/run_mirror_import.rb … (docker-cmd.sh:250), a process for the import alone | loaded inside one long gitlab-rails runner process, after the setup steps |
| Where Postgres, Gitaly, and Redis run | the same VM, over local connections | other pods, over the pod network |
| CPU | n4-highcpu-16 (Emerald Rapids) | e2-standard-8 (Broadwell) |
";

    fn plain(text: &str, width: usize) -> Vec<String> {
        render(text, &Theme::builtin(true), width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn separator_columns(line: &str) -> Vec<usize> {
        let mut col = 0;
        let mut out = Vec::new();
        for c in line.chars() {
            if c == '│' || c == '┼' {
                out.push(col);
            }
            col += c.width().unwrap_or(0);
        }
        out
    }

    fn assert_grid(lines: &[String], width: usize) {
        let first = separator_columns(&lines[0]);
        assert!(!first.is_empty());
        for line in lines {
            assert!(line.width() <= width, "{line:?} wider than {width}");
            assert_eq!(separator_columns(line), first, "{line:?}");
        }
    }

    #[test]
    fn fitting_table_is_unchanged() {
        let lines = plain("| a | bb |\n|---|---:|\n| ccc | d |\n| e | f |\n", 80);
        assert_eq!(
            lines,
            ["a   │ bb", "────┼───", "ccc │  d", "e   │  f"].map(String::from)
        );
    }

    #[test]
    fn real_table_fits_width_and_aligns() {
        for width in [120, 80] {
            let lines = plain(REAL, width);
            assert_grid(&lines, width);
            assert!(lines.len() > 5, "expected wrapped rows");
        }
    }

    #[test]
    fn only_wide_columns_shrink() {
        assert_eq!(fit_widths(&[5, 50, 30], 45), vec![5, 20, 20]);
        assert_eq!(fit_widths(&[5, 50, 30], 46), vec![5, 21, 20]);
        assert_eq!(fit_widths(&[5, 50, 10], 40), vec![5, 25, 10]);
    }

    #[test]
    fn long_word_is_hard_broken() {
        assert_eq!(wrap_cell("ab abcdefghij", 4), ["ab", "abcd", "efgh", "ij"]);
        let lines = plain(
            &format!("| x | y |\n|---|---|\n| a | {} |\n", "z".repeat(40)),
            20,
        );
        assert_grid(&lines, 20);
    }

    #[test]
    fn rules_only_between_wrapped_rows() {
        let fits = plain("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n", 80);
        assert_eq!(fits.iter().filter(|l| l.contains('┼')).count(), 1);
        let wrapped = plain(REAL, 80);
        assert_eq!(wrapped.iter().filter(|l| l.contains('┼')).count(), 3);
    }

    #[test]
    fn wide_chars_align() {
        let text = "| 名前 | note |\n|---|---|\n| 日本語のテキストです | a b c d e f g h i j k l |\n| x | y |\n";
        let lines = plain(text, 30);
        assert_grid(&lines, 30);
    }

    #[test]
    fn many_columns_on_tiny_width_fall_back() {
        let header = "| aaaaaaaaaa ".repeat(10) + "|\n" + &"|---".repeat(10) + "|\n";
        let lines = plain(&header, 20);
        assert_eq!(separator_columns(&lines[0]).len(), 9);
        assert!(lines[0].width() > 20);
    }
}
