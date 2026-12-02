//! Rendering.

use crate::app::{App, ISSUE_STATES, Mode, PR_STATES, Tab};
use crate::github::{Checks, Issue, Label, PullRequest, author_login};
use crate::markdown::{self, wrap};
use crate::theme::*;
use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Table, Wrap,
};

const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn draw(f: &mut Frame, app: &mut App) {
    f.render_widget(Block::new().style(Style::new().bg(BASE).fg(TEXT)), f.area());

    let [header, tabs, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, app, header);
    draw_tabs(f, app, tabs);

    // Side-by-side list + preview when there's room, stacked otherwise.
    let (list_area, detail_area) = if !app.show_detail {
        (body, None)
    } else if body.width >= 100 {
        let [a, b] = Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)])
            .areas(body);
        (a, Some(b))
    } else if body.height > 16 {
        let [a, b] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
        (a, Some(b))
    } else {
        (body, None)
    };
    app.detail_area = detail_area;

    match app.tab {
        Tab::Prs => draw_prs(f, app, list_area),
        Tab::Issues => draw_issues(f, app, list_area),
    }
    if let Some(area) = detail_area {
        draw_detail(f, app, area);
    }
    draw_footer(f, app, footer);

    match &app.mode {
        Mode::ConfirmMerge {
            number,
            title,
            warning,
        } => draw_merge_popup(f, *number, title, warning.as_deref()),
        Mode::Help => draw_help(f),
        _ => {}
    }
}

fn draw_header(f: &mut Frame, app: &App, area: Rect) {
    let left = Line::from(Span::styled(
        " ⎇ git-workbench ",
        Style::new().fg(BASE).bg(ACCENT).bold(),
    ));
    f.render_widget(Paragraph::new(left), area);

    // Activity indicators, then the repo name pinned to the top-right corner.
    let spin = SPINNER[app.tick % SPINNER.len()];
    let mut right = vec![];
    if !app.merging.is_empty() {
        let prs = app
            .merging
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(" ");
        right.push(Span::styled(
            format!("{spin} merging {prs}  "),
            Style::new().fg(MAUVE),
        ));
    }
    if app.loading_prs || app.loading_issues {
        right.push(Span::styled(
            format!("{spin} loading  "),
            Style::new().fg(YELLOW),
        ));
    }
    right.push(Span::styled(
        format!(" {} ", app.repo),
        Style::new().fg(TEXT).bg(SURFACE).bold(),
    ));
    f.render_widget(
        Paragraph::new(Line::from(right)).alignment(Alignment::Right),
        area,
    );
}

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let count = |n: usize, total: usize| {
        if n == total {
            format!("{n}")
        } else {
            format!("{n}/{total}")
        }
    };
    let pill = |label: &str, n: String, state: &str, selected: bool| -> Vec<Span<'static>> {
        let (fg, bg, badge_fg, badge_bg) = if selected {
            (BASE, ACCENT, BASE, LAVENDER)
        } else {
            (SUBTEXT, SURFACE, TEXT, OVERLAY)
        };
        let mut label_style = Style::new().fg(fg).bg(bg);
        if selected {
            label_style = label_style.bold();
        }
        vec![
            Span::styled(
                if selected { " ▸ " } else { "   " },
                Style::new().fg(fg).bg(bg),
            ),
            Span::styled(format!("{label} "), label_style),
            Span::styled(
                format!(" {n} "),
                Style::new().fg(badge_fg).bg(badge_bg).bold(),
            ),
            Span::styled(format!(" {state} "), Style::new().fg(fg).bg(bg).italic()),
        ]
    };

    let mut spans = vec![Span::raw(" ")];
    spans.extend(pill(
        "Pull Requests",
        count(app.visible_prs().len(), app.prs.len()),
        PR_STATES[app.pr_state],
        app.tab == Tab::Prs,
    ));
    spans.push(Span::raw("  "));
    spans.extend(pill(
        "Issues",
        count(app.visible_issues().len(), app.issues.len()),
        ISSUE_STATES[app.issue_state],
        app.tab == Tab::Issues,
    ));

    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(OVERLAY))
        .title_bottom(
            Line::from(vec![
                Span::styled(" tab ", Style::new().fg(SUBTEXT)),
                Span::styled("switch  ", Style::new().fg(OVERLAY)),
                Span::styled("s ", Style::new().fg(SUBTEXT)),
                Span::styled("state ", Style::new().fg(OVERLAY)),
            ])
            .right_aligned(),
        );

    if !app.filter.is_empty() || matches!(app.mode, Mode::Filter) {
        let cursor = if matches!(app.mode, Mode::Filter) {
            "█"
        } else {
            ""
        };
        block = block.title_top(
            Line::from(vec![
                Span::styled(" / ", Style::new().fg(BASE).bg(PEACH).bold()),
                Span::styled(format!(" {}{cursor} ", app.filter), Style::new().fg(PEACH)),
            ])
            .right_aligned(),
        );
    }

    f.render_widget(Paragraph::new(Line::from(spans)).block(block), area);
}

fn table_block(title: &str) -> Block<'_> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(SURFACE))
        .title(Span::styled(
            format!(" {title} "),
            Style::new().fg(ACCENT).bold(),
        ))
}

fn header_row(cols: &[&str]) -> Row<'static> {
    Row::new(
        cols.iter()
            .map(|c| Cell::from(c.to_string()))
            .collect::<Vec<_>>(),
    )
    .style(Style::new().fg(SUBTEXT).bold())
    .bottom_margin(1)
}

fn highlight() -> Style {
    Style::new().bg(SURFACE).add_modifier(Modifier::BOLD)
}

fn draw_prs(f: &mut Frame, app: &mut App, area: Rect) {
    let wide = area.width >= 120;
    let rows: Vec<Row> = app
        .visible_prs()
        .into_iter()
        .map(|pr| {
            let (state, color) = pr_state(pr);
            let mut title = vec![Span::raw(pr.title.clone())];
            if pr.mergeable.as_deref() == Some("CONFLICTING") && pr.state == "OPEN" {
                title.push(Span::styled("  conflict", Style::new().fg(RED).italic()));
            }
            let mut cells = vec![
                Cell::from(Span::styled(
                    format!("#{}", pr.number),
                    Style::new().fg(OVERLAY),
                )),
                Cell::from(Line::from(title)),
                Cell::from(Span::styled(
                    author_login(&pr.author).to_string(),
                    Style::new().fg(PEACH),
                )),
                Cell::from(Span::styled(state, Style::new().fg(color))),
                Cell::from(
                    Line::from(checks_span(pr.checks(), false)).alignment(Alignment::Center),
                ),
            ];
            if wide {
                cells.push(Cell::from(review_span(
                    pr.review_decision.as_deref(),
                    false,
                )));
                cells.push(Cell::from(Line::from(diff_spans(
                    pr.additions,
                    pr.deletions,
                ))));
            }
            cells.push(Cell::from(Span::styled(
                ago(&pr.updated_at),
                Style::new().fg(SUBTEXT),
            )));
            Row::new(cells)
        })
        .collect();

    let mut widths = vec![
        Constraint::Length(6),
        Constraint::Fill(1),
        Constraint::Length(14),
        Constraint::Length(8),
        Constraint::Length(2),
    ];
    let mut headers = vec!["#", "Title", "Author", "Status", "CI"];
    if wide {
        widths.extend([Constraint::Length(9), Constraint::Length(12)]);
        headers.extend(["Review", "Diff"]);
    }
    widths.push(Constraint::Length(4));
    headers.push("Upd");

    let len = rows.len();
    let table = Table::new(rows, widths)
        .header(header_row(&headers))
        .block(table_block("Pull Requests"))
        .row_highlight_style(highlight())
        .highlight_symbol(Span::styled("▌", Style::new().fg(ACCENT)))
        .column_spacing(if wide { 2 } else { 1 });

    f.render_stateful_widget(table, area, &mut app.pr_table);
    let sel = app.pr_table.selected();
    finish_list(
        f,
        area,
        len,
        sel,
        len == 0 && !app.loading_prs,
        "No pull requests",
    );
}

fn draw_issues(f: &mut Frame, app: &mut App, area: Rect) {
    let wide = area.width >= 120;
    let rows: Vec<Row> = app
        .visible_issues()
        .into_iter()
        .map(|is| {
            let (state, color) = issue_state(is);
            let mut title = vec![Span::raw(is.title.clone())];
            if wide {
                title.push(Span::raw(" "));
                title.extend(label_spans(&is.labels));
            }
            let mut cells = vec![
                Cell::from(Span::styled(
                    format!("#{}", is.number),
                    Style::new().fg(OVERLAY),
                )),
                Cell::from(Line::from(title)),
                Cell::from(Span::styled(
                    author_login(&is.author).to_string(),
                    Style::new().fg(PEACH),
                )),
                Cell::from(Span::styled(state, Style::new().fg(color))),
                Cell::from(
                    Line::from(Span::styled(
                        if is.comment_count == 0 {
                            String::new()
                        } else {
                            is.comment_count.to_string()
                        },
                        Style::new().fg(SUBTEXT),
                    ))
                    .alignment(Alignment::Right),
                ),
            ];
            if wide {
                let assignees = is
                    .assignees
                    .iter()
                    .map(|a| a.login.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                cells.push(Cell::from(Span::styled(assignees, Style::new().fg(TEXT))));
            }
            cells.push(Cell::from(Span::styled(
                ago(&is.updated_at),
                Style::new().fg(SUBTEXT),
            )));
            Row::new(cells)
        })
        .collect();

    let mut widths = vec![
        Constraint::Length(6),
        Constraint::Fill(1),
        Constraint::Length(14),
        Constraint::Length(8),
        Constraint::Length(4),
    ];
    let mut headers = vec!["#", "Title", "Author", "State", "Cmts"];
    if wide {
        widths.push(Constraint::Length(16));
        headers.push("Assignees");
    }
    widths.push(Constraint::Length(4));
    headers.push("Upd");

    let len = rows.len();
    let table = Table::new(rows, widths)
        .header(header_row(&headers))
        .block(table_block("Issues"))
        .row_highlight_style(highlight())
        .highlight_symbol(Span::styled("▌", Style::new().fg(ACCENT)))
        .column_spacing(if wide { 2 } else { 1 });

    f.render_stateful_widget(table, area, &mut app.issue_table);
    let sel = app.issue_table.selected();
    finish_list(
        f,
        area,
        len,
        sel,
        len == 0 && !app.loading_issues,
        "No issues",
    );
}

fn pr_state(pr: &PullRequest) -> (&'static str, Color) {
    match (pr.state.as_str(), pr.is_draft) {
        ("OPEN", true) => ("○ draft", OVERLAY),
        ("OPEN", false) => ("● open", GREEN),
        ("MERGED", _) => ("◆ merged", MAUVE),
        _ => ("✕ closed", RED),
    }
}

fn issue_state(is: &Issue) -> (&'static str, Color) {
    match is.state.as_str() {
        "OPEN" => ("● open", GREEN),
        _ => ("✓ closed", MAUVE),
    }
}

fn checks_span(c: Checks, long: bool) -> Span<'static> {
    let (sym, word, color) = match c {
        Checks::Passing => ("✓", " passing", GREEN),
        Checks::Failing => ("✗", " failing", RED),
        Checks::Pending => ("●", " pending", YELLOW),
        Checks::None => ("·", " none", OVERLAY),
    };
    Span::styled(
        if long {
            format!("{sym}{word}")
        } else {
            sym.to_string()
        },
        Style::new().fg(color),
    )
}

fn review_span(r: Option<&str>, long: bool) -> Span<'static> {
    let (short, full, color) = match r {
        Some("APPROVED") => ("approved", "approved", GREEN),
        Some("CHANGES_REQUESTED") => ("changes", "changes requested", RED),
        Some("REVIEW_REQUIRED") => ("pending", "review required", YELLOW),
        _ => ("—", "—", OVERLAY),
    };
    Span::styled(if long { full } else { short }, Style::new().fg(color))
}

fn diff_spans(add: u64, del: u64) -> Vec<Span<'static>> {
    vec![
        Span::styled(format!("+{add}"), Style::new().fg(GREEN)),
        Span::raw(" "),
        Span::styled(format!("-{del}"), Style::new().fg(RED)),
    ]
}

fn finish_list(f: &mut Frame, area: Rect, len: usize, sel: Option<usize>, empty: bool, msg: &str) {
    if empty {
        let inner = area.inner(Margin {
            horizontal: 2,
            vertical: 3,
        });
        f.render_widget(
            Paragraph::new(Span::styled(msg, Style::new().fg(OVERLAY).italic()))
                .alignment(Alignment::Center),
            inner,
        );
        return;
    }
    let visible = area.height.saturating_sub(4) as usize;
    if len > visible {
        let mut sb = ScrollbarState::new(len).position(sel.unwrap_or(0));
        render_scrollbar(f, area, &mut sb);
    }
}

fn render_scrollbar(f: &mut Frame, area: Rect, state: &mut ScrollbarState) {
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_style(Style::new().fg(SURFACE))
            .thumb_style(Style::new().fg(OVERLAY)),
        area.inner(Margin {
            horizontal: 0,
            vertical: 1,
        }),
        state,
    );
}

/// Everything needed to draw the preview, copied out of the app so we can
/// then mutably borrow the render cache.
struct Preview {
    key: (String, String),
    number: u64,
    title: String,
    state: (&'static str, Color),
    meta: Vec<(&'static str, Vec<Span<'static>>)>,
    body: String,
}

fn preview_for(app: &App) -> Option<Preview> {
    let login = |s: &str| Span::styled(s.to_string(), Style::new().fg(PEACH));
    let updated = |ts: &str| Span::styled(format!("{} ago", ago(ts)), Style::new().fg(SUBTEXT));
    match app.tab {
        Tab::Prs => app.selected_pr().map(|pr| {
            let mut meta = vec![
                ("Author", vec![login(author_login(&pr.author))]),
                (
                    "Branch",
                    vec![
                        Span::styled(pr.head_ref_name.clone(), Style::new().fg(ACCENT)),
                        Span::styled(" → ", Style::new().fg(OVERLAY)),
                        Span::styled(pr.base_ref_name.clone(), Style::new().fg(ACCENT)),
                    ],
                ),
                ("Checks", vec![checks_span(pr.checks(), true)]),
                (
                    "Review",
                    vec![review_span(pr.review_decision.as_deref(), true)],
                ),
            ];
            if pr.state == "OPEN" {
                let m = match pr.mergeable.as_deref() {
                    Some("MERGEABLE") => Span::styled("✓ no conflicts", Style::new().fg(GREEN)),
                    Some("CONFLICTING") => Span::styled("✗ has conflicts", Style::new().fg(RED)),
                    _ => Span::styled("unknown", Style::new().fg(OVERLAY)),
                };
                meta.push(("Merge", vec![m]));
            }
            meta.push(("Changes", diff_spans(pr.additions, pr.deletions)));
            meta.push(("Updated", vec![updated(&pr.updated_at)]));
            if !pr.labels.is_empty() {
                meta.push(("Labels", label_spans(&pr.labels)));
            }
            Preview {
                key: (pr.url.clone(), pr.updated_at.clone()),
                number: pr.number,
                title: pr.title.clone(),
                state: pr_state(pr),
                meta,
                body: pr.body.clone(),
            }
        }),
        Tab::Issues => app.selected_issue().map(|is| {
            let assignees = if is.assignees.is_empty() {
                vec![Span::styled("none", Style::new().fg(OVERLAY))]
            } else {
                let mut v = vec![];
                for (i, a) in is.assignees.iter().enumerate() {
                    if i > 0 {
                        v.push(Span::styled(", ", Style::new().fg(OVERLAY)));
                    }
                    v.push(login(&a.login));
                }
                v
            };
            let mut meta = vec![
                ("Author", vec![login(author_login(&is.author))]),
                ("Assignees", assignees),
                (
                    "Comments",
                    vec![Span::styled(
                        is.comment_count.to_string(),
                        Style::new().fg(TEXT),
                    )],
                ),
                ("Updated", vec![updated(&is.updated_at)]),
            ];
            if !is.labels.is_empty() {
                meta.push(("Labels", label_spans(&is.labels)));
            }
            Preview {
                key: (is.url.clone(), is.updated_at.clone()),
                number: is.number,
                title: is.title.clone(),
                state: issue_state(is),
                meta,
                body: is.body.clone(),
            }
        }),
    }
}

fn draw_detail(f: &mut Frame, app: &mut App, area: Rect) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(SURFACE))
        .title(Span::styled(" Preview ", Style::new().fg(ACCENT).bold()))
        .title_bottom(
            Line::from(Span::styled(" J/K scroll ", Style::new().fg(OVERLAY))).right_aligned(),
        )
        .padding(Padding::new(2, 2, 1, 0));
    let inner = block.inner(area);
    let width = inner.width.max(10);

    let Some(p) = preview_for(app) else {
        f.render_widget(
            Paragraph::new(Span::styled(
                "Nothing selected",
                Style::new().fg(OVERLAY).italic(),
            ))
            .alignment(Alignment::Center)
            .block(block),
            area,
        );
        return;
    };

    let w = width as usize;
    let mut lines: Vec<Line<'static>> = vec![];

    // state pill + number
    let (state, color) = p.state;
    lines.push(Line::from(vec![
        Span::styled(format!(" {state} "), Style::new().fg(BASE).bg(color).bold()),
        Span::styled(format!("  #{}", p.number), Style::new().fg(OVERLAY).bold()),
    ]));
    lines.push(Line::raw(""));
    for l in wrap(
        &[Span::styled(p.title.clone(), Style::new().fg(TEXT).bold())],
        w,
    ) {
        lines.push(Line::from(l));
    }
    lines.push(Line::raw(""));

    // key / value metadata
    const KEY_W: usize = 11;
    for (k, v) in &p.meta {
        for (i, l) in wrap(v, w.saturating_sub(KEY_W).max(8))
            .into_iter()
            .enumerate()
        {
            let key = if i == 0 {
                format!("{k:<KEY_W$}")
            } else {
                " ".repeat(KEY_W)
            };
            let mut spans = vec![Span::styled(key, Style::new().fg(OVERLAY))];
            spans.extend(l);
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        "─".repeat(w),
        Style::new().fg(SURFACE),
    )));
    lines.push(Line::raw(""));

    // body, rendered from markdown (cached: it only changes with the item or width)
    let key = (p.key.0, p.key.1, width);
    let body = match &app.preview_cache {
        Some((k, body)) if *k == key => body.clone(),
        _ => {
            let body = if p.body.trim().is_empty() {
                vec![Line::from(Span::styled(
                    "No description provided.",
                    Style::new().fg(OVERLAY).italic(),
                ))]
            } else {
                markdown::render(&p.body, width)
            };
            app.preview_cache = Some((key, body.clone()));
            body
        }
    };
    lines.extend(body);

    let total = lines.len();
    let view = inner.height as usize;
    let max_scroll = total.saturating_sub(view) as u16;
    app.detail_scroll = app.detail_scroll.min(max_scroll);

    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .scroll((app.detail_scroll, 0)),
        area,
    );
    if total > view {
        let mut sb =
            ScrollbarState::new(max_scroll as usize + 1).position(app.detail_scroll as usize);
        render_scrollbar(f, area, &mut sb);
    }
}

fn label_spans(labels: &[Label]) -> Vec<Span<'static>> {
    let mut out = vec![];
    for l in labels {
        let bg = hex_color(&l.color).unwrap_or(OVERLAY);
        let fg = if luminance(bg) > 0.55 {
            BASE
        } else {
            Color::White
        };
        // non-breaking spaces keep each label pill intact when wrapping
        let name = l.name.replace(' ', "\u{a0}");
        out.push(Span::styled(
            format!("\u{a0}{name}\u{a0}"),
            Style::new().fg(fg).bg(bg),
        ));
        out.push(Span::raw(" "));
    }
    out
}

fn hex_color(s: &str) -> Option<Color> {
    let s = s.trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let p = |i| u8::from_str_radix(&s[i..i + 2], 16).ok();
    Some(Color::Rgb(p(0)?, p(2)?, p(4)?))
}

fn luminance(c: Color) -> f32 {
    match c {
        Color::Rgb(r, g, b) => (0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32) / 255.0,
        _ => 0.0,
    }
}

fn ago(ts: &str) -> String {
    let Ok(t) = DateTime::parse_from_rfc3339(ts) else {
        return "?".into();
    };
    let secs = (Utc::now() - t.with_timezone(&Utc)).num_seconds().max(0);
    match secs {
        s if s < 60 => "now".into(),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86400 => format!("{}h", s / 3600),
        s if s < 86400 * 30 => format!("{}d", s / 86400),
        s if s < 86400 * 365 => format!("{}mo", s / (86400 * 30)),
        s => format!("{}y", s / (86400 * 365)),
    }
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    if let Some(st) = &app.status
        && st.at.elapsed().as_secs() < 6
    {
        let (icon, color) = if st.error {
            (" ✗ ", RED)
        } else {
            (" ✓ ", GREEN)
        };
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(icon, Style::new().fg(BASE).bg(color).bold()),
                Span::styled(format!(" {}", st.text), Style::new().fg(color)),
            ])),
            area,
        );
        return;
    }
    let keys: &[(&str, &str)] = match (&app.mode, app.tab) {
        (Mode::Filter, _) => &[("type", "filter"), ("enter", "done"), ("esc", "clear")],
        (_, Tab::Prs) => &[
            ("j/k", "move"),
            ("tab", "switch"),
            ("o", "open"),
            ("m", "merge"),
            ("b", "checkout"),
            ("/", "filter"),
            ("s", "state"),
            ("r", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
        (_, Tab::Issues) => &[
            ("j/k", "move"),
            ("tab", "switch"),
            ("o", "open"),
            ("/", "filter"),
            ("s", "state"),
            ("r", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
    };
    let mut spans = vec![Span::raw(" ")];
    for (k, d) in keys {
        spans.push(Span::styled(
            format!(" {k} "),
            Style::new().fg(BASE).bg(OVERLAY),
        ));
        spans.push(Span::styled(format!(" {d}  "), Style::new().fg(SUBTEXT)));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn popup_area(area: Rect, w: u16, h: u16) -> Rect {
    let [v] = Layout::vertical([Constraint::Length(h)])
        .flex(Flex::Center)
        .areas(area);
    let [r] = Layout::horizontal([Constraint::Length(w.min(area.width))])
        .flex(Flex::Center)
        .areas(v);
    r
}

fn draw_merge_popup(f: &mut Frame, number: u64, title: &str, warning: Option<&str>) {
    let area = popup_area(f.area(), 64, if warning.is_some() { 10 } else { 8 });
    f.render_widget(Clear, area);
    let mut lines = vec![
        Line::from(vec![
            Span::styled(format!("#{number} "), Style::new().fg(OVERLAY)),
            Span::styled(title.to_string(), Style::new().fg(TEXT).bold()),
        ]),
        Line::raw(""),
    ];
    if let Some(w) = warning {
        lines.push(Line::from(Span::styled(
            format!("⚠  {w}"),
            Style::new().fg(YELLOW).bold(),
        )));
        lines.push(Line::raw(""));
    }
    let key = |k: &str, d: &str, c: Color| {
        vec![
            Span::styled(format!(" {k} "), Style::new().fg(BASE).bg(c).bold()),
            Span::styled(format!(" {d}   "), Style::new().fg(TEXT)),
        ]
    };
    let mut opts = vec![];
    opts.extend(key("m", "merge", GREEN));
    opts.extend(key("s", "squash", ACCENT));
    opts.extend(key("r", "rebase", MAUVE));
    opts.extend(key("esc", "cancel", OVERLAY));
    lines.push(Line::from(opts));

    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(GREEN))
                .title(Span::styled(
                    " Merge pull request? ",
                    Style::new().fg(GREEN).bold(),
                ))
                .padding(ratatui::widgets::Padding::new(2, 2, 1, 0))
                .style(Style::new().bg(BASE)),
        ),
        area,
    );
}

fn draw_help(f: &mut Frame) {
    let rows = [
        ("j / k  ↓ / ↑", "Move selection"),
        ("g / G", "Jump to top / bottom"),
        ("PgUp / PgDn", "Move 10 rows"),
        ("tab  h / l  1 / 2", "Switch tab"),
        ("o", "Open in browser"),
        ("m", "Merge PR (choose merge/squash/rebase)"),
        ("b", "Check out PR branch locally and quit"),
        ("/", "Filter by title, author, label, #"),
        ("s", "Cycle state filter (open/closed/…)"),
        ("enter / p", "Toggle preview pane"),
        ("J / K", "Scroll preview"),
        ("r / R", "Refresh tab / everything"),
        ("q / esc", "Quit"),
    ];
    let area = popup_area(f.area(), 60, rows.len() as u16 + 4);
    f.render_widget(Clear, area);
    let lines: Vec<Line> = rows
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:>18}"), Style::new().fg(ACCENT).bold()),
                Span::raw("   "),
                Span::styled(*d, Style::new().fg(TEXT)),
            ])
        })
        .collect();
    f.render_widget(
        Paragraph::new(lines).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(ACCENT))
                .title(Span::styled(" Keys ", Style::new().fg(ACCENT).bold()))
                .title_bottom(Line::from(" any key to close ").right_aligned().fg(OVERLAY))
                .padding(ratatui::widgets::Padding::vertical(1))
                .style(Style::new().bg(BASE)),
        ),
        area,
    );
}
