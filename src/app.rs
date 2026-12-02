//! Application state and key handling. Network calls run on background threads
//! and report back over a channel so the UI never blocks.

use crate::github::{self, Issue, MergeMethod, PullRequest, author_login};
use anyhow::Result;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::TableState;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Prs,
    Issues,
}

pub enum Mode {
    Normal,
    Filter,
    ConfirmMerge {
        number: u64,
        title: String,
        warning: Option<String>,
    },
    Help,
}

pub enum Msg {
    /// Responses carry the request generation so stale ones can be dropped.
    Prs(u64, Result<Vec<PullRequest>>),
    Issues(u64, Result<Vec<Issue>>),
    Merged(u64, MergeMethod, Result<()>),
}

pub const PR_STATES: &[&str] = &["open", "merged", "closed", "all"];
pub const ISSUE_STATES: &[&str] = &["open", "closed", "all"];

pub struct Status {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct App {
    pub repo: String,
    pub tab: Tab,
    pub mode: Mode,
    pub prs: Vec<PullRequest>,
    pub issues: Vec<Issue>,
    pub pr_table: TableState,
    pub issue_table: TableState,
    pub pr_state: usize,
    pub issue_state: usize,
    pub filter: String,
    pub show_detail: bool,
    pub detail_scroll: u16,
    pub loading_prs: bool,
    pub loading_issues: bool,
    pr_gen: u64,
    issue_gen: u64,
    /// Rendered preview body, keyed by (url, updated_at, width).
    /// Where the preview pane was last drawn, for routing mouse scrolls.
    pub detail_area: Option<Rect>,
    pub preview_cache: Option<((String, String, u16), Vec<ratatui::text::Line<'static>>)>,
    /// PRs with a merge currently in flight.
    pub merging: Vec<u64>,
    pub status: Option<Status>,
    pub tick: usize,
    pub quit: bool,
    /// PR to `gh pr checkout` after the TUI exits.
    pub checkout: Option<u64>,
    tx: Sender<Msg>,
    pub rx: Receiver<Msg>,
}

impl App {
    pub fn new(repo: String) -> Self {
        let (tx, rx) = channel();
        let mut app = App {
            repo,
            tab: Tab::Prs,
            mode: Mode::Normal,
            prs: vec![],
            issues: vec![],
            pr_table: TableState::default(),
            issue_table: TableState::default(),
            pr_state: 0,
            issue_state: 0,
            filter: String::new(),
            show_detail: true,
            detail_scroll: 0,
            loading_prs: false,
            loading_issues: false,
            pr_gen: 0,
            issue_gen: 0,
            detail_area: None,
            preview_cache: None,
            merging: vec![],
            status: None,
            tick: 0,
            quit: false,
            checkout: None,
            tx,
            rx,
        };
        app.refresh_prs();
        app.refresh_issues();
        app
    }

    // ---------- data loading ----------

    fn refresh_prs(&mut self) {
        self.loading_prs = true;
        self.pr_gen += 1;
        let (tx, repo, state, generation) = (
            self.tx.clone(),
            self.repo.clone(),
            PR_STATES[self.pr_state],
            self.pr_gen,
        );
        thread::spawn(move || {
            let _ = tx.send(Msg::Prs(generation, github::list_prs(&repo, state)));
        });
    }

    fn refresh_issues(&mut self) {
        self.loading_issues = true;
        self.issue_gen += 1;
        let (tx, repo, state, generation) = (
            self.tx.clone(),
            self.repo.clone(),
            ISSUE_STATES[self.issue_state],
            self.issue_gen,
        );
        thread::spawn(move || {
            let _ = tx.send(Msg::Issues(generation, github::list_issues(&repo, state)));
        });
    }

    fn refresh_current(&mut self) {
        match self.tab {
            Tab::Prs => self.refresh_prs(),
            Tab::Issues => self.refresh_issues(),
        }
    }

    pub fn handle_msg(&mut self, msg: Msg) {
        // A newer request for the same list has been issued since this one
        // (e.g. the state filter was cycled again); ignore the stale result.
        let stale = match &msg {
            Msg::Prs(g, _) => *g != self.pr_gen,
            Msg::Issues(g, _) => *g != self.issue_gen,
            Msg::Merged(..) => false,
        };
        if stale {
            return;
        }
        match msg {
            Msg::Prs(_, res) => {
                self.loading_prs = false;
                match res {
                    Ok(prs) => {
                        self.prs = prs;
                        self.clamp_all();
                    }
                    Err(e) => self.set_error(format!("Failed to load PRs: {e}")),
                }
            }
            Msg::Issues(_, res) => {
                self.loading_issues = false;
                match res {
                    Ok(issues) => {
                        self.issues = issues;
                        self.clamp_all();
                    }
                    Err(e) => self.set_error(format!("Failed to load issues: {e}")),
                }
            }
            Msg::Merged(n, method, res) => {
                self.merging.retain(|m| *m != n);
                match res {
                    Ok(()) => {
                        self.set_info(format!("{} PR #{n}", method.verb()));
                        self.refresh_prs();
                    }
                    Err(e) => self.set_error(format!("Merge of #{n} failed: {e}")),
                }
            }
        }
    }

    fn set_info(&mut self, text: String) {
        self.status = Some(Status {
            text,
            error: false,
            at: Instant::now(),
        });
    }

    fn set_error(&mut self, text: String) {
        self.status = Some(Status {
            text: text.replace('\n', " "),
            error: true,
            at: Instant::now(),
        });
    }

    // ---------- filtered views ----------

    fn matches(&self, number: u64, title: &str, author: &str, labels: &[github::Label]) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let f = self.filter.to_lowercase();
        let f = f.trim_start_matches('#');
        number.to_string().starts_with(f)
            || title.to_lowercase().contains(f)
            || author.to_lowercase().contains(f)
            || labels.iter().any(|l| l.name.to_lowercase().contains(f))
    }

    pub fn visible_prs(&self) -> Vec<&PullRequest> {
        self.prs
            .iter()
            .filter(|p| self.matches(p.number, &p.title, author_login(&p.author), &p.labels))
            .collect()
    }

    pub fn visible_issues(&self) -> Vec<&Issue> {
        self.issues
            .iter()
            .filter(|i| self.matches(i.number, &i.title, author_login(&i.author), &i.labels))
            .collect()
    }

    pub fn selected_pr(&self) -> Option<&PullRequest> {
        self.pr_table
            .selected()
            .and_then(|i| self.visible_prs().get(i).copied())
    }

    pub fn selected_issue(&self) -> Option<&Issue> {
        self.issue_table
            .selected()
            .and_then(|i| self.visible_issues().get(i).copied())
    }

    fn current(&mut self) -> (&mut TableState, usize) {
        match self.tab {
            Tab::Prs => {
                let n = self.visible_prs().len();
                (&mut self.pr_table, n)
            }
            Tab::Issues => {
                let n = self.visible_issues().len();
                (&mut self.issue_table, n)
            }
        }
    }

    pub fn on_mouse(&mut self, m: MouseEvent) {
        if !matches!(self.mode, Mode::Normal) {
            return;
        }
        let over_preview = self
            .detail_area
            .is_some_and(|a| a.contains(Position::new(m.column, m.row)));
        match (m.kind, over_preview) {
            (MouseEventKind::ScrollDown, true) => {
                self.detail_scroll = self.detail_scroll.saturating_add(3)
            }
            (MouseEventKind::ScrollUp, true) => {
                self.detail_scroll = self.detail_scroll.saturating_sub(3)
            }
            (MouseEventKind::ScrollDown, false) => self.move_by(1),
            (MouseEventKind::ScrollUp, false) => self.move_by(-1),
            // Horizontal scrolls, clicks, drags: deliberately ignored.
            _ => {}
        }
    }

    fn move_by(&mut self, delta: isize) {
        let (state, len) = self.current();
        if len == 0 {
            state.select(None);
            return;
        }
        let cur = state.selected().unwrap_or(0) as isize;
        state.select(Some((cur + delta).clamp(0, len as isize - 1) as usize));
        self.detail_scroll = 0;
    }

    fn move_to(&mut self, idx: usize) {
        let (state, len) = self.current();
        if len > 0 {
            state.select(Some(idx.min(len - 1)));
        }
        self.detail_scroll = 0;
    }

    fn clamp_all(&mut self) {
        let (p, i) = (self.visible_prs().len(), self.visible_issues().len());
        clamp(&mut self.pr_table, p);
        clamp(&mut self.issue_table, i);
    }

    // ---------- actions ----------

    fn open_selected(&mut self) {
        let url = match self.tab {
            Tab::Prs => self.selected_pr().map(|p| p.url.clone()),
            Tab::Issues => self.selected_issue().map(|i| i.url.clone()),
        };
        if let Some(url) = url {
            match open::that_detached(&url) {
                Ok(()) => self.set_info(format!("Opened {url}")),
                Err(e) => self.set_error(format!("Could not open browser: {e}")),
            }
        }
    }

    fn request_merge(&mut self) {
        if self.tab != Tab::Prs {
            self.set_error("Merging only applies to pull requests".into());
            return;
        }
        let Some(pr) = self.selected_pr() else { return };
        if self.merging.contains(&pr.number) {
            let msg = format!("PR #{} is already being merged", pr.number);
            self.set_error(msg);
            return;
        }
        if pr.state != "OPEN" {
            let msg = format!("PR #{} is {}", pr.number, pr.state.to_lowercase());
            self.set_error(msg);
            return;
        }
        let warning = if pr.is_draft {
            Some("This PR is a draft.".to_string())
        } else if pr.mergeable.as_deref() == Some("CONFLICTING") {
            Some("This PR has merge conflicts.".to_string())
        } else if pr.checks() == github::Checks::Failing {
            Some("Some checks are failing.".to_string())
        } else {
            None
        };
        self.mode = Mode::ConfirmMerge {
            number: pr.number,
            title: pr.title.clone(),
            warning,
        };
    }

    fn request_checkout(&mut self) {
        if self.tab != Tab::Prs {
            self.set_error("Checkout only applies to pull requests".into());
            return;
        }
        if let Some(n) = self.selected_pr().map(|p| p.number) {
            self.checkout = Some(n);
            self.quit = true;
        }
    }

    fn do_merge(&mut self, number: u64, method: MergeMethod) {
        self.mode = Mode::Normal;
        self.merging.push(number);
        let (tx, repo) = (self.tx.clone(), self.repo.clone());
        thread::spawn(move || {
            let res = github::merge_pr(&repo, number, method);
            let _ = tx.send(Msg::Merged(number, method, res));
        });
    }

    fn cycle_state(&mut self) {
        match self.tab {
            Tab::Prs => {
                self.pr_state = (self.pr_state + 1) % PR_STATES.len();
                self.prs.clear();
                self.pr_table.select(None);
                self.refresh_prs();
            }
            Tab::Issues => {
                self.issue_state = (self.issue_state + 1) % ISSUE_STATES.len();
                self.issues.clear();
                self.issue_table.select(None);
                self.refresh_issues();
            }
        }
    }

    fn switch_tab(&mut self, tab: Tab) {
        self.tab = tab;
        self.detail_scroll = 0;
    }

    // ---------- key handling ----------

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        match &self.mode {
            Mode::Help => self.mode = Mode::Normal,
            Mode::Filter => match key.code {
                KeyCode::Esc => {
                    self.filter.clear();
                    self.mode = Mode::Normal;
                    self.clamp_all();
                }
                KeyCode::Enter | KeyCode::Down | KeyCode::Up => {
                    self.mode = Mode::Normal;
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.clamp_all();
                }
                KeyCode::Char(c) => {
                    self.filter.push(c);
                    self.pr_table.select(Some(0));
                    self.issue_table.select(Some(0));
                    self.clamp_all();
                }
                _ => {}
            },
            Mode::ConfirmMerge { number, .. } => {
                let n = *number;
                match key.code {
                    KeyCode::Char('m' | 'y') | KeyCode::Enter => {
                        self.do_merge(n, MergeMethod::Merge)
                    }
                    KeyCode::Char('s') => self.do_merge(n, MergeMethod::Squash),
                    KeyCode::Char('r') => self.do_merge(n, MergeMethod::Rebase),
                    KeyCode::Esc | KeyCode::Char('n' | 'q') => self.mode = Mode::Normal,
                    _ => {}
                }
            }
            Mode::Normal => self.on_normal_key(key),
        }
    }

    fn on_normal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.clamp_all();
            }
            KeyCode::Esc => self.quit = true,
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Tab
            | KeyCode::BackTab
            | KeyCode::Char('h' | 'l')
            | KeyCode::Left
            | KeyCode::Right => self.switch_tab(if self.tab == Tab::Prs {
                Tab::Issues
            } else {
                Tab::Prs
            }),
            KeyCode::Char('1') => self.switch_tab(Tab::Prs),
            KeyCode::Char('2') => self.switch_tab(Tab::Issues),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => self.move_by(10),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.move_by(-10)
            }
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(usize::MAX),
            KeyCode::Char('J') => self.detail_scroll = self.detail_scroll.saturating_add(1),
            KeyCode::Char('K') => self.detail_scroll = self.detail_scroll.saturating_sub(1),
            KeyCode::Char('p') | KeyCode::Enter => self.show_detail = !self.show_detail,
            KeyCode::Char('/') => self.mode = Mode::Filter,
            KeyCode::Char('s') => self.cycle_state(),
            KeyCode::Char('r') => self.refresh_current(),
            KeyCode::Char('R') => {
                self.refresh_prs();
                self.refresh_issues();
            }
            KeyCode::Char('o') => self.open_selected(),
            KeyCode::Char('m') => self.request_merge(),
            KeyCode::Char('b') => self.request_checkout(),
            _ => {}
        }
    }
}

fn clamp(state: &mut TableState, len: usize) {
    match (state.selected(), len) {
        (_, 0) => state.select(None),
        (None, _) => state.select(Some(0)),
        (Some(i), n) if i >= n => state.select(Some(n - 1)),
        _ => {}
    }
}
