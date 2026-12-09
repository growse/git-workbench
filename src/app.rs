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
    /// Where the preview pane was last drawn, for routing mouse scrolls.
    pub detail_area: Option<Rect>,
    /// Rendered preview body, keyed by (url, updated_at, width).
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
        let mut app = Self::idle(repo);
        app.refresh_prs();
        app.refresh_issues();
        app
    }

    /// An app with no requests in flight. Tests use this to avoid calling `gh`.
    pub(crate) fn idle(repo: String) -> Self {
        let (tx, rx) = channel();
        App {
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
        }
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

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use serde_json::{Value, json};

    pub fn pr(number: u64, title: &str, extra: Value) -> PullRequest {
        let mut v = json!({
            "number": number,
            "title": title,
            "author": {"login": "alice"},
            "state": "OPEN",
            "headRefName": "feature",
            "baseRefName": "main",
            "updatedAt": "2026-01-01T00:00:00Z",
            "url": format!("https://github.com/o/r/pull/{number}"),
            "labels": [{"name": "Enhancement", "color": "a2eeef"}],
            "additions": 10,
            "deletions": 2,
            "body": "Some **body** text",
        });
        if let (Some(v), Some(extra)) = (v.as_object_mut(), extra.as_object()) {
            for (k, x) in extra {
                v.insert(k.clone(), x.clone());
            }
        }
        serde_json::from_value(v).unwrap()
    }

    pub fn issue(number: u64, title: &str) -> Issue {
        Issue {
            number,
            title: title.into(),
            author: Some(github::Author {
                login: "bob".into(),
            }),
            state: "OPEN".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            url: format!("https://github.com/o/r/issues/{number}"),
            labels: vec![github::Label {
                name: "bug".into(),
                color: "d73a4a".into(),
            }],
            assignees: vec![],
            comment_count: 0,
            body: String::new(),
        }
    }

    /// An app with three PRs and two issues loaded, nothing in flight.
    pub fn app() -> App {
        let mut app = App::idle("o/r".into());
        app.handle_msg(Msg::Prs(
            0,
            Ok(vec![
                pr(101, "Add widgets", json!({})),
                pr(102, "Fix gadgets", json!({"author": {"login": "carol"}})),
                pr(103, "Draft thing", json!({"isDraft": true})),
            ]),
        ));
        app.handle_msg(Msg::Issues(
            0,
            Ok(vec![issue(201, "Crash on start"), issue(202, "Typo")]),
        ));
        app
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use anyhow::anyhow;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent {
            code: KeyCode::Char(c),
            modifiers: KeyModifiers::CONTROL,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn press(app: &mut App, keys: &str) {
        for c in keys.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn selected_pr(app: &App) -> u64 {
        app.selected_pr().unwrap().number
    }

    #[test]
    fn loads_and_selects_first_row() {
        let app = app();
        assert!(!app.loading_prs && !app.loading_issues);
        assert_eq!(app.prs.len(), 3);
        assert_eq!(selected_pr(&app), 101);
        assert_eq!(app.selected_issue().unwrap().number, 201);
    }

    #[test]
    fn stale_responses_are_ignored() {
        let mut app = app();
        app.handle_msg(Msg::Prs(99, Ok(vec![])));
        app.handle_msg(Msg::Issues(99, Ok(vec![])));
        assert_eq!(app.prs.len(), 3);
        assert_eq!(app.issues.len(), 2);
    }

    #[test]
    fn load_errors_set_status() {
        let mut app = app();
        app.handle_msg(Msg::Prs(0, Err(anyhow!("bad\nthing"))));
        let st = app.status.as_ref().unwrap();
        assert!(st.error);
        assert_eq!(st.text, "Failed to load PRs: bad thing");
        assert_eq!(app.prs.len(), 3, "existing data is kept");

        app.handle_msg(Msg::Issues(0, Err(anyhow!("nope"))));
        assert_eq!(app.status.unwrap().text, "Failed to load issues: nope");
    }

    #[test]
    fn failed_merge_clears_in_flight_and_reports() {
        let mut app = app();
        app.merging = vec![101, 102];
        app.handle_msg(Msg::Merged(
            101,
            MergeMethod::Squash,
            Err(anyhow!("conflict")),
        ));
        assert_eq!(app.merging, vec![102]);
        let st = app.status.unwrap();
        assert!(st.error);
        assert_eq!(st.text, "Merge of #101 failed: conflict");
    }

    #[test]
    fn navigation_keys() {
        let mut app = app();
        press(&mut app, "j");
        assert_eq!(selected_pr(&app), 102);
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(selected_pr(&app), 103, "clamped at the bottom");
        press(&mut app, "k");
        assert_eq!(selected_pr(&app), 102);
        app.on_key(key(KeyCode::Up));
        app.on_key(key(KeyCode::Up));
        assert_eq!(selected_pr(&app), 101, "clamped at the top");
        press(&mut app, "G");
        assert_eq!(selected_pr(&app), 103);
        press(&mut app, "g");
        assert_eq!(selected_pr(&app), 101);
        app.on_key(key(KeyCode::End));
        assert_eq!(selected_pr(&app), 103);
        app.on_key(key(KeyCode::Home));
        assert_eq!(selected_pr(&app), 101);
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(selected_pr(&app), 103);
        app.on_key(key(KeyCode::PageUp));
        assert_eq!(selected_pr(&app), 101);
        app.on_key(ctrl('d'));
        assert_eq!(selected_pr(&app), 103);
        app.on_key(ctrl('u'));
        assert_eq!(selected_pr(&app), 101);
    }

    #[test]
    fn moving_resets_detail_scroll() {
        let mut app = app();
        press(&mut app, "JJJ");
        assert_eq!(app.detail_scroll, 3);
        press(&mut app, "K");
        assert_eq!(app.detail_scroll, 2);
        press(&mut app, "j");
        assert_eq!(app.detail_scroll, 0);
        press(&mut app, "K");
        assert_eq!(app.detail_scroll, 0, "saturates at zero");
    }

    #[test]
    fn moving_in_an_empty_list_clears_selection() {
        let mut app = App::idle("o/r".into());
        press(&mut app, "j");
        assert_eq!(app.pr_table.selected(), None);
        press(&mut app, "G");
        assert_eq!(app.pr_table.selected(), None);
    }

    #[test]
    fn tab_switching() {
        let mut app = app();
        for code in [
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Char('h'),
            KeyCode::Char('l'),
        ] {
            let before = app.tab;
            app.on_key(key(code));
            assert_ne!(app.tab, before, "{code:?}");
        }
        press(&mut app, "2");
        assert_eq!(app.tab, Tab::Issues);
        press(&mut app, "j");
        assert_eq!(app.selected_issue().unwrap().number, 202);
        assert_eq!(selected_pr(&app), 101, "PR selection untouched");
        press(&mut app, "1");
        assert_eq!(app.tab, Tab::Prs);
    }

    #[test]
    fn filter_mode() {
        let mut app = app();
        press(&mut app, "/");
        assert!(matches!(app.mode, Mode::Filter));
        press(&mut app, "gadg");
        assert_eq!(app.filter, "gadg");
        assert_eq!(app.visible_prs().len(), 1);
        assert_eq!(selected_pr(&app), 102);
        // 'q' is text while filtering, not quit
        press(&mut app, "q");
        assert!(!app.quit);
        assert!(app.visible_prs().is_empty());
        assert_eq!(app.selected_pr().map(|p| p.number), None);
        app.on_key(key(KeyCode::Backspace));
        assert_eq!(selected_pr(&app), 102);
        app.on_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.filter, "gadg", "filter kept after enter");

        // Esc in normal mode with an active filter clears it rather than quitting
        app.on_key(key(KeyCode::Esc));
        assert!(app.filter.is_empty());
        assert!(!app.quit);
        assert_eq!(app.visible_prs().len(), 3);

        // Esc in filter mode clears and leaves
        press(&mut app, "/x");
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.filter.is_empty());

        // Up/Down leave filter mode too; other keys are ignored
        press(&mut app, "/");
        app.on_key(key(KeyCode::F(1)));
        assert!(matches!(app.mode, Mode::Filter));
        app.on_key(key(KeyCode::Down));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn filter_matches_number_author_and_label() {
        let mut app = app();
        let visible = |app: &App| {
            app.visible_prs()
                .iter()
                .map(|p| p.number)
                .collect::<Vec<_>>()
        };
        app.filter = "#102".into();
        assert_eq!(visible(&app), vec![102]);
        app.filter = "10".into();
        assert_eq!(visible(&app), vec![101, 102, 103]);
        app.filter = "CAROL".into();
        assert_eq!(visible(&app), vec![102]);
        app.filter = "enhance".into();
        assert_eq!(visible(&app), vec![101, 102, 103]);
        app.filter = "crash".into();
        assert!(visible(&app).is_empty());
        assert_eq!(app.visible_issues().len(), 1);
    }

    #[test]
    fn selection_clamps_when_list_shrinks() {
        let mut app = app();
        press(&mut app, "G");
        app.handle_msg(Msg::Prs(0, Ok(vec![pr(1, "only", json!({}))])));
        assert_eq!(selected_pr(&app), 1);
        app.handle_msg(Msg::Prs(0, Ok(vec![])));
        assert_eq!(app.pr_table.selected(), None);
    }

    #[test]
    fn help_mode_closes_on_any_key() {
        let mut app = app();
        press(&mut app, "?");
        assert!(matches!(app.mode, Mode::Help));
        press(&mut app, "q");
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.quit, "the closing key is swallowed");
    }

    #[test]
    fn quit_keys() {
        for k in [key(KeyCode::Char('q')), key(KeyCode::Esc), ctrl('c')] {
            let mut app = app();
            app.on_key(k);
            assert!(app.quit, "{k:?}");
        }
        // ctrl-c quits from any mode
        let mut app = app();
        press(&mut app, "/");
        app.on_key(ctrl('c'));
        assert!(app.quit);
    }

    #[test]
    fn toggle_preview() {
        let mut app = app();
        press(&mut app, "p");
        assert!(!app.show_detail);
        app.on_key(key(KeyCode::Enter));
        assert!(app.show_detail);
    }

    #[test]
    fn merge_confirmation_flow() {
        let mut app = app();
        press(&mut app, "m");
        match &app.mode {
            Mode::ConfirmMerge {
                number,
                title,
                warning,
            } => {
                assert_eq!(*number, 101);
                assert_eq!(title, "Add widgets");
                assert_eq!(*warning, None);
            }
            _ => panic!("expected merge confirmation"),
        }
        // unrelated keys keep the dialog open
        press(&mut app, "x");
        assert!(matches!(app.mode, Mode::ConfirmMerge { .. }));
        app.mode = Mode::Normal;
        for k in [
            key(KeyCode::Esc),
            key(KeyCode::Char('n')),
            key(KeyCode::Char('q')),
        ] {
            press(&mut app, "m");
            assert!(matches!(app.mode, Mode::ConfirmMerge { .. }));
            app.on_key(k);
            assert!(matches!(app.mode, Mode::Normal), "{k:?}");
            assert!(!app.quit);
        }
        assert!(app.merging.is_empty());
    }

    fn merge_warning(app: &mut App) -> Option<String> {
        app.on_key(key(KeyCode::Char('m')));
        let w = match &app.mode {
            Mode::ConfirmMerge { warning, .. } => warning.clone(),
            _ => panic!("expected merge confirmation"),
        };
        app.mode = Mode::Normal;
        w
    }

    #[test]
    fn merge_warnings() {
        let mut app = app();
        press(&mut app, "G");
        assert_eq!(
            merge_warning(&mut app).as_deref(),
            Some("This PR is a draft.")
        );

        let conflicting = pr(1, "c", json!({"mergeable": "CONFLICTING"}));
        let failing = pr(
            2,
            "f",
            json!({"statusCheckRollup": [{"status": "COMPLETED", "conclusion": "FAILURE"}]}),
        );
        app.handle_msg(Msg::Prs(0, Ok(vec![conflicting, failing])));
        press(&mut app, "g");
        assert_eq!(
            merge_warning(&mut app).as_deref(),
            Some("This PR has merge conflicts.")
        );
        press(&mut app, "j");
        assert_eq!(
            merge_warning(&mut app).as_deref(),
            Some("Some checks are failing.")
        );
    }

    #[test]
    fn merge_refusals() {
        let mut app = app();
        app.merging.push(101);
        press(&mut app, "m");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.status.take().unwrap().text,
            "PR #101 is already being merged"
        );

        app.handle_msg(Msg::Prs(
            0,
            Ok(vec![pr(5, "old", json!({"state": "MERGED"}))]),
        ));
        press(&mut app, "m");
        assert_eq!(app.status.take().unwrap().text, "PR #5 is merged");

        press(&mut app, "2m");
        assert_eq!(
            app.status.take().unwrap().text,
            "Merging only applies to pull requests"
        );

        // nothing selected: nothing happens
        let mut empty = App::idle("o/r".into());
        press(&mut empty, "m");
        assert!(matches!(empty.mode, Mode::Normal));
        assert!(empty.status.is_none());
    }

    #[test]
    fn checkout() {
        let mut app = app();
        press(&mut app, "jb");
        assert_eq!(app.checkout, Some(102));
        assert!(app.quit);

        let mut app = super::fixtures::app();
        press(&mut app, "2b");
        assert_eq!(app.checkout, None);
        assert!(!app.quit);
        assert_eq!(
            app.status.unwrap().text,
            "Checkout only applies to pull requests"
        );
    }

    #[test]
    fn mouse_scrolls_list_or_preview() {
        let mut app = app();
        app.detail_area = Some(Rect::new(50, 0, 50, 20));
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 10, 5));
        assert_eq!(selected_pr(&app), 102);
        app.on_mouse(mouse(MouseEventKind::ScrollUp, 10, 5));
        assert_eq!(selected_pr(&app), 101);

        app.on_mouse(mouse(MouseEventKind::ScrollDown, 60, 5));
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 60, 5));
        assert_eq!(app.detail_scroll, 6);
        app.on_mouse(mouse(MouseEventKind::ScrollUp, 60, 5));
        assert_eq!(app.detail_scroll, 3);
        assert_eq!(selected_pr(&app), 101);

        app.on_mouse(mouse(MouseEventKind::ScrollRight, 10, 5));
        app.on_mouse(mouse(
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            10,
            5,
        ));
        assert_eq!(selected_pr(&app), 101);

        // ignored outside normal mode
        app.mode = Mode::Help;
        app.on_mouse(mouse(MouseEventKind::ScrollDown, 10, 5));
        assert_eq!(selected_pr(&app), 101);
    }
}
