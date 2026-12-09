//! Render GitHub-flavoured markdown into pre-wrapped ratatui lines.
//!
//! Supports headings, emphasis, inline code, code blocks, block quotes and
//! GitHub alerts, nested/ordered/task lists, tables (box-drawn, with cell
//! wrapping), rules, images, and strips raw HTML / comments.

use crate::theme::*;
use pulldown_cmark::{
    Alignment, BlockQuoteKind, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd,
};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub fn render(md: &str, width: u16) -> Vec<Line<'static>> {
    let md = md.replace("\r\n", "\n").replace('\t', "    ");
    let mut r = Renderer::new((width as usize).max(12));
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_GFM;
    for ev in Parser::new_ext(&md, opts) {
        r.event(ev);
    }
    r.finish()
}

// ---------------------------------------------------------------------------
// Wrapping helpers (also used by the UI for titles / metadata)
// ---------------------------------------------------------------------------

pub fn spans_width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

fn push_merged(line: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = line.last_mut()
        && last.style == style
    {
        let mut s = last.content.to_string();
        s.push_str(text);
        last.content = s.into();
        return;
    }
    line.push(Span::styled(text.to_string(), style));
}

fn trim_end(line: &mut Vec<Span<'static>>) {
    while let Some(last) = line.last_mut() {
        let t = last.content.trim_end_matches(' ').to_string();
        if t.is_empty() {
            line.pop();
        } else {
            last.content = t.into();
            break;
        }
    }
}

/// Split on ASCII spaces, keeping the spaces as their own tokens. Non-breaking
/// spaces are deliberately not split on.
fn tokens(s: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut start = 0;
    let mut in_space = None;
    for (i, c) in s.char_indices() {
        let sp = c == ' ';
        if in_space.is_some_and(|p| p != sp) {
            out.push(&s[start..i]);
            start = i;
        }
        in_space = Some(sp);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// Greedy word wrap of styled spans to `width` columns.
pub fn wrap(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<Span<'static>>> = vec![vec![]];
    let mut w = 0;
    for span in spans {
        for tok in tokens(&span.content) {
            let tw = tok.width();
            if tok.starts_with(' ') {
                if w == 0 {
                    continue;
                }
                if w + tw > width {
                    lines.push(vec![]);
                    w = 0;
                    continue;
                }
                push_merged(lines.last_mut().unwrap(), tok, span.style);
                w += tw;
                continue;
            }
            if w + tw > width && w > 0 {
                trim_end(lines.last_mut().unwrap());
                lines.push(vec![]);
                w = 0;
            }
            if tw > width {
                for ch in tok.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if w + cw > width && w > 0 {
                        lines.push(vec![]);
                        w = 0;
                    }
                    push_merged(
                        lines.last_mut().unwrap(),
                        ch.encode_utf8(&mut [0; 4]),
                        span.style,
                    );
                    w += cw;
                }
            } else {
                push_merged(lines.last_mut().unwrap(), tok, span.style);
                w += tw;
            }
        }
    }
    for l in &mut lines {
        trim_end(l);
    }
    lines
}

/// Highlight @mentions and #123 references in plain text.
fn highlight_refs(text: &str, base: Style, out: &mut Vec<Span<'static>>) {
    let chars: Vec<char> = text.chars().collect();
    let mut buf = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let boundary = i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '/');
        let next = chars.get(i + 1).copied();
        let is_ref = boundary
            && match c {
                '@' => next.is_some_and(|n| n.is_ascii_alphanumeric()),
                '#' => next.is_some_and(|n| n.is_ascii_digit()),
                _ => false,
            };
        if is_ref {
            let mut j = i + 1;
            while j < chars.len()
                && (if c == '#' {
                    chars[j].is_ascii_digit()
                } else {
                    chars[j].is_ascii_alphanumeric() || chars[j] == '-'
                })
            {
                j += 1;
            }
            if !buf.is_empty() {
                out.push(Span::styled(std::mem::take(&mut buf), base));
            }
            let color = if c == '@' { PEACH } else { ACCENT };
            out.push(Span::styled(
                chars[i..j].iter().collect::<String>(),
                base.fg(color).bold(),
            ));
            i = j;
            continue;
        }
        buf.push(c);
        i += 1;
    }
    if !buf.is_empty() {
        out.push(Span::styled(buf, base));
    }
}

// ---------------------------------------------------------------------------
// Renderer
// ---------------------------------------------------------------------------

struct Prefix {
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
    used: bool,
}

#[derive(Default)]
struct TableBuf {
    aligns: Vec<Alignment>,
    rows: Vec<Vec<Vec<Span<'static>>>>,
    row: Vec<Vec<Span<'static>>>,
    has_header: bool,
}

struct Renderer {
    width: usize,
    out: Vec<Line<'static>>,
    cur: Vec<Span<'static>>,
    styles: Vec<Style>,
    prefixes: Vec<Prefix>,
    lists: Vec<Option<u64>>,
    code: Option<(String, String)>,
    table: Option<TableBuf>,
    heading: Option<HeadingLevel>,
    in_html_comment: bool,
}

impl Renderer {
    fn new(width: usize) -> Self {
        Renderer {
            width,
            out: vec![],
            cur: vec![],
            styles: vec![Style::new().fg(TEXT)],
            prefixes: vec![],
            lists: vec![],
            code: None,
            table: None,
            heading: None,
            in_html_comment: false,
        }
    }

    fn style(&self) -> Style {
        self.styles
            .iter()
            .fold(Style::new(), |acc, s| acc.patch(*s))
    }

    fn push_style(&mut self, s: Style) {
        self.styles.push(s);
    }

    fn pop_style(&mut self) {
        if self.styles.len() > 1 {
            self.styles.pop();
        }
    }

    fn prefix(&mut self, consume: bool) -> Vec<Span<'static>> {
        let mut out = vec![];
        for p in &mut self.prefixes {
            if consume && !p.used {
                p.used = true;
                out.extend(p.first.iter().cloned());
            } else {
                out.extend(p.rest.iter().cloned());
            }
        }
        out
    }

    fn avail(&self) -> usize {
        let pw: usize = self.prefixes.iter().map(|p| spans_width(&p.rest)).sum();
        self.width.saturating_sub(pw).max(8)
    }

    /// Emit the current inline buffer as wrapped lines.
    fn flush(&mut self) {
        if self.cur.is_empty() {
            return;
        }
        let spans = std::mem::take(&mut self.cur);
        let avail = self.avail();
        for (i, l) in wrap(&spans, avail).into_iter().enumerate() {
            let mut line = self.prefix(i == 0);
            line.extend(l);
            self.out.push(Line::from(line));
        }
    }

    fn blank(&mut self) {
        if self
            .out
            .last()
            .is_none_or(|l| spans_width(&l.spans) == 0 || is_blank(l))
        {
            return;
        }
        let mut p = self.prefix(false);
        trim_end(&mut p);
        self.out.push(Line::from(p));
    }

    fn end_block(&mut self) {
        self.flush();
        if self.lists.is_empty() {
            self.blank();
        }
    }

    fn text(&mut self, t: &str) {
        if let Some((_, code)) = &mut self.code {
            code.push_str(t);
            return;
        }
        let t = t.replace('\n', " ");
        let style = self.style();
        if self.heading.is_some() || style.add_modifier.contains(Modifier::UNDERLINED) {
            self.cur.push(Span::styled(t, style));
        } else {
            highlight_refs(&t, style, &mut self.cur);
        }
    }

    fn html(&mut self, raw: &str) {
        let mut s = raw;
        let mut text = String::new();
        loop {
            if self.in_html_comment {
                match s.find("-->") {
                    Some(i) => {
                        self.in_html_comment = false;
                        s = &s[i + 3..];
                    }
                    None => return self.push_html_text(&text),
                }
            }
            match s.find('<') {
                None => {
                    text.push_str(s);
                    break;
                }
                Some(i) => {
                    text.push_str(&s[..i]);
                    s = &s[i..];
                    if s.starts_with("<!--") {
                        self.in_html_comment = true;
                        s = &s[4..];
                        continue;
                    }
                    let end = s.find('>').map(|e| e + 1).unwrap_or(s.len());
                    let tag = s[1..end.saturating_sub(1).max(1)].trim().to_lowercase();
                    let name = tag
                        .trim_start_matches('/')
                        .split([' ', '/'])
                        .next()
                        .unwrap_or("");
                    match name {
                        "br" => {
                            self.push_html_text(&std::mem::take(&mut text));
                            self.flush();
                        }
                        "img" => text.push_str("[image]"),
                        _ => {}
                    }
                    s = &s[end..];
                }
            }
        }
        self.push_html_text(&text);
    }

    fn push_html_text(&mut self, t: &str) {
        let t = decode_entities(t.trim_matches('\n'));
        if !t.trim().is_empty() {
            let style = self.style();
            self.cur.push(Span::styled(t.replace('\n', " "), style));
        }
    }

    fn event(&mut self, ev: Event) {
        match ev {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Text(t) => self.text(&t),
            Event::Code(t) => {
                let s = self.style().patch(Style::new().fg(PEACH).bg(MANTLE));
                self.cur.push(Span::styled(t.to_string(), s));
            }
            Event::Html(t) | Event::InlineHtml(t) => self.html(&t),
            Event::SoftBreak => self.cur.push(Span::styled(" ", self.style())),
            Event::HardBreak => self.flush(),
            Event::Rule => {
                self.flush();
                self.blank();
                let mut line = self.prefix(true);
                line.push(Span::styled(
                    "─".repeat(self.avail()),
                    Style::new().fg(SURFACE),
                ));
                self.out.push(Line::from(line));
                self.blank();
            }
            Event::TaskListMarker(done) => {
                let (sym, c) = if done {
                    ("☑ ", GREEN)
                } else {
                    ("☐ ", OVERLAY)
                };
                self.cur.push(Span::styled(sym, Style::new().fg(c)));
            }
            // Footnotes and maths aren't enabled in the parser options.
            Event::FootnoteReference(_) | Event::InlineMath(_) | Event::DisplayMath(_) => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph => {}
            Tag::Heading { level, .. } => {
                self.flush();
                self.blank();
                self.heading = Some(level);
                let s = match level {
                    HeadingLevel::H1 => Style::new().fg(MAUVE).bold(),
                    HeadingLevel::H2 => Style::new().fg(MAUVE).bold(),
                    HeadingLevel::H3 => Style::new().fg(ACCENT).bold(),
                    _ => Style::new().fg(SUBTEXT).bold(),
                };
                self.push_style(s);
            }
            Tag::BlockQuote(kind) => {
                self.flush();
                let (color, title) = match kind {
                    Some(BlockQuoteKind::Note) => (ACCENT, Some("ⓘ Note")),
                    Some(BlockQuoteKind::Tip) => (GREEN, Some("✦ Tip")),
                    Some(BlockQuoteKind::Important) => (MAUVE, Some("❢ Important")),
                    Some(BlockQuoteKind::Warning) => (YELLOW, Some("⚠ Warning")),
                    Some(BlockQuoteKind::Caution) => (RED, Some("⊘ Caution")),
                    None => (OVERLAY, None),
                };
                let bar = vec![Span::styled("▎ ", Style::new().fg(color))];
                self.prefixes.push(Prefix {
                    first: bar.clone(),
                    rest: bar,
                    used: false,
                });
                if let Some(t) = title {
                    self.cur
                        .push(Span::styled(t, Style::new().fg(color).bold()));
                    self.flush();
                }
                if kind.is_none() {
                    self.push_style(Style::new().fg(SUBTEXT).italic());
                } else {
                    self.push_style(Style::new());
                }
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        l.split(',').next().unwrap_or("").trim().to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
            }
            Tag::List(start) => {
                self.flush();
                self.lists.push(start);
            }
            Tag::Item => {
                self.flush();
                let depth = self.lists.len().saturating_sub(1);
                let bullet = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        let b = format!("{n}. ");
                        *n += 1;
                        Span::styled(b, Style::new().fg(ACCENT).bold())
                    }
                    _ => Span::styled(
                        format!("{} ", ["•", "◦", "▪"][depth % 3]),
                        Style::new().fg(ACCENT),
                    ),
                };
                let w = bullet.content.width();
                self.prefixes.push(Prefix {
                    first: vec![bullet],
                    rest: vec![Span::raw(" ".repeat(w))],
                    used: false,
                });
            }
            Tag::Emphasis => self.push_style(Style::new().italic()),
            Tag::Strong => self.push_style(Style::new().bold()),
            Tag::Strikethrough => self.push_style(Style::new().crossed_out().fg(OVERLAY)),
            Tag::Link { .. } => self.push_style(Style::new().fg(TEAL).underlined()),
            Tag::Image { .. } => {
                self.cur
                    .push(Span::styled("[image: ", Style::new().fg(OVERLAY)));
                self.push_style(Style::new().fg(OVERLAY).italic());
            }
            Tag::Table(aligns) => {
                self.flush();
                self.table = Some(TableBuf {
                    aligns,
                    ..Default::default()
                });
            }
            Tag::TableHead | Tag::TableRow | Tag::TableCell => {}
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.end_block(),
            TagEnd::Heading(level) => {
                self.flush();
                self.pop_style();
                self.heading = None;
                if matches!(level, HeadingLevel::H1 | HeadingLevel::H2) {
                    let (ch, c) = if level == HeadingLevel::H1 {
                        ("━", MAUVE)
                    } else {
                        ("─", SURFACE)
                    };
                    let mut line = self.prefix(false);
                    line.push(Span::styled(ch.repeat(self.avail()), Style::new().fg(c)));
                    self.out.push(Line::from(line));
                }
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::BlockQuote(_) => {
                self.flush();
                // drop a trailing quote-only blank line
                if self.out.last().is_some_and(is_blank) {
                    self.out.pop();
                }
                self.prefixes.pop();
                self.pop_style();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, code)) = self.code.take() {
                    self.render_code(&lang, &code);
                }
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::List(_) => {
                self.flush();
                self.lists.pop();
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            TagEnd::Item => {
                self.flush();
                self.prefixes.pop();
            }
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link => {
                self.pop_style()
            }
            TagEnd::Image => {
                self.pop_style();
                self.cur.push(Span::styled("]", Style::new().fg(OVERLAY)));
            }
            TagEnd::HtmlBlock => self.end_block(),
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.cur);
                if let Some(t) = &mut self.table {
                    t.row.push(cell);
                }
            }
            TagEnd::TableHead => {
                if let Some(t) = &mut self.table {
                    t.rows.push(std::mem::take(&mut t.row));
                    t.has_header = true;
                }
            }
            TagEnd::TableRow => {
                if let Some(t) = &mut self.table {
                    t.rows.push(std::mem::take(&mut t.row));
                }
            }
            TagEnd::Table => {
                if let Some(t) = self.table.take() {
                    self.render_table(t);
                }
                if self.lists.is_empty() {
                    self.blank();
                }
            }
            _ => {}
        }
    }

    fn render_code(&mut self, lang: &str, code: &str) {
        let avail = self.avail();
        let bg = Style::new().bg(MANTLE);
        let inner = avail.saturating_sub(2).max(1);
        let pad = |mut spans: Vec<Span<'static>>, used: usize| {
            spans.push(Span::styled(" ".repeat(avail.saturating_sub(used)), bg));
            spans
        };
        // header strip with the language name
        let label = if lang.is_empty() {
            String::new()
        } else {
            format!(" {lang} ")
        };
        let mut head = self.prefix(true);
        head.extend(pad(
            vec![Span::styled(
                label.clone(),
                Style::new().fg(OVERLAY).bg(MANTLE).italic(),
            )],
            label.width(),
        ));
        self.out.push(Line::from(head));
        for raw in code.trim_end_matches('\n').split('\n') {
            // hard-wrap long lines by character
            let mut chunks = vec![String::new()];
            let mut w = 0;
            for ch in raw.chars() {
                let cw = ch.width().unwrap_or(0);
                if w + cw > inner {
                    chunks.push(String::new());
                    w = 0;
                }
                chunks.last_mut().unwrap().push(ch);
                w += cw;
            }
            for chunk in chunks {
                let mut line = self.prefix(true);
                let used = chunk.width() + 1;
                line.push(Span::styled(" ", bg));
                line.extend(pad(
                    vec![Span::styled(chunk, Style::new().fg(GREEN).bg(MANTLE))],
                    used,
                ));
                self.out.push(Line::from(line));
            }
        }
        let mut foot = self.prefix(true);
        foot.extend(pad(vec![], 0));
        self.out.push(Line::from(foot));
    }

    fn render_table(&mut self, t: TableBuf) {
        let ncols = t.rows.iter().map(Vec::len).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let avail = self.avail();
        let mut widths = vec![1usize; ncols];
        for row in &t.rows {
            for (c, cell) in row.iter().enumerate() {
                widths[c] = widths[c].max(spans_width(cell));
            }
        }
        // Shrink the widest columns until the table fits. The budget is at
        // least 3 per column, so the widest column never drops below 3.
        let overhead = 3 * ncols + 1;
        let budget = avail.saturating_sub(overhead).max(ncols * 3);
        while widths.iter().sum::<usize>() > budget {
            let (i, _) = widths.iter().enumerate().max_by_key(|(_, w)| **w).unwrap();
            widths[i] -= 1;
        }

        let border = Style::new().fg(OVERLAY);
        let rule = |l: &str, m: &str, r: &str| {
            let mut s = String::from(l);
            for (i, w) in widths.iter().enumerate() {
                s.push_str(&"─".repeat(w + 2));
                s.push_str(if i + 1 == ncols { r } else { m });
            }
            Span::styled(s, border)
        };

        let mut lines: Vec<Vec<Span<'static>>> = vec![vec![rule("╭", "┬", "╮")]];
        for (ri, row) in t.rows.iter().enumerate() {
            let header = t.has_header && ri == 0;
            let wrapped: Vec<Vec<Vec<Span<'static>>>> = (0..ncols)
                .map(|c| {
                    let cell = row.get(c).cloned().unwrap_or_default();
                    let cell = if header {
                        cell.into_iter()
                            .map(|s| {
                                let st = s.style.fg(ACCENT).bold();
                                s.style(st)
                            })
                            .collect()
                    } else {
                        cell
                    };
                    wrap(&cell, widths[c])
                })
                .collect();
            let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
            for k in 0..height {
                let mut line = vec![Span::styled("│", border)];
                for c in 0..ncols {
                    let content = wrapped[c].get(k).cloned().unwrap_or_default();
                    let used = spans_width(&content);
                    let gap = widths[c].saturating_sub(used);
                    let align = if header {
                        Alignment::Left
                    } else {
                        t.aligns.get(c).copied().unwrap_or(Alignment::None)
                    };
                    let (lp, rp) = match align {
                        Alignment::Right => (gap, 0),
                        Alignment::Center => (gap / 2, gap - gap / 2),
                        _ => (0, gap),
                    };
                    line.push(Span::raw(" ".repeat(lp + 1)));
                    line.extend(content);
                    line.push(Span::raw(" ".repeat(rp + 1)));
                    line.push(Span::styled("│", border));
                }
                lines.push(line);
            }
            if header {
                lines.push(vec![rule("├", "┼", "┤")]);
            }
        }
        lines.push(vec![rule("╰", "┴", "╯")]);

        for l in lines {
            let mut line = self.prefix(true);
            line.extend(l);
            self.out.push(Line::from(line));
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush();
        while self.out.last().is_some_and(is_blank) {
            self.out.pop();
        }
        while self.out.first().is_some_and(is_blank) {
            self.out.remove(0);
        }
        self.out
    }
}

fn is_blank(l: &Line) -> bool {
    l.spans
        .iter()
        .all(|s| s.content.trim().is_empty() || s.content.trim() == "▎")
}

fn decode_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn wraps_words() {
        let w = wrap(&[Span::raw("hello world this is text")], 11);
        let s: Vec<String> = w
            .iter()
            .map(|l| l.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(s, vec!["hello world", "this is", "text"]);
    }

    #[test]
    fn renders_table() {
        let out = plain(&render("| a | bb |\n|---|---:|\n| 1 | 2 |\n", 40));
        assert_eq!(
            out,
            vec![
                "╭───┬────╮",
                "│ a │ bb │",
                "├───┼────┤",
                "│ 1 │  2 │",
                "╰───┴────╯"
            ]
        );
    }

    #[test]
    fn renders_lists_and_strips_comments() {
        let out = plain(&render(
            "<!-- hidden\nstuff -->\n- one\n- two\n  1. nested\n",
            40,
        ));
        assert_eq!(out, vec!["• one", "• two", "  1. nested"]);
    }

    fn joined(md: &str, width: u16) -> String {
        plain(&render(md, width)).join("\n")
    }

    #[test]
    fn headings_get_rules() {
        let out = plain(&render(
            "# One\n\n## Two\n\n### Three\n\n#### Four\n\nbody",
            20,
        ));
        assert_eq!(
            out,
            vec![
                "One",
                &"━".repeat(20),
                "",
                "Two",
                &"─".repeat(20),
                "",
                "Three",
                "",
                "Four",
                "",
                "body",
            ]
        );
    }

    #[test]
    fn block_quotes_and_alerts() {
        let out = plain(&render("> quoted\n> text\n\nafter", 40));
        assert_eq!(out, vec!["▎ quoted text", "", "after"]);

        for (kind, title) in [
            ("NOTE", "ⓘ Note"),
            ("TIP", "✦ Tip"),
            ("IMPORTANT", "❢ Important"),
            ("WARNING", "⚠ Warning"),
            ("CAUTION", "⊘ Caution"),
        ] {
            let out = plain(&render(&format!("> [!{kind}]\n> careful\n"), 40));
            assert_eq!(
                out,
                vec![format!("▎ {title}"), "▎ careful".into()],
                "{kind}"
            );
        }
    }

    #[test]
    fn code_blocks() {
        let out = plain(&render("```rust,ignore\nfn main() {}\n```\n", 20));
        assert_eq!(
            out,
            vec![
                format!(" rust {}", " ".repeat(14)),
                format!(" fn main() {{}}{}", " ".repeat(7)),
            ]
        );
        // an unlabelled header strip is trimmed as leading blank space; the
        // footer strip doubles as the gap before the next block
        let out = plain(&render("```\nx\n```\n\nafter", 20));
        assert_eq!(
            out,
            vec![
                format!(" x{}", " ".repeat(18)),
                " ".repeat(20),
                "after".into()
            ]
        );
        // indented code has no language label; long lines hard-wrap
        let out = plain(&render("    abcdefghijklmnopqrstuvwxyz\n", 12));
        assert_eq!(out, vec![" abcdefghij ", " klmnopqrst ", " uvwxyz     "]);
    }

    #[test]
    fn inline_styles() {
        let lines = render("*em* **strong** ~~gone~~ `code` [link](https://x.y)", 80);
        assert_eq!(plain(&lines), vec!["em strong gone code link"]);
        let style_of = |text: &str| {
            lines[0]
                .spans
                .iter()
                .find(|s| s.content == text)
                .unwrap_or_else(|| panic!("no span {text:?} in {lines:?}"))
                .style
        };
        assert!(style_of("em").add_modifier.contains(Modifier::ITALIC));
        assert!(style_of("strong").add_modifier.contains(Modifier::BOLD));
        assert!(
            style_of("gone")
                .add_modifier
                .contains(Modifier::CROSSED_OUT)
        );
        assert_eq!(style_of("code").bg, Some(MANTLE));
        assert!(style_of("link").add_modifier.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn mentions_and_issue_refs_are_highlighted() {
        let lines = render(
            "Thanks @octo-cat, fixes #42 not a#1 or owner/repo#3 or #x",
            80,
        );
        let refs: Vec<_> = lines[0]
            .spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::BOLD))
            .map(|s| (s.content.to_string(), s.style.fg))
            .collect();
        assert_eq!(
            refs,
            vec![
                ("@octo-cat".to_string(), Some(PEACH)),
                ("#42".to_string(), Some(ACCENT)),
            ]
        );
        // headings and links are left alone
        let lines = render("# About #42\n\n[@me](https://x.y)", 80);
        assert!(
            lines
                .iter()
                .all(|l| l.spans.iter().all(|s| s.content != "#42"))
        );
        assert!(
            lines
                .iter()
                .all(|l| l.spans.iter().all(|s| s.style.fg != Some(PEACH)))
        );
    }

    #[test]
    fn task_lists_ordered_lists_and_rules() {
        let out = plain(&render(
            "- [x] done\n- [ ] todo\n\n---\n\n3. three\n4. four\n   - deep\n     - deeper\n",
            30,
        ));
        assert_eq!(
            out,
            vec![
                "• ☑ done",
                "• ☐ todo",
                "",
                &"─".repeat(30),
                "",
                "3. three",
                "4. four",
                "   ◦ deep",
                "     ▪ deeper",
            ]
        );
    }

    #[test]
    fn list_items_wrap_under_their_bullet() {
        let out = plain(&render("- alpha beta gamma delta\n", 14));
        assert_eq!(out, vec!["• alpha beta", "  gamma delta"]);
    }

    #[test]
    fn code_and_quotes_inside_lists() {
        let out = plain(&render("- item\n\n  ```\n  x\n  ```\n- > q\n", 20));
        assert_eq!(out[0], "• item");
        assert!(
            out[1].starts_with("  ") && out[1].trim().is_empty(),
            "{out:?}"
        );
        assert_eq!(out[2].trim_end(), "   x");
        assert!(out.contains(&"• ▎ q".to_string()), "{out:?}");
    }

    #[test]
    fn images() {
        assert_eq!(
            joined("![alt text](https://x.y/a.png)", 40),
            "[image: alt text]"
        );
        assert_eq!(joined("<img src=\"a.png\"> after", 40), "[image] after");
    }

    #[test]
    fn html_is_stripped_and_entities_decoded() {
        assert_eq!(
            joined(
                "<details><summary>More</summary>\n\nHidden &amp; shown\n\n</details>",
                40
            ),
            "More\n\nHidden & shown"
        );
        assert_eq!(joined("a<br>b<br/>c", 40), "a\nb\nc");
        assert_eq!(
            joined("<p>&lt;tag&gt; &quot;q&quot; &#39;s&#39;&nbsp;x</p>", 40),
            "<tag> \"q\" 's' x"
        );
        assert_eq!(joined("before <!-- inline --> after", 40), "before  after");
        // not valid HTML, so pulldown-cmark leaves it as text
        assert_eq!(joined("text <unclosed", 40), "text <unclosed");
    }

    #[test]
    fn html_comment_spanning_blocks() {
        let out = joined("<!-- start\n\nstill hidden\n\n-->\nvisible", 40);
        assert_eq!(out, "visible");
    }

    #[test]
    fn hard_breaks_and_crlf() {
        assert_eq!(joined("one  \r\ntwo\r\nthree", 40), "one\ntwo three");
        assert_eq!(joined("\tindented\ttab", 40).trim(), "indented    tab");
    }

    #[test]
    fn wide_tables_shrink_and_wrap_cells() {
        let out = plain(&render(
            "| name | description |\n|:-:|---|\n| x | a fairly long description here |\n",
            24,
        ));
        assert!(out.iter().all(|l| l.width() <= 24), "{out:#?}");
        assert!(out.len() > 5, "cells wrapped onto extra lines: {out:#?}");
        // centred column
        assert!(
            out[3].starts_with("│  x  │") || out[3].contains(" x "),
            "{out:#?}"
        );
    }

    #[test]
    fn table_without_body_rows_and_ragged_rows() {
        let out = plain(&render("| a | b |\n|---|---|\n| 1 |\n", 40));
        assert_eq!(out[3], "│ 1 │   │");
    }

    #[test]
    fn wrap_breaks_overlong_words_and_skips_leading_space() {
        let s = |w: Vec<Vec<Span>>| {
            w.iter()
                .map(|l| l.iter().map(|s| s.content.as_ref()).collect::<String>())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            s(wrap(&[Span::raw("abcdefgh")], 3)),
            vec!["abc", "def", "gh"]
        );
        assert_eq!(s(wrap(&[Span::raw("   lead")], 10)), vec!["lead"]);
        assert_eq!(s(wrap(&[Span::raw("ab    cd")], 4)), vec!["ab", "cd"]);
        assert_eq!(
            s(wrap(&[Span::raw("a\u{a0}b c")], 3)),
            vec!["a\u{a0}b", "c"]
        );
        assert_eq!(s(wrap(&[], 0)), vec![""]);
    }

    #[test]
    fn narrow_widths_have_a_floor() {
        let out = plain(&render("hello world", 1));
        assert_eq!(out, vec!["hello world"]);
    }

    #[test]
    fn empty_input() {
        assert!(render("", 40).is_empty());
        assert!(render("\n\n<!-- only a comment -->\n", 40).is_empty());
    }
}
