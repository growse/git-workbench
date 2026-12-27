//! Rendering.

use crate::app::{Action, App, ISSUE_STATES, Mode, PR_STATES, RUN_STATES, Tab};
use crate::forge::{
    Checks, Issue, Kind, Label, MergeMethod, PullRequest, Run, RunStatus, author_login,
};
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
        Tab::Runs => draw_runs(f, app, list_area),
    }
    if let Some(area) = detail_area {
        draw_detail(f, app, area);
    }
    draw_footer(f, app, footer);

    match &app.mode {
        Mode::Confirm {
            action,
            targets,
            warnings,
        } => draw_confirm_popup(f, app.repo.kind, *action, targets, warnings),
        Mode::Help => draw_help(f, app.repo.kind),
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
    for (verb, prs) in [
        ("merging", &app.merging.prs),
        ("rebasing", &app.rebasing.prs),
    ] {
        if prs.is_empty() {
            continue;
        }
        let prs = prs
            .iter()
            .map(|n| format!("{}{n}", app.repo.kind.sigil()))
            .collect::<Vec<_>>()
            .join(" ");
        right.push(Span::styled(
            format!("{spin} {verb} {prs}  "),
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
        format!(" {} ", app.repo.path),
        Style::new().fg(TEXT).bg(SURFACE).bold(),
    ));
    f.render_widget(
        Paragraph::new(Line::from(right)).alignment(Alignment::Right),
        area,
    );
}

/// How wide the icon to the left of the tabs is.
const ICON_WIDTH: u16 = 9;

fn draw_tabs(f: &mut Frame, app: &App, area: Rect) {
    let spin = SPINNER[app.tick % SPINNER.len()];
    let count = |n: usize, total: usize, loading: bool| {
        if loading {
            spin.to_string()
        } else if n == total {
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
        app.repo.kind.heading(),
        count(app.visible_prs().len(), app.prs.len(), app.loading_prs),
        PR_STATES[app.pr_state],
        app.tab == Tab::Prs,
    ));
    spans.push(Span::raw("  "));
    spans.extend(pill(
        "Issues",
        count(
            app.visible_issues().len(),
            app.issues.len(),
            app.loading_issues,
        ),
        ISSUE_STATES[app.issue_state],
        app.tab == Tab::Issues,
    ));
    spans.push(Span::raw("  "));
    spans.extend(pill(
        app.repo.kind.runs_heading(),
        count(app.visible_runs().len(), app.runs.len(), app.loading_runs),
        RUN_STATES[app.run_state],
        app.tab == Tab::Runs,
    ));

    // The tabs need the space more than the icon does.
    let mut area = area;
    let tabs_width = Line::from(spans.clone()).width() as u16 + 2;
    if area.width >= tabs_width + ICON_WIDTH {
        let [icon, rest] =
            Layout::horizontal([Constraint::Length(ICON_WIDTH), Constraint::Min(0)]).areas(area);
        let color = match app.repo.kind {
            Kind::GitHub => TEXT,
            Kind::GitLab => PEACH,
        };
        let lines = app.repo.kind.icon().map(|l| Line::raw(format!(" {l} ")));
        f.render_widget(
            Paragraph::new(lines.to_vec()).style(Style::new().fg(color).bold()),
            icon,
        );
        area = rest;
    }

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

fn table_block(title: &str, marked: usize) -> Block<'_> {
    let mut spans = vec![Span::styled(
        format!(" {title} "),
        Style::new().fg(ACCENT).bold(),
    )];
    if marked > 0 {
        spans.push(Span::styled(
            format!(" {marked} selected "),
            Style::new().fg(BASE).bg(MAUVE).bold(),
        ));
        spans.push(Span::raw(" "));
    }
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(SURFACE))
        .title(Line::from(spans))
}

/// The leading cell showing whether a row is marked for a bulk action.
fn mark_cell(marked: bool) -> Cell<'static> {
    Cell::from(Span::styled(
        if marked { "●" } else { " " },
        Style::new().fg(MAUVE),
    ))
}

fn marked_row(row: Row<'static>, marked: bool) -> Row<'static> {
    if marked {
        row.style(Style::new().fg(MAUVE))
    } else {
        row
    }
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
    let kind = app.repo.kind;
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
            let marked = app.marked_prs.contains(&pr.number);
            let mut cells = vec![
                mark_cell(marked),
                Cell::from(Span::styled(
                    format!("{}{}", kind.sigil(), pr.number),
                    Style::new().fg(OVERLAY),
                )),
                Cell::from(Line::from(title)),
                Cell::from(Span::styled(
                    author_login(&pr.author).to_string(),
                    Style::new().fg(PEACH),
                )),
                Cell::from(Span::styled(state, Style::new().fg(color))),
                Cell::from(Line::from(checks_span(pr.checks, false)).alignment(Alignment::Center)),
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
            marked_row(Row::new(cells), marked)
        })
        .collect();

    let mut widths = vec![
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Fill(1),
        Constraint::Length(14),
        Constraint::Length(8),
        Constraint::Length(2),
    ];
    let mut headers = vec!["", "#", "Title", "Author", "Status", "CI"];
    if wide {
        widths.extend([Constraint::Length(9), Constraint::Length(12)]);
        headers.extend(["Review", "Diff"]);
    }
    widths.push(Constraint::Length(4));
    headers.push("Upd");

    let len = rows.len();
    let table = Table::new(rows, widths)
        .header(header_row(&headers))
        .block(table_block(kind.heading(), app.marked_prs.len()))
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
        app.loading_prs,
        app.tick,
        &format!("No {}s", kind.long()),
        &format!("Loading {}s…", kind.long()),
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
            let marked = app.marked_issues.contains(&is.number);
            let mut cells = vec![
                mark_cell(marked),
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
            marked_row(Row::new(cells), marked)
        })
        .collect();

    let mut widths = vec![
        Constraint::Length(1),
        Constraint::Length(6),
        Constraint::Fill(1),
        Constraint::Length(14),
        Constraint::Length(8),
        Constraint::Length(4),
    ];
    let mut headers = vec!["", "#", "Title", "Author", "State", "Cmts"];
    if wide {
        widths.push(Constraint::Length(16));
        headers.push("Assignees");
    }
    widths.push(Constraint::Length(4));
    headers.push("Upd");

    let len = rows.len();
    let table = Table::new(rows, widths)
        .header(header_row(&headers))
        .block(table_block("Issues", app.marked_issues.len()))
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
        app.loading_issues,
        app.tick,
        "No issues",
        "Loading issues…",
    );
}

fn draw_runs(f: &mut Frame, app: &mut App, area: Rect) {
    let kind = app.repo.kind;
    let wide = area.width >= 120;
    let rows: Vec<Row> = app
        .visible_runs()
        .into_iter()
        .map(|run| {
            let (state, color) = run_state(run.status);
            let marked = app.marked_runs.contains(&run.id);
            // GitLab has no workflows; what started it says more.
            let group = match kind {
                Kind::GitHub => run.workflow.clone(),
                Kind::GitLab => event_name(&run.event),
            };
            let mut cells = vec![
                mark_cell(marked),
                Cell::from(Span::styled(
                    format!("#{}", run.number),
                    Style::new().fg(OVERLAY),
                )),
                Cell::from(run.title.clone()),
                Cell::from(Span::styled(group, Style::new().fg(LAVENDER))),
            ];
            if wide {
                cells.push(Cell::from(Span::styled(
                    run.branch.clone(),
                    Style::new().fg(ACCENT),
                )));
                if kind == Kind::GitHub {
                    cells.push(Cell::from(Span::styled(
                        event_name(&run.event),
                        Style::new().fg(SUBTEXT),
                    )));
                }
                cells.push(Cell::from(Span::styled(
                    author_login(&run.actor).to_string(),
                    Style::new().fg(PEACH),
                )));
            }
            cells.push(Cell::from(Span::styled(state, Style::new().fg(color))));
            if wide {
                cells.push(Cell::from(
                    Line::from(Span::styled(run_took(run), Style::new().fg(SUBTEXT)))
                        .alignment(Alignment::Right),
                ));
            }
            cells.push(Cell::from(Span::styled(
                ago(&run.created_at),
                Style::new().fg(SUBTEXT),
            )));
            marked_row(Row::new(cells), marked)
        })
        .collect();

    let group = match kind {
        Kind::GitHub => "Workflow",
        Kind::GitLab => "Source",
    };
    let mut widths = vec![
        Constraint::Length(1),
        Constraint::Length(7),
        Constraint::Fill(1),
        Constraint::Length(16),
    ];
    let mut headers = vec!["", "#", "Title", group];
    if wide {
        widths.push(Constraint::Length(18));
        headers.push("Branch");
        if kind == Kind::GitHub {
            widths.push(Constraint::Length(12));
            headers.push("Event");
        }
        widths.push(Constraint::Length(14));
        headers.push("By");
    }
    widths.push(Constraint::Length(11));
    headers.push("Status");
    if wide {
        widths.push(Constraint::Length(6));
        headers.push("  Took");
    }
    widths.push(Constraint::Length(4));
    headers.push("Age");

    let len = rows.len();
    let table = Table::new(rows, widths)
        .header(header_row(&headers))
        .block(table_block(kind.runs_heading(), app.marked_runs.len()))
        .row_highlight_style(highlight())
        .highlight_symbol(Span::styled("▌", Style::new().fg(ACCENT)))
        .column_spacing(if wide { 2 } else { 1 });

    f.render_stateful_widget(table, area, &mut app.run_table);
    let sel = app.run_table.selected();
    finish_list(
        f,
        area,
        len,
        sel,
        app.loading_runs,
        app.tick,
        &format!("No {}s", kind.run_noun()),
        &format!("Loading {}s…", kind.run_noun()),
    );
}

fn run_state(s: RunStatus) -> (&'static str, Color) {
    match s {
        RunStatus::Queued => ("○ queued", OVERLAY),
        RunStatus::Running => ("● running", YELLOW),
        RunStatus::Waiting => ("◐ waiting", PEACH),
        RunStatus::Success => ("✓ success", GREEN),
        RunStatus::Failed => ("✗ failed", RED),
        RunStatus::Cancelled => ("⊘ cancelled", OVERLAY),
        RunStatus::Skipped => ("» skipped", OVERLAY),
    }
}

/// `pull_request` → `pull request`, `merge_request_event` → `merge request`.
fn event_name(e: &str) -> String {
    e.strip_suffix("_event").unwrap_or(e).replace('_', " ")
}

/// How long a run took, or has been going for so far.
fn run_took(run: &Run) -> String {
    let secs = match (run.duration, &run.started_at) {
        (Some(d), _) => d as i64,
        (None, Some(start)) if run.status == RunStatus::Running => {
            let Ok(t) = DateTime::parse_from_rfc3339(start) else {
                return String::new();
            };
            (Utc::now() - t.with_timezone(&Utc)).num_seconds().max(0)
        }
        _ => return String::new(),
    };
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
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

#[allow(clippy::too_many_arguments)]
fn finish_list(
    f: &mut Frame,
    area: Rect,
    len: usize,
    sel: Option<usize>,
    loading: bool,
    tick: usize,
    empty_msg: &str,
    loading_msg: &str,
) {
    if len == 0 {
        let msg = if loading {
            format!("{} {loading_msg}", SPINNER[tick % SPINNER.len()])
        } else {
            empty_msg.to_string()
        };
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
    /// The number, with its `#` or `!`.
    number: String,
    title: String,
    state: (&'static str, Color),
    meta: Vec<(&'static str, Vec<Span<'static>>)>,
    /// Markdown, if it's something with a description.
    body: Option<String>,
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
                ("Checks", vec![checks_span(pr.checks, true)]),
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
                number: format!("{}{}", app.repo.kind.sigil(), pr.number),
                title: pr.title.clone(),
                state: pr_state(pr),
                meta,
                body: Some(pr.body.clone()),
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
                number: format!("#{}", is.number),
                title: is.title.clone(),
                state: issue_state(is),
                meta,
                body: Some(is.body.clone()),
            }
        }),
        Tab::Runs => app.selected_run().map(|run| {
            let kind = app.repo.kind;
            let text = |s: String, c: Color| vec![Span::styled(s, Style::new().fg(c))];
            let mut meta = vec![];
            if !run.workflow.is_empty() {
                meta.push(("Workflow", text(run.workflow.clone(), LAVENDER)));
            }
            if !run.branch.is_empty() {
                let label = match kind {
                    Kind::GitHub => "Branch",
                    Kind::GitLab => "Ref",
                };
                meta.push((label, text(run.branch.clone(), ACCENT)));
            }
            let started_by = match kind {
                Kind::GitHub => "Event",
                Kind::GitLab => "Source",
            };
            meta.push((started_by, text(event_name(&run.event), TEXT)));
            meta.push(("By", vec![login(author_login(&run.actor))]));
            meta.push(("Created", vec![updated(&run.created_at)]));
            let took = run_took(run);
            if !took.is_empty() {
                let label = if run.duration.is_none() {
                    "Running"
                } else {
                    "Took"
                };
                meta.push((label, text(took, TEXT)));
            }
            Preview {
                key: (run.url.clone(), run.created_at.clone()),
                number: format!("#{}", run.number),
                title: if run.title.is_empty() {
                    "(untitled)".into()
                } else {
                    run.title.clone()
                },
                state: run_state(run.status),
                meta,
                body: None,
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
        Span::styled(format!("  {}", p.number), Style::new().fg(OVERLAY).bold()),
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
    let Some(text) = p.body else {
        lines.push(Line::from(Span::styled(
            "o shows the details in the browser",
            Style::new().fg(OVERLAY).italic(),
        )));
        f.render_widget(Paragraph::new(lines).block(block), area);
        return;
    };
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
            let body = if text.trim().is_empty() {
                vec![Line::from(Span::styled(
                    "No description provided.",
                    Style::new().fg(OVERLAY).italic(),
                ))]
            } else {
                markdown::render(&text, width)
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
            ("space", "select"),
            ("o", "open"),
            ("m", "merge"),
            ("u", "rebase"),
            ("b", "checkout"),
            ("/", "filter"),
            ("r", "refresh"),
            ("?", "help"),
            ("q", "quit"),
        ],
        (_, Tab::Issues | Tab::Runs) => &[
            ("j/k", "move"),
            ("space", "select"),
            ("o", "open"),
            ("s", "state"),
            ("/", "filter"),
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

/// At most this many target PRs are listed in a confirmation popup.
const MAX_LISTED: usize = 8;
const POPUP_W: u16 = 64;

/// Cut `s` to at most `width` columns, ending in an ellipsis if shortened.
fn truncate(s: &str, width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    if unicode_width::UnicodeWidthStr::width(s) <= width {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if w + cw + 1 > width {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

fn draw_confirm_popup(
    f: &mut Frame,
    kind: Kind,
    action: Action,
    targets: &[(u64, String)],
    warnings: &[String],
) {
    let mut lines = vec![];
    for (n, title) in targets.iter().take(MAX_LISTED) {
        let number = format!("{}{n} ", kind.sigil());
        let width = POPUP_W as usize - 6 - number.len();
        lines.push(Line::from(vec![
            Span::styled(number, Style::new().fg(OVERLAY)),
            Span::styled(truncate(title, width), Style::new().fg(TEXT).bold()),
        ]));
    }
    if targets.len() > MAX_LISTED {
        lines.push(Line::from(Span::styled(
            format!("…and {} more", targets.len() - MAX_LISTED),
            Style::new().fg(OVERLAY).italic(),
        )));
    }
    lines.push(Line::raw(""));
    if !warnings.is_empty() {
        for w in warnings.iter().take(MAX_LISTED) {
            lines.push(Line::from(Span::styled(
                format!("⚠  {w}"),
                Style::new().fg(YELLOW).bold(),
            )));
        }
        if warnings.len() > MAX_LISTED {
            lines.push(Line::from(Span::styled(
                format!("⚠  …and {} more", warnings.len() - MAX_LISTED),
                Style::new().fg(YELLOW).bold(),
            )));
        }
        lines.push(Line::raw(""));
    }
    let key = |k: &str, d: &str, c: Color| {
        vec![
            Span::styled(format!(" {k} "), Style::new().fg(BASE).bg(c).bold()),
            Span::styled(format!(" {d}   "), Style::new().fg(TEXT)),
        ]
    };
    let mut opts = vec![];
    let (title, color) = match action {
        Action::Merge => {
            for method in kind.merge_methods() {
                opts.extend(match method {
                    MergeMethod::Merge => key("m", "merge", GREEN),
                    MergeMethod::Squash => key("s", "squash", ACCENT),
                    MergeMethod::Rebase => key("r", "rebase", MAUVE),
                });
            }
            ("Merge", GREEN)
        }
        Action::Rebase => {
            opts.extend(key("u", "rebase onto base", MAUVE));
            ("Rebase", MAUVE)
        }
    };
    opts.extend(key("esc", "cancel", OVERLAY));
    lines.push(Line::from(opts));

    let title = match targets.len() {
        1 => format!(" {title} {}? ", kind.long()),
        n => format!(" {title} {n} {}s? ", kind.long()),
    };
    // Lines plus border and top padding; the key row may wrap on narrow terminals.
    let area = popup_area(f.area(), POPUP_W, lines.len() as u16 + 4);
    f.render_widget(Clear, area);
    f.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: true }).block(
            Block::bordered()
                .border_type(BorderType::Rounded)
                .border_style(Style::new().fg(color))
                .title(Span::styled(title, Style::new().fg(color).bold()))
                .padding(ratatui::widgets::Padding::new(2, 2, 1, 0))
                .style(Style::new().bg(BASE)),
        ),
        area,
    );
}

fn draw_help(f: &mut Frame, kind: Kind) {
    let pr = kind.short();
    let methods = match kind {
        Kind::GitHub => "merge/squash/rebase",
        Kind::GitLab => "merge/squash",
    };
    let merge = format!("Merge {pr} (choose {methods})");
    let rebase = format!("Rebase {pr} branch onto its base");
    let checkout = format!("Check out {pr} branch locally and quit");
    let rows = [
        ("j / k  ↓ / ↑", "Move selection"),
        ("g / G", "Jump to top / bottom"),
        ("PgUp / PgDn", "Move 10 rows"),
        ("tab  h / l  1-3", "Switch tab"),
        ("space", "Select row for a bulk action"),
        ("a", "Select / deselect all visible rows"),
        ("o", "Open in browser"),
        ("m", merge.as_str()),
        ("u", rebase.as_str()),
        ("b", checkout.as_str()),
        ("/", "Filter by title, author, label, #"),
        ("s", "Cycle state filter (open/failed/…)"),
        ("enter / p", "Toggle preview pane"),
        ("J / K", "Scroll preview"),
        ("r / R", "Refresh tab / everything"),
        ("esc", "Clear selection / filter, or quit"),
        ("q", "Quit"),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::fixtures;
    use crate::app::{Msg, Status};
    use chrono::Duration;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::time::Instant;

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| draw(f, app)).unwrap();
        let buf = term.backend().buffer();
        (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    fn ts(ago: Duration) -> String {
        (Utc::now() - ago).to_rfc3339()
    }

    #[test]
    fn ago_buckets() {
        assert_eq!(ago("garbage"), "?");
        assert_eq!(ago(&ts(Duration::seconds(5))), "now");
        assert_eq!(ago(&ts(-Duration::hours(1))), "now", "future clamps to now");
        assert_eq!(ago(&ts(Duration::minutes(5))), "5m");
        assert_eq!(ago(&ts(Duration::hours(3))), "3h");
        assert_eq!(ago(&ts(Duration::days(2))), "2d");
        assert_eq!(ago(&ts(Duration::days(65))), "2mo");
        assert_eq!(ago(&ts(Duration::days(800))), "2y");
    }

    #[test]
    fn hex_colours_and_luminance() {
        assert_eq!(hex_color("#ff8000"), Some(Color::Rgb(255, 128, 0)));
        assert_eq!(hex_color("00ff00"), Some(Color::Rgb(0, 255, 0)));
        assert_eq!(hex_color("fff"), None);
        assert_eq!(hex_color("zzzzzz"), None);
        assert_eq!(hex_color("é1234"), None);
        assert_eq!(luminance(Color::Rgb(255, 255, 255)), 1.0);
        assert_eq!(luminance(Color::Rgb(0, 0, 0)), 0.0);
        assert_eq!(luminance(Color::Red), 0.0);
    }

    #[test]
    fn label_text_contrast() {
        let labels = [
            Label {
                name: "good first issue".into(),
                color: "ffffff".into(),
            },
            Label {
                name: "dark".into(),
                color: "000000".into(),
            },
            Label {
                name: "nocolour".into(),
                color: String::new(),
            },
        ];
        let spans = label_spans(&labels);
        assert_eq!(spans.len(), 6);
        assert_eq!(spans[0].content, "\u{a0}good\u{a0}first\u{a0}issue\u{a0}");
        assert_eq!(spans[0].style.fg, Some(BASE));
        assert_eq!(spans[2].style.fg, Some(Color::White));
        assert_eq!(spans[4].style.bg, Some(OVERLAY));
    }

    #[test]
    fn state_and_status_labels() {
        assert_eq!(pr_state(&fixtures::pr(1, "t")).0, "● open");
        assert_eq!(pr_state(&fixtures::draft(1, "t")).0, "○ draft");
        assert_eq!(pr_state(&fixtures::merged(1, "t")).0, "◆ merged");
        let mut closed = fixtures::pr(1, "t");
        closed.state = "CLOSED".into();
        assert_eq!(pr_state(&closed).0, "✕ closed");

        let mut is = fixtures::issue(1, "t");
        assert_eq!(issue_state(&is).0, "● open");
        is.state = "CLOSED".into();
        assert_eq!(issue_state(&is).0, "✓ closed");

        assert_eq!(checks_span(Checks::Passing, true).content, "✓ passing");
        assert_eq!(checks_span(Checks::Failing, false).content, "✗");
        assert_eq!(checks_span(Checks::Pending, true).content, "● pending");
        assert_eq!(checks_span(Checks::None, true).content, "· none");

        assert_eq!(review_span(Some("APPROVED"), true).content, "approved");
        assert_eq!(
            review_span(Some("CHANGES_REQUESTED"), true).content,
            "changes requested"
        );
        assert_eq!(
            review_span(Some("CHANGES_REQUESTED"), false).content,
            "changes"
        );
        assert_eq!(
            review_span(Some("REVIEW_REQUIRED"), true).content,
            "review required"
        );
        assert_eq!(review_span(None, false).content, "—");
    }

    #[test]
    fn popup_is_centred_and_clamped() {
        let area = Rect::new(0, 0, 100, 40);
        assert_eq!(popup_area(area, 60, 10), Rect::new(20, 15, 60, 10));
        assert_eq!(popup_area(Rect::new(0, 0, 40, 40), 60, 10).width, 40);
    }

    #[test]
    fn renders_wide_pr_list_with_side_preview() {
        let mut app = fixtures::app();
        app.prs[0].mergeable = Some("CONFLICTING".into());
        let out = render(&mut app, 200, 40);
        for want in [
            "git-workbench",
            " o/r ",
            "Pull Requests",
            "#101",
            "Add widgets",
            "conflict",
            "alice",
            "carol",
            "○ draft",
            "Review",
            "+10 -2",
            "Preview",
            "feature → main",
            "✗ has conflicts",
            "Enhancement",
            "Some body text",
            "m  merge",
        ] {
            assert!(out.contains(want), "missing {want:?} in\n{out}");
        }
        let detail = app.detail_area.expect("side-by-side preview");
        assert_eq!(detail.y, 4);
        assert!(detail.x > 0);
    }

    #[test]
    fn renders_narrow_issue_list_with_stacked_preview() {
        let mut app = fixtures::app();
        app.issues[0].comment_count = 4;
        app.issues[0].assignees = vec![
            crate::forge::Author {
                login: "dan".into(),
            },
            crate::forge::Author {
                login: "eve".into(),
            },
        ];
        press(&mut app, "2");
        let out = render(&mut app, 80, 40);
        for want in [
            "Issues",
            "#201",
            "Crash on start",
            "Cmts",
            "dan, eve",
            "No description provided.",
        ] {
            assert!(out.contains(want), "missing {want:?} in\n{out}");
        }
        let header = out.lines().find(|l| l.contains("Cmts")).unwrap();
        assert!(
            !header.contains("Assignees"),
            "no assignee column when narrow"
        );
        let detail = app.detail_area.expect("stacked preview");
        assert_eq!(detail.x, 0);
    }

    #[test]
    fn wide_issue_list_shows_labels_and_assignees() {
        let mut app = fixtures::app();
        press(&mut app, "2j");
        let out = render(&mut app, 260, 30);
        assert!(out.contains("Assignees"), "{out}");
        assert!(
            out.contains("\u{a0}bug\u{a0}") || out.contains(" bug "),
            "{out}"
        );
        assert!(out.contains("none"), "no assignees placeholder\n{out}");
    }

    #[test]
    fn preview_hidden_when_small_or_toggled_off() {
        let mut app = fixtures::app();
        render(&mut app, 80, 20);
        assert_eq!(app.detail_area, None);

        let mut app = fixtures::app();
        press(&mut app, "p");
        render(&mut app, 200, 40);
        assert_eq!(app.detail_area, None);
    }

    #[test]
    fn empty_and_loading_states() {
        let mut app = fixtures::empty_app(Kind::GitHub);
        let out = render(&mut app, 120, 30);
        assert!(out.contains("No pull requests"), "{out}");
        assert!(out.contains("Nothing selected"), "{out}");

        press(&mut app, "2");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("No issues"), "{out}");

        app.loading_issues = true;
        app.merging.prs = vec![7, 8];
        app.rebasing.prs = vec![9];
        let out = render(&mut app, 120, 30);
        assert!(!out.contains("No issues"), "{out}");
        assert!(out.contains("Loading issues…"), "{out}");
        assert!(out.contains(&format!(" {} ", SPINNER[0])), "{out}");
        assert!(out.contains("loading"), "{out}");
        assert!(out.contains("merging #7 #8"), "{out}");
        assert!(out.contains("rebasing #9"), "{out}");
    }

    #[test]
    fn filter_shows_counts_and_prompt() {
        let mut app = fixtures::app();
        press(&mut app, "/gadg");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("gadg█"), "{out}");
        assert!(out.contains(" 1/3 "), "{out}");
        assert!(out.contains("enter  done"), "{out}");

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let out = render(&mut app, 120, 30);
        assert!(out.contains(" gadg "), "{out}");
        assert!(!out.contains('█'), "{out}");
    }

    #[test]
    fn status_message_replaces_footer_until_it_expires() {
        let mut app = fixtures::app();
        app.status = Some(Status {
            text: "Merged PR #1".into(),
            error: false,
            at: Instant::now(),
        });
        let out = render(&mut app, 120, 30);
        assert!(out.contains("✓  Merged PR #1"), "{out}");
        assert!(!out.contains("q  quit"), "{out}");

        app.handle_msg(Msg::Prs(0, Err(anyhow::anyhow!("boom"))));
        let out = render(&mut app, 120, 30);
        assert!(out.contains("✗  Failed to load PRs: boom"), "{out}");

        app.status.as_mut().unwrap().at = Instant::now() - std::time::Duration::from_secs(10);
        let out = render(&mut app, 120, 30);
        assert!(out.contains("q  quit"), "{out}");
    }

    #[test]
    fn merge_popup() {
        let mut app = fixtures::app();
        press(&mut app, "m");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("Merge pull request?"), "{out}");
        assert!(out.contains("#101 Add widgets"), "{out}");
        assert!(!out.contains('⚠'), "{out}");

        app.mode = crate::app::Mode::Normal;
        press(&mut app, "Gm");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("⚠  This PR is a draft."), "{out}");
    }

    #[test]
    fn marked_rows_and_bulk_popup() {
        let mut app = fixtures::app();
        app.prs[1].title = "x".repeat(200);
        press(&mut app, "  ");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("2 selected"), "{out}");
        assert_eq!(out.matches("● #10").count(), 2, "{out}");
        assert!(out.contains("space  select"), "{out}");

        press(&mut app, "u");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("Rebase 2 pull requests?"), "{out}");
        assert!(out.contains("#101 Add widgets"), "{out}");
        assert!(out.contains("xxx…"), "long titles are cut\n{out}");
        assert!(out.contains("rebase onto base"), "{out}");

        app.mode = crate::app::Mode::Normal;
        app.handle_msg(Msg::Prs(
            0,
            Ok((1..=12)
                .map(|n| fixtures::draft(n, &format!("PR {n}")))
                .collect()),
        ));
        press(&mut app, "am");
        let out = render(&mut app, 120, 40);
        assert!(out.contains("Merge 12 pull requests?"), "{out}");
        assert!(out.contains("…and 4 more"), "{out}");
        assert!(out.contains("⚠  …and 4 more"), "{out}");
        assert!(out.contains(" esc  cancel"), "key row still visible\n{out}");

        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        press(&mut app, "2 ");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("1 selected"), "{out}");
    }

    #[test]
    fn icon_and_wording_follow_the_forge() {
        let mut app = fixtures::app();
        let out = render(&mut app, 120, 30);
        assert!(out.contains("( o.o )"), "{out}");

        let mut app = fixtures::app_on(Kind::GitLab);
        let out = render(&mut app, 120, 30);
        for want in [r"\  V  /", "Merge Requests", "!101"] {
            assert!(out.contains(want), "missing {want:?} in\n{out}");
        }
        assert!(!out.contains("Pull") && !out.contains("#101"), "{out}");
        // no room for the icon
        assert!(!render(&mut app, 70, 30).contains(r"\  V  /"));

        press(&mut app, "m");
        let out = render(&mut app, 120, 30);
        assert!(out.contains("Merge merge request?"), "{out}");
        assert!(out.contains(" s  squash"), "{out}");
        assert!(!out.contains(" r  rebase"), "{out}");

        app.mode = Mode::Help;
        let out = render(&mut app, 120, 30);
        assert!(out.contains("Merge MR (choose merge/squash)"), "{out}");

        let mut app = fixtures::empty_app(Kind::GitLab);
        assert!(render(&mut app, 120, 30).contains("No merge requests"));
    }

    #[test]
    fn ci_tab_on_github() {
        let mut app = fixtures::app();
        app.runs[1].status = RunStatus::Running;
        app.runs[1].started_at = Some(ts(Duration::seconds(125)));
        // the running one, wide enough for every column
        press(&mut app, "3j");
        let out = render(&mut app, 260, 30);
        for want in [
            "Actions",
            " Workflow ",
            "#2001",
            "Nightly build",
            "✓ success",
            "● running",
            "Publish",
            "Event",
            "dave",
            "2m0", // took so far, from the preview and the table
            "o shows the details in the browser",
            "s  state",
        ] {
            assert!(out.contains(want), "missing {want:?} in\n{out}");
        }
        assert!(!out.contains("Source"), "{out}");

        // narrow: no branch, actor or timing columns
        let out = render(&mut app, 90, 30);
        let header = out.lines().find(|l| l.contains("Workflow")).unwrap();
        assert!(
            !header.contains("Branch") && !header.contains("Took"),
            "{header}"
        );
    }

    #[test]
    fn ci_tab_on_gitlab() {
        let mut app = fixtures::app_on(Kind::GitLab);
        app.runs[0].event = "merge_request_event".into();
        app.runs[0].duration = Some(3725);
        press(&mut app, "3");
        let out = render(&mut app, 200, 30);
        for want in [
            "Pipelines",
            " Source ",
            "merge request",
            "1h02m",
            " Ref ",
            "Took",
        ] {
            assert!(out.contains(want), "missing {want:?} in\n{out}");
        }
        let header = out.lines().find(|l| l.contains("Source")).unwrap();
        assert!(
            !header.contains("Workflow") && !header.contains("Event"),
            "{header}"
        );

        let mut app = fixtures::empty_app(Kind::GitLab);
        press(&mut app, "3");
        assert!(render(&mut app, 120, 30).contains("No pipelines"));
        app.loading_runs = true;
        assert!(render(&mut app, 120, 30).contains("Loading pipelines…"));
    }

    #[test]
    fn run_labels() {
        let mut run = fixtures::run(1, "t", RunStatus::Queued);
        assert_eq!(run_took(&run), "", "not started, whatever started_at says");
        run.status = RunStatus::Success;
        assert_eq!(
            run_took(&run),
            "",
            "finished, but GitHub doesn't say how long it took"
        );
        run.duration = Some(59);
        assert_eq!(run_took(&run), "59s");
        run.duration = Some(61);
        assert_eq!(run_took(&run), "1m01s");
        assert_eq!(event_name("workflow_dispatch"), "workflow dispatch");
        assert_eq!(event_name("merge_request_event"), "merge request");
        for s in [
            RunStatus::Queued,
            RunStatus::Running,
            RunStatus::Waiting,
            RunStatus::Success,
            RunStatus::Failed,
            RunStatus::Cancelled,
            RunStatus::Skipped,
        ] {
            let label = run_state(s).0;
            assert!(
                unicode_width::UnicodeWidthStr::width(label) <= 11,
                "{label}"
            );
        }
    }

    #[test]
    fn tabs_fit_by_dropping_the_icon() {
        let mut app = fixtures::app_on(Kind::GitLab);
        let out = render(&mut app, 80, 30);
        let tabs = out.lines().nth(2).unwrap();
        assert!(
            tabs.contains("Pipelines") && tabs.contains(" all "),
            "{tabs}"
        );
        assert!(!out.contains(r"\  V  /"), "{out}");
    }

    #[test]
    fn truncation() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("日本語テキスト", 7), "日本語…");
    }

    #[test]
    fn help_popup() {
        let mut app = fixtures::app();
        press(&mut app, "?");
        let out = render(&mut app, 120, 30);
        assert!(out.contains(" Keys "), "{out}");
        assert!(
            out.contains("Check out PR branch locally and quit"),
            "{out}"
        );
        assert!(out.contains("any key to close"), "{out}");
    }

    #[test]
    fn preview_scroll_is_clamped_and_cached() {
        let mut app = fixtures::app();
        app.prs[0].body = (1..=80).map(|i| format!("line {i}\n\n")).collect();
        app.detail_scroll = 1000;
        let out = render(&mut app, 200, 30);
        assert!(app.detail_scroll < 1000 && app.detail_scroll > 0);
        assert!(out.contains("line 80"), "scrolled to the end\n{out}");

        let key = app.preview_cache.as_ref().unwrap().0.clone();
        assert_eq!(key.0, "https://github.com/o/r/pull/101");
        // re-render hits the cache even if the body changes underneath it
        app.prs[0].body = "changed".into();
        let out = render(&mut app, 200, 30);
        assert!(!out.contains("changed"), "{out}");
        // a different width re-renders
        let out = render(&mut app, 210, 30);
        assert!(out.contains("changed"), "{out}");
    }

    #[test]
    fn long_lists_get_a_scrollbar() {
        let mut app = fixtures::empty_app(Kind::GitHub);
        let prs = (1..=50)
            .map(|n| fixtures::pr(n, &format!("PR {n}")))
            .collect();
        app.handle_msg(Msg::Prs(0, Ok(prs)));
        press(&mut app, "p");
        let out = render(&mut app, 100, 20);
        assert!(
            out.contains('█') || out.contains('║') || out.contains('┃'),
            "{out}"
        );
    }
}
