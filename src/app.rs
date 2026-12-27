//! Application state and key handling. Network calls run on background threads
//! and report back over a channel so the UI never blocks.

use crate::forge::{
    Checks, Forge, Issue, Kind, Label, MergeMethod, PullRequest, Repo, Run, author_login,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use ratatui::widgets::TableState;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Prs,
    Issues,
    /// GitHub Actions runs or GitLab pipelines.
    Runs,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Prs, Tab::Issues, Tab::Runs];

    fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap_or(0)
    }

    fn next(self) -> Tab {
        Tab::ALL[(self.index() + 1) % Tab::ALL.len()]
    }

    fn prev(self) -> Tab {
        Tab::ALL[(self.index() + Tab::ALL.len() - 1) % Tab::ALL.len()]
    }
}

/// Something done to one or more PRs that needs confirming first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Merge,
    Rebase,
}

pub enum Mode {
    Normal,
    Filter,
    Confirm {
        action: Action,
        /// The PRs to act on, as (number, title).
        targets: Vec<(u64, String)>,
        warnings: Vec<String>,
    },
    Help,
}

pub enum Msg {
    /// Responses carry the request generation so stale ones can be dropped.
    Prs(u64, Result<Vec<PullRequest>>),
    Issues(u64, Result<Vec<Issue>>),
    Runs(u64, Result<Vec<Run>>),
    Merged(u64, MergeMethod, Result<()>),
    Rebased(u64, Result<()>),
}

/// PRs with an operation in flight, plus how the ones that have finished
/// went, so a single summary can be shown once they're all done.
#[derive(Default)]
pub struct InFlight {
    pub prs: Vec<u64>,
    ok: Vec<u64>,
    failed: Vec<(u64, String)>,
}

impl InFlight {
    fn start(&mut self, numbers: &[u64]) {
        if self.prs.is_empty() {
            self.ok.clear();
            self.failed.clear();
        }
        self.prs.extend_from_slice(numbers);
    }

    /// Record a result. Once nothing is left in flight, returns a summary of
    /// the whole batch and whether anything in it failed.
    fn finish(
        &mut self,
        n: u64,
        res: Result<()>,
        verb: &str,
        noun: &str,
        kind: Kind,
    ) -> Option<(String, bool)> {
        self.prs.retain(|m| *m != n);
        match res {
            Ok(()) => self.ok.push(n),
            Err(e) => self.failed.push((n, e.to_string())),
        }
        if !self.prs.is_empty() {
            return None;
        }
        let (short, sigil) = (kind.short(), kind.sigil());
        let list = |ns: &[u64]| {
            ns.iter()
                .map(|n| format!("{sigil}{n}"))
                .collect::<Vec<_>>()
                .join(" ")
        };
        let summary = match (self.ok.as_slice(), self.failed.as_slice()) {
            ([n], []) => format!("{verb} {short} {sigil}{n}"),
            (ok, []) => format!("{verb} {} {short}s: {}", ok.len(), list(ok)),
            ([], [(n, e)]) => format!("{noun} of {sigil}{n} failed: {e}"),
            (ok, failed) => {
                let failed = failed
                    .iter()
                    .map(|(n, e)| format!("{sigil}{n} ({e})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                if ok.is_empty() {
                    format!("{noun} failed for {failed}")
                } else {
                    format!("{verb} {}; {noun} failed for {failed}", list(ok))
                }
            }
        };
        Some((summary, !self.failed.is_empty()))
    }
}

pub const PR_STATES: &[&str] = &["open", "merged", "closed", "all"];
pub const ISSUE_STATES: &[&str] = &["open", "closed", "all"];
pub const RUN_STATES: &[&str] = &["all", "running", "failed", "success"];

/// How often to reload the CI tab while something on it is still going.
const RUN_REFRESH: Duration = Duration::from_secs(15);

/// Runs older than this that still say they're going are probably stuck
/// (GitHub never clears some queued ones), so aren't worth reloading for.
const STUCK_AFTER_HOURS: i64 = 24;

fn recently_active(run: &Run) -> bool {
    run.status.active()
        && DateTime::parse_from_rfc3339(&run.created_at)
            .is_ok_and(|t| (Utc::now() - t.with_timezone(&Utc)).num_hours() < STUCK_AFTER_HOURS)
}

pub struct Status {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct App {
    pub repo: Repo,
    forge: Arc<dyn Forge>,
    pub tab: Tab,
    pub mode: Mode,
    pub prs: Vec<PullRequest>,
    pub issues: Vec<Issue>,
    pub runs: Vec<Run>,
    pub pr_table: TableState,
    pub issue_table: TableState,
    pub run_table: TableState,
    pub pr_state: usize,
    pub issue_state: usize,
    pub run_state: usize,
    pub filter: String,
    pub show_detail: bool,
    pub detail_scroll: u16,
    pub loading_prs: bool,
    pub loading_issues: bool,
    pub loading_runs: bool,
    pr_gen: u64,
    issue_gen: u64,
    run_gen: u64,
    /// When the CI tab last finished loading, for refreshing it automatically.
    runs_loaded_at: Option<Instant>,
    /// Where the preview pane was last drawn, for routing mouse scrolls.
    pub detail_area: Option<Rect>,
    /// Rendered preview body, keyed by (url, updated_at, width).
    pub preview_cache: Option<((String, String, u16), Vec<ratatui::text::Line<'static>>)>,
    /// PRs with a merge currently in flight.
    pub merging: InFlight,
    /// PRs with a rebase currently in flight.
    pub rebasing: InFlight,
    /// Rows marked for a bulk action, by number.
    pub marked_prs: BTreeSet<u64>,
    pub marked_issues: BTreeSet<u64>,
    /// CI runs are marked by id: GitHub numbers them per workflow.
    pub marked_runs: BTreeSet<u64>,
    pub status: Option<Status>,
    pub tick: usize,
    pub quit: bool,
    /// PR to check out after the TUI exits.
    pub checkout: Option<PullRequest>,
    /// Quit as soon as nothing is in flight any more.
    quitting: bool,
    tx: Sender<Msg>,
    pub rx: Receiver<Msg>,
}

impl App {
    pub fn new(repo: Repo, forge: Arc<dyn Forge>) -> Self {
        let mut app = Self::idle(repo, forge);
        app.refresh_prs();
        app.refresh_issues();
        app.refresh_runs();
        app
    }

    /// An app with no requests in flight.
    pub(crate) fn idle(repo: Repo, forge: Arc<dyn Forge>) -> Self {
        let (tx, rx) = channel();
        App {
            repo,
            forge,
            tab: Tab::Prs,
            mode: Mode::Normal,
            prs: vec![],
            issues: vec![],
            runs: vec![],
            pr_table: TableState::default(),
            issue_table: TableState::default(),
            run_table: TableState::default(),
            pr_state: 0,
            issue_state: 0,
            run_state: 0,
            filter: String::new(),
            show_detail: true,
            detail_scroll: 0,
            loading_prs: false,
            loading_issues: false,
            loading_runs: false,
            pr_gen: 0,
            issue_gen: 0,
            run_gen: 0,
            runs_loaded_at: None,
            detail_area: None,
            preview_cache: None,
            merging: InFlight::default(),
            rebasing: InFlight::default(),
            marked_prs: BTreeSet::new(),
            marked_issues: BTreeSet::new(),
            marked_runs: BTreeSet::new(),
            status: None,
            tick: 0,
            quit: false,
            checkout: None,
            quitting: false,
            tx,
            rx,
        }
    }

    // ---------- data loading ----------

    fn refresh_prs(&mut self) {
        self.loading_prs = true;
        self.pr_gen += 1;
        let (tx, forge, state, generation) = (
            self.tx.clone(),
            self.forge.clone(),
            PR_STATES[self.pr_state],
            self.pr_gen,
        );
        thread::spawn(move || {
            let _ = tx.send(Msg::Prs(generation, forge.list_prs(state)));
        });
    }

    fn refresh_issues(&mut self) {
        self.loading_issues = true;
        self.issue_gen += 1;
        let (tx, forge, state, generation) = (
            self.tx.clone(),
            self.forge.clone(),
            ISSUE_STATES[self.issue_state],
            self.issue_gen,
        );
        thread::spawn(move || {
            let _ = tx.send(Msg::Issues(generation, forge.list_issues(state)));
        });
    }

    fn refresh_runs(&mut self) {
        self.loading_runs = true;
        self.run_gen += 1;
        let (tx, forge, state, generation) = (
            self.tx.clone(),
            self.forge.clone(),
            RUN_STATES[self.run_state],
            self.run_gen,
        );
        thread::spawn(move || {
            let _ = tx.send(Msg::Runs(generation, forge.list_runs(state)));
        });
    }

    fn refresh_current(&mut self) {
        match self.tab {
            Tab::Prs => self.refresh_prs(),
            Tab::Issues => self.refresh_issues(),
            Tab::Runs => self.refresh_runs(),
        }
    }

    fn refresh_all(&mut self) {
        self.refresh_prs();
        self.refresh_issues();
        self.refresh_runs();
    }

    /// Called regularly. Keeps the CI tab up to date while it's on screen and
    /// something on it is still going.
    pub fn on_tick(&mut self) {
        let due = self
            .runs_loaded_at
            .is_some_and(|at| at.elapsed() >= RUN_REFRESH);
        if self.tab == Tab::Runs
            && due
            && !self.loading_runs
            && self.runs.iter().any(recently_active)
        {
            self.refresh_runs();
        }
    }

    pub fn handle_msg(&mut self, msg: Msg) {
        // A newer request for the same list has been issued since this one
        // (e.g. the state filter was cycled again); ignore the stale result.
        let stale = match &msg {
            Msg::Prs(g, _) => *g != self.pr_gen,
            Msg::Issues(g, _) => *g != self.issue_gen,
            Msg::Runs(g, _) => *g != self.run_gen,
            Msg::Merged(..) | Msg::Rebased(..) => false,
        };
        if stale {
            return;
        }
        match msg {
            Msg::Prs(_, res) => {
                self.loading_prs = false;
                match res {
                    Ok(prs) => {
                        self.marked_prs
                            .retain(|n| prs.iter().any(|p| p.number == *n));
                        self.prs = prs;
                        self.clamp_all();
                    }
                    Err(e) => {
                        let short = self.repo.kind.short();
                        self.set_error(format!("Failed to load {short}s: {e}"))
                    }
                }
            }
            Msg::Issues(_, res) => {
                self.loading_issues = false;
                match res {
                    Ok(issues) => {
                        self.marked_issues
                            .retain(|n| issues.iter().any(|i| i.number == *n));
                        self.issues = issues;
                        self.clamp_all();
                    }
                    Err(e) => self.set_error(format!("Failed to load issues: {e}")),
                }
            }
            Msg::Runs(_, res) => {
                self.loading_runs = false;
                // Even after a failure, so the next try waits a while.
                self.runs_loaded_at = Some(Instant::now());
                match res {
                    Ok(runs) => {
                        self.marked_runs
                            .retain(|id| runs.iter().any(|r| r.id == *id));
                        self.runs = runs;
                        self.clamp_all();
                    }
                    Err(e) => {
                        let noun = self.repo.kind.run_noun();
                        self.set_error(format!("Failed to load {noun}s: {e}"))
                    }
                }
            }
            Msg::Merged(n, method, res) => {
                let done = self
                    .merging
                    .finish(n, res, method.verb(), "Merge", self.repo.kind);
                self.batch_done(done);
            }
            Msg::Rebased(n, res) => {
                let done = self
                    .rebasing
                    .finish(n, res, "Rebased", "Rebase", self.repo.kind);
                self.batch_done(done);
            }
        }
    }

    fn batch_done(&mut self, done: Option<(String, bool)>) {
        let Some((text, failed)) = done else { return };
        if failed {
            // Stay, so that the error gets seen.
            self.quitting = false;
            self.checkout = None;
            self.set_error(text);
        } else {
            self.set_info(text);
        }
        if self.quitting && self.merging.prs.is_empty() && self.rebasing.prs.is_empty() {
            self.quit = true;
            return;
        }
        self.refresh_prs();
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

    fn matches(&self, number: u64, title: &str, author: &str, labels: &[Label]) -> bool {
        let labels = labels.iter().map(|l| l.name.as_str());
        self.matches_any(number, [title, author].into_iter().chain(labels))
    }

    /// Whether the filter is a prefix of the number, or in any of `fields`.
    fn matches_any<'a>(&self, number: u64, mut fields: impl Iterator<Item = &'a str>) -> bool {
        if self.filter.is_empty() {
            return true;
        }
        let f = self.filter.to_lowercase();
        let f = f.trim_start_matches(['#', '!']);
        number.to_string().starts_with(f) || fields.any(|s| s.to_lowercase().contains(f))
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

    pub fn visible_runs(&self) -> Vec<&Run> {
        self.runs
            .iter()
            .filter(|r| {
                let fields = [
                    r.title.as_str(),
                    &r.workflow,
                    &r.branch,
                    &r.event,
                    author_login(&r.actor),
                ];
                self.matches_any(r.number, fields.into_iter())
            })
            .collect()
    }

    pub fn selected_run(&self) -> Option<&Run> {
        self.run_table
            .selected()
            .and_then(|i| self.visible_runs().get(i).copied())
    }

    pub fn run_targets(&self) -> Vec<&Run> {
        if self.marked_runs.is_empty() {
            self.selected_run().into_iter().collect()
        } else {
            self.runs
                .iter()
                .filter(|r| self.marked_runs.contains(&r.id))
                .collect()
        }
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

    /// What an action applies to: the marked rows if there are any, otherwise
    /// the highlighted one.
    pub fn pr_targets(&self) -> Vec<&PullRequest> {
        if self.marked_prs.is_empty() {
            self.selected_pr().into_iter().collect()
        } else {
            self.prs
                .iter()
                .filter(|p| self.marked_prs.contains(&p.number))
                .collect()
        }
    }

    pub fn issue_targets(&self) -> Vec<&Issue> {
        if self.marked_issues.is_empty() {
            self.selected_issue().into_iter().collect()
        } else {
            self.issues
                .iter()
                .filter(|i| self.marked_issues.contains(&i.number))
                .collect()
        }
    }

    fn marks(&mut self) -> &mut BTreeSet<u64> {
        match self.tab {
            Tab::Prs => &mut self.marked_prs,
            Tab::Issues => &mut self.marked_issues,
            Tab::Runs => &mut self.marked_runs,
        }
    }

    fn toggle_mark(&mut self) {
        let n = match self.tab {
            Tab::Prs => self.selected_pr().map(|p| p.number),
            Tab::Issues => self.selected_issue().map(|i| i.number),
            Tab::Runs => self.selected_run().map(|r| r.id),
        };
        if let Some(n) = n {
            let marks = self.marks();
            if !marks.remove(&n) {
                marks.insert(n);
            }
            self.move_by(1);
        }
    }

    /// Mark every visible row, or unmark them all if they're all marked already.
    fn toggle_mark_all(&mut self) {
        let visible: Vec<u64> = match self.tab {
            Tab::Prs => self.visible_prs().iter().map(|p| p.number).collect(),
            Tab::Issues => self.visible_issues().iter().map(|i| i.number).collect(),
            Tab::Runs => self.visible_runs().iter().map(|r| r.id).collect(),
        };
        let marks = self.marks();
        if visible.iter().all(|n| marks.contains(n)) {
            for n in &visible {
                marks.remove(n);
            }
        } else {
            marks.extend(visible);
        }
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
            Tab::Runs => {
                let n = self.visible_runs().len();
                (&mut self.run_table, n)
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
        let (p, i, r) = (
            self.visible_prs().len(),
            self.visible_issues().len(),
            self.visible_runs().len(),
        );
        clamp(&mut self.pr_table, p);
        clamp(&mut self.issue_table, i);
        clamp(&mut self.run_table, r);
    }

    // ---------- actions ----------

    fn open_selected(&mut self) {
        let urls: Vec<String> = match self.tab {
            Tab::Prs => self.pr_targets().iter().map(|p| p.url.clone()).collect(),
            Tab::Issues => self.issue_targets().iter().map(|i| i.url.clone()).collect(),
            Tab::Runs => self.run_targets().iter().map(|r| r.url.clone()).collect(),
        };
        for url in &urls {
            if let Err(e) = open::that_detached(url) {
                self.set_error(format!("Could not open browser: {e}"));
                return;
            }
        }
        match urls.as_slice() {
            [] => {}
            [url] => self.set_info(format!("Opened {url}")),
            _ => self.set_info(format!("Opened {} in the browser", urls.len())),
        }
    }

    /// Why an action can't be applied to a PR right now, if it can't.
    fn blocker(&self, pr: &PullRequest) -> Option<String> {
        if self.merging.prs.contains(&pr.number) {
            Some("is already being merged".into())
        } else if self.rebasing.prs.contains(&pr.number) {
            Some("is being rebased".into())
        } else if pr.state != "OPEN" {
            Some(format!("is {}", pr.state.to_lowercase()))
        } else {
            None
        }
    }

    fn request(&mut self, action: Action) {
        if self.tab != Tab::Prs {
            let what = match action {
                Action::Merge => "Merging",
                Action::Rebase => "Rebasing",
            };
            self.set_error(format!("{what} only applies to {}s", self.repo.kind.long()));
            return;
        }
        let (short, sigil) = (self.repo.kind.short(), self.repo.kind.sigil());
        let prs = self.pr_targets();
        let single = prs.len() == 1;
        let mut targets = vec![];
        let mut skipped = vec![];
        let mut warnings = vec![];
        for pr in prs {
            if let Some(why) = self.blocker(pr) {
                skipped.push(format!("{sigil}{} {why}", pr.number));
                continue;
            }
            targets.push((pr.number, pr.title.clone()));
            if action == Action::Merge {
                let subject = if single {
                    format!("This {short}")
                } else {
                    format!("{sigil}{}", pr.number)
                };
                if pr.is_draft {
                    warnings.push(format!("{subject} is a draft."));
                } else if pr.mergeable.as_deref() == Some("CONFLICTING") {
                    warnings.push(format!("{subject} has merge conflicts."));
                } else if pr.checks == Checks::Failing {
                    warnings.push(format!("{subject} has failing checks."));
                }
            }
        }
        if targets.is_empty() {
            match skipped.as_slice() {
                [] => {}
                [why] => self.set_error(format!("{short} {why}")),
                _ => self.set_error(format!(
                    "None of the selected {short}s can be changed: {}",
                    skipped.join(", ")
                )),
            }
            return;
        }
        warnings.extend(skipped.into_iter().map(|s| format!("Skipping {s}.")));
        self.mode = Mode::Confirm {
            action,
            targets,
            warnings,
        };
    }

    /// Quit, but let merges and rebases finish first: they'd be cut short
    /// otherwise, some before they've even been sent. Asking twice quits anyway.
    fn request_quit(&mut self) {
        let what = match (self.merging.prs.is_empty(), self.rebasing.prs.is_empty()) {
            (false, _) => "merging",
            (_, false) => "rebasing",
            _ => {
                self.quit = true;
                return;
            }
        };
        if self.quitting {
            self.quit = true;
            return;
        }
        self.quitting = true;
        self.set_info(format!("Will quit when done {what} (again to quit now)"));
    }

    fn request_plain_quit(&mut self) {
        self.checkout = None;
        self.request_quit();
    }

    fn request_checkout(&mut self) {
        if self.tab != Tab::Prs {
            self.set_error(format!(
                "Checkout only applies to {}s",
                self.repo.kind.long()
            ));
            return;
        }
        if let Some(pr) = self.selected_pr().cloned() {
            self.checkout = Some(pr);
            self.request_quit();
        }
    }

    /// Merge the PRs one after another: merging several into the same base
    /// at once tends to fail with "base branch was modified".
    fn do_merge(&mut self, numbers: Vec<u64>, method: MergeMethod) {
        self.mode = Mode::Normal;
        self.marked_prs.clear();
        self.merging.start(&numbers);
        let (tx, forge) = (self.tx.clone(), self.forge.clone());
        thread::spawn(move || {
            for n in numbers {
                let res = forge.merge_pr(n, method);
                let _ = tx.send(Msg::Merged(n, method, res));
            }
        });
    }

    fn do_rebase(&mut self, numbers: Vec<u64>) {
        self.mode = Mode::Normal;
        self.marked_prs.clear();
        self.rebasing.start(&numbers);
        let (tx, forge) = (self.tx.clone(), self.forge.clone());
        thread::spawn(move || {
            for n in numbers {
                let res = forge.rebase_pr(n);
                let _ = tx.send(Msg::Rebased(n, res));
            }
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
            Tab::Runs => {
                self.run_state = (self.run_state + 1) % RUN_STATES.len();
                self.runs.clear();
                self.run_table.select(None);
                self.refresh_runs();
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
            self.request_plain_quit();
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
                    self.run_table.select(Some(0));
                    self.clamp_all();
                }
                _ => {}
            },
            Mode::Confirm {
                action, targets, ..
            } => {
                let action = *action;
                let ns: Vec<u64> = targets.iter().map(|(n, _)| *n).collect();
                match (action, key.code) {
                    (_, KeyCode::Esc | KeyCode::Char('n' | 'q')) => self.mode = Mode::Normal,
                    (Action::Merge, KeyCode::Char('m' | 'y') | KeyCode::Enter) => {
                        self.do_merge(ns, MergeMethod::Merge)
                    }
                    (Action::Merge, KeyCode::Char('s')) => self.do_merge(ns, MergeMethod::Squash),
                    (Action::Merge, KeyCode::Char('r'))
                        if self
                            .repo
                            .kind
                            .merge_methods()
                            .contains(&MergeMethod::Rebase) =>
                    {
                        self.do_merge(ns, MergeMethod::Rebase)
                    }
                    (Action::Rebase, KeyCode::Char('u' | 'y') | KeyCode::Enter) => {
                        self.do_rebase(ns)
                    }
                    _ => {}
                }
            }
            Mode::Normal => self.on_normal_key(key),
        }
    }

    fn on_normal_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q') => self.request_plain_quit(),
            KeyCode::Esc if !self.marks().is_empty() => self.marks().clear(),
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.clamp_all();
            }
            KeyCode::Esc => self.request_plain_quit(),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Tab | KeyCode::Char('l') | KeyCode::Right => self.switch_tab(self.tab.next()),
            KeyCode::BackTab | KeyCode::Char('h') | KeyCode::Left => {
                self.switch_tab(self.tab.prev())
            }
            KeyCode::Char('1') => self.switch_tab(Tab::Prs),
            KeyCode::Char('2') => self.switch_tab(Tab::Issues),
            KeyCode::Char('3') => self.switch_tab(Tab::Runs),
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
            KeyCode::Char('R') => self.refresh_all(),
            KeyCode::Char('o') => self.open_selected(),
            KeyCode::Char('m') => self.request(Action::Merge),
            KeyCode::Char('u') => self.request(Action::Rebase),
            KeyCode::Char(' ') => self.toggle_mark(),
            KeyCode::Char('a') => self.toggle_mark_all(),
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
    use crate::forge::{Author, RunStatus};
    use anyhow::bail;

    /// A code host where nothing works.
    struct Offline;

    impl Forge for Offline {
        fn list_prs(&self, _: &str) -> Result<Vec<PullRequest>> {
            bail!("offline")
        }
        fn list_issues(&self, _: &str) -> Result<Vec<Issue>> {
            bail!("offline")
        }
        fn list_runs(&self, _: &str) -> Result<Vec<Run>> {
            bail!("offline")
        }
        fn merge_pr(&self, _: u64, _: MergeMethod) -> Result<()> {
            bail!("offline")
        }
        fn rebase_pr(&self, _: u64) -> Result<()> {
            bail!("offline")
        }
    }

    pub fn empty_app(kind: Kind) -> App {
        let repo = Repo {
            kind,
            host: "example.com".into(),
            path: "o/r".into(),
        };
        App::idle(repo, Arc::new(Offline))
    }

    pub fn pr(number: u64, title: &str) -> PullRequest {
        PullRequest {
            number,
            title: title.into(),
            author: Some(Author {
                login: "alice".into(),
            }),
            state: "OPEN".into(),
            is_draft: false,
            head_ref_name: "feature".into(),
            base_ref_name: "main".into(),
            is_cross_repository: false,
            updated_at: "2026-01-01T00:00:00Z".into(),
            review_decision: None,
            checks: Checks::None,
            mergeable: None,
            url: format!("https://github.com/o/r/pull/{number}"),
            labels: vec![Label {
                name: "Enhancement".into(),
                color: "a2eeef".into(),
            }],
            additions: 10,
            deletions: 2,
            body: "Some **body** text".into(),
        }
    }

    pub fn draft(number: u64, title: &str) -> PullRequest {
        PullRequest {
            is_draft: true,
            ..pr(number, title)
        }
    }

    pub fn merged(number: u64, title: &str) -> PullRequest {
        PullRequest {
            state: "MERGED".into(),
            ..pr(number, title)
        }
    }

    pub fn issue(number: u64, title: &str) -> Issue {
        Issue {
            number,
            title: title.into(),
            author: Some(Author {
                login: "bob".into(),
            }),
            state: "OPEN".into(),
            updated_at: "2026-01-01T00:00:00Z".into(),
            url: format!("https://github.com/o/r/issues/{number}"),
            labels: vec![Label {
                name: "bug".into(),
                color: "d73a4a".into(),
            }],
            assignees: vec![],
            comment_count: 0,
            body: String::new(),
        }
    }

    pub fn run(id: u64, title: &str, status: RunStatus) -> Run {
        Run {
            id,
            number: id.saturating_sub(1000),
            workflow: "CI".into(),
            title: title.into(),
            branch: "main".into(),
            event: "push".into(),
            status,
            actor: Some(Author {
                login: "dave".into(),
            }),
            url: format!("https://github.com/o/r/actions/runs/{id}"),
            created_at: "2026-01-01T00:00:00Z".into(),
            started_at: Some("2026-01-01T00:00:05Z".into()),
            duration: None,
        }
    }

    /// An app with three PRs, two issues and two CI runs loaded, nothing in
    /// flight.
    pub fn app() -> App {
        app_on(Kind::GitHub)
    }

    pub fn app_on(kind: Kind) -> App {
        let mut app = empty_app(kind);
        let mut carols = pr(102, "Fix gadgets");
        carols.author = Some(Author {
            login: "carol".into(),
        });
        app.handle_msg(Msg::Prs(
            0,
            Ok(vec![
                pr(101, "Add widgets"),
                carols,
                draft(103, "Draft thing"),
            ]),
        ));
        app.handle_msg(Msg::Issues(
            0,
            Ok(vec![issue(201, "Crash on start"), issue(202, "Typo")]),
        ));
        let mut release = run(3002, "Release v1", RunStatus::Failed);
        release.workflow = "Publish".into();
        release.branch = "v1".into();
        app.handle_msg(Msg::Runs(
            0,
            Ok(vec![
                run(3001, "Nightly build", RunStatus::Success),
                release,
            ]),
        ));
        app
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::forge::RunStatus;
    use anyhow::anyhow;
    use ratatui::crossterm::event::{KeyEventKind, KeyEventState};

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
        app.merging.start(&[101]);
        app.handle_msg(Msg::Merged(
            101,
            MergeMethod::Squash,
            Err(anyhow!("conflict")),
        ));
        assert!(app.merging.prs.is_empty());
        let st = app.status.unwrap();
        assert!(st.error);
        assert_eq!(st.text, "Merge of #101 failed: conflict");
    }

    #[test]
    fn batch_reports_once_everything_is_done() {
        let mut app = app();
        app.merging.start(&[101, 102, 103]);
        app.handle_msg(Msg::Merged(101, MergeMethod::Squash, Ok(())));
        assert_eq!(app.merging.prs, vec![102, 103]);
        assert!(app.status.is_none(), "no report while some are in flight");
        app.handle_msg(Msg::Merged(102, MergeMethod::Squash, Err(anyhow!("nope"))));
        app.handle_msg(Msg::Merged(103, MergeMethod::Squash, Ok(())));
        let st = app.status.take().unwrap();
        assert!(st.error);
        assert_eq!(
            st.text,
            "Squash-merged #101 #103; Merge failed for #102 (nope)"
        );

        // a new batch starts with a clean tally
        app.rebasing.start(&[101, 102]);
        app.handle_msg(Msg::Rebased(101, Ok(())));
        app.handle_msg(Msg::Rebased(102, Ok(())));
        let st = app.status.take().unwrap();
        assert!(!st.error);
        assert_eq!(st.text, "Rebased 2 PRs: #101 #102");

        app.rebasing.start(&[101]);
        app.handle_msg(Msg::Rebased(101, Ok(())));
        assert_eq!(app.status.take().unwrap().text, "Rebased PR #101");

        app.rebasing.start(&[101, 102]);
        app.handle_msg(Msg::Rebased(101, Err(anyhow!("a"))));
        app.handle_msg(Msg::Rebased(102, Err(anyhow!("b"))));
        assert_eq!(
            app.status.take().unwrap().text,
            "Rebase failed for #101 (a), #102 (b)"
        );
    }

    fn marked(app: &App) -> Vec<u64> {
        match app.tab {
            Tab::Prs => app.marked_prs.iter().copied().collect(),
            Tab::Issues => app.marked_issues.iter().copied().collect(),
            Tab::Runs => app.marked_runs.iter().copied().collect(),
        }
    }

    #[test]
    fn marking_rows() {
        let mut app = app();
        press(&mut app, " ");
        assert_eq!(marked(&app), vec![101]);
        assert_eq!(selected_pr(&app), 102, "space moves down");
        press(&mut app, "j ");
        assert_eq!(marked(&app), vec![101, 103]);
        press(&mut app, "k ");
        assert_eq!(marked(&app), vec![101, 102, 103]);
        press(&mut app, "k ");
        assert_eq!(marked(&app), vec![101, 103], "space toggles");

        // marks are per tab
        press(&mut app, "2");
        assert!(marked(&app).is_empty());
        press(&mut app, "a");
        assert_eq!(marked(&app), vec![201, 202]);
        press(&mut app, "a");
        assert!(marked(&app).is_empty(), "a again unmarks all");

        // a only touches visible rows
        press(&mut app, "1");
        app.filter = "gadg".into();
        press(&mut app, "a");
        assert_eq!(marked(&app), vec![101, 102, 103]);
        press(&mut app, "a");
        assert_eq!(marked(&app), vec![101, 103]);

        // esc clears marks before the filter, and doesn't quit
        app.on_key(key(KeyCode::Esc));
        assert!(marked(&app).is_empty());
        assert_eq!(app.filter, "gadg");
        assert!(!app.quit);
    }

    #[test]
    fn marks_are_pruned_when_rows_go_away() {
        let mut app = app();
        app.marked_prs.extend([101, 103]);
        app.marked_issues.extend([201]);
        app.handle_msg(Msg::Prs(0, Ok(vec![pr(103, "still here")])));
        app.handle_msg(Msg::Issues(0, Ok(vec![])));
        assert_eq!(
            app.marked_prs.iter().copied().collect::<Vec<_>>(),
            vec![103]
        );
        assert!(app.marked_issues.is_empty());
    }

    #[test]
    fn actions_target_marked_rows_or_the_selection() {
        let mut app = app();
        let numbers = |app: &App| {
            app.pr_targets()
                .iter()
                .map(|p| p.number)
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(&app), vec![101]);
        app.marked_prs.extend([103, 102]);
        assert_eq!(numbers(&app), vec![102, 103], "in list order");
        // marked rows hidden by the filter still count
        app.filter = "draft".into();
        assert_eq!(numbers(&app), vec![102, 103]);

        app.marked_issues.insert(202);
        assert_eq!(
            app.issue_targets()
                .iter()
                .map(|i| i.number)
                .collect::<Vec<_>>(),
            vec![202]
        );
    }

    fn confirm(app: &App) -> (Action, Vec<u64>, Vec<String>) {
        match &app.mode {
            Mode::Confirm {
                action,
                targets,
                warnings,
            } => (
                *action,
                targets.iter().map(|(n, _)| *n).collect(),
                warnings.clone(),
            ),
            _ => panic!("expected a confirmation"),
        }
    }

    #[test]
    fn bulk_merge_warns_per_pr_and_skips_ineligible() {
        let mut app = app();
        app.handle_msg(Msg::Prs(
            0,
            Ok(vec![
                pr(1, "ok"),
                draft(2, "draft"),
                merged(3, "old"),
                pr(4, "busy"),
            ]),
        ));
        app.rebasing.start(&[4]);
        press(&mut app, "am");
        let (action, targets, warnings) = confirm(&app);
        assert_eq!(action, Action::Merge);
        assert_eq!(targets, vec![1, 2]);
        assert_eq!(
            warnings,
            vec![
                "#2 is a draft.",
                "Skipping #3 is merged.",
                "Skipping #4 is being rebased."
            ]
        );

        // confirming merges them all, sequentially, and clears the marks
        app.on_key(key(KeyCode::Char('s')));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.merging.prs, vec![1, 2]);
        assert!(app.marked_prs.is_empty());
    }

    #[test]
    fn bulk_action_with_nothing_eligible_is_refused() {
        let mut app = app();
        app.merging.start(&[101, 102]);
        app.marked_prs.extend([101, 102]);
        press(&mut app, "u");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.status.unwrap().text,
            "None of the selected PRs can be changed: #101 is already being merged, #102 is already being merged"
        );
    }

    #[test]
    fn rebase_confirmation_flow() {
        let mut app = app();
        press(&mut app, "u");
        let (action, targets, warnings) = confirm(&app);
        assert_eq!(action, Action::Rebase);
        assert_eq!(targets, vec![101]);
        assert!(warnings.is_empty());
        // merge keys don't apply to a rebase
        press(&mut app, "ms");
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        app.on_key(key(KeyCode::Esc));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.rebasing.prs.is_empty());

        press(&mut app, "2u");
        assert_eq!(
            app.status.take().unwrap().text,
            "Rebasing only applies to pull requests"
        );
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
        let mut app = empty_app(Kind::GitHub);
        press(&mut app, "j");
        assert_eq!(app.pr_table.selected(), None);
        press(&mut app, "G");
        assert_eq!(app.pr_table.selected(), None);
    }

    #[test]
    fn ci_tab() {
        let mut app = app();
        press(&mut app, "3");
        assert_eq!(app.tab, Tab::Runs);
        assert_eq!(app.selected_run().unwrap().id, 3001);

        // filtered by workflow, branch and run number as well
        for (f, want) in [("publish", 3002), ("v1", 3002), ("#2001", 3001)] {
            app.filter = f.into();
            assert_eq!(
                app.visible_runs().iter().map(|r| r.id).collect::<Vec<_>>(),
                [want],
                "{f}"
            );
        }
        app.filter.clear();

        // marked by id
        press(&mut app, " ");
        assert_eq!(app.marked_runs.iter().copied().collect::<Vec<_>>(), [3001]);
        assert_eq!(app.run_targets().len(), 1);

        // PR actions don't apply
        press(&mut app, "m");
        assert_eq!(
            app.status.take().unwrap().text,
            "Merging only applies to pull requests"
        );

        press(&mut app, "s");
        assert_eq!(RUN_STATES[app.run_state], "running");
        assert!(app.loading_runs && app.runs.is_empty());

        app.handle_msg(Msg::Runs(app.run_gen, Err(anyhow!("nope"))));
        assert_eq!(
            app.status.take().unwrap().text,
            "Failed to load workflow runs: nope"
        );
        let mut app = app_on(Kind::GitLab);
        app.handle_msg(Msg::Runs(0, Err(anyhow!("nope"))));
        assert_eq!(app.status.unwrap().text, "Failed to load pipelines: nope");
    }

    #[test]
    fn ci_tab_refreshes_while_something_is_running() {
        let mut app = app();
        let long_ago = || Some(Instant::now() - RUN_REFRESH);
        app.runs_loaded_at = long_ago();
        app.on_tick();
        assert!(!app.loading_runs, "not while on another tab");
        press(&mut app, "3");
        app.on_tick();
        assert!(!app.loading_runs, "nothing on it is still going");

        app.runs[0].status = RunStatus::Running;
        app.runs_loaded_at = long_ago();
        app.on_tick();
        assert!(!app.loading_runs, "it's from a year ago, so probably stuck");

        app.runs[0].created_at = Utc::now().to_rfc3339();
        app.runs_loaded_at = Some(Instant::now());
        app.on_tick();
        assert!(!app.loading_runs, "not yet");
        app.runs_loaded_at = long_ago();
        app.on_tick();
        assert!(app.loading_runs);
        let generation = app.run_gen;
        app.on_tick();
        assert_eq!(app.run_gen, generation, "one request at a time");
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

        // the arrows go round in both directions
        let mut seen = vec![];
        for _ in 0..3 {
            app.on_key(key(KeyCode::Right));
            seen.push(app.tab);
        }
        assert_eq!(seen, [Tab::Issues, Tab::Runs, Tab::Prs]);
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.tab, Tab::Runs);
        press(&mut app, "h");
        assert_eq!(app.tab, Tab::Issues);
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
        app.handle_msg(Msg::Prs(0, Ok(vec![pr(1, "only")])));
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
            Mode::Confirm {
                action,
                targets,
                warnings,
            } => {
                assert_eq!(*action, Action::Merge);
                assert_eq!(*targets, vec![(101, "Add widgets".to_string())]);
                assert!(warnings.is_empty());
            }
            _ => panic!("expected merge confirmation"),
        }
        // unrelated keys keep the dialog open
        press(&mut app, "xu");
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        app.mode = Mode::Normal;
        for k in [
            key(KeyCode::Esc),
            key(KeyCode::Char('n')),
            key(KeyCode::Char('q')),
        ] {
            press(&mut app, "m");
            assert!(matches!(app.mode, Mode::Confirm { .. }));
            app.on_key(k);
            assert!(matches!(app.mode, Mode::Normal), "{k:?}");
            assert!(!app.quit);
        }
        assert!(app.merging.prs.is_empty());
    }

    fn merge_warning(app: &mut App) -> Option<String> {
        app.on_key(key(KeyCode::Char('m')));
        let w = match &app.mode {
            Mode::Confirm { warnings, .. } => warnings.first().cloned(),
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

        let mut conflicting = pr(1, "c");
        conflicting.mergeable = Some("CONFLICTING".into());
        let mut failing = pr(2, "f");
        failing.checks = Checks::Failing;
        app.handle_msg(Msg::Prs(0, Ok(vec![conflicting, failing])));
        press(&mut app, "g");
        assert_eq!(
            merge_warning(&mut app).as_deref(),
            Some("This PR has merge conflicts.")
        );
        press(&mut app, "j");
        assert_eq!(
            merge_warning(&mut app).as_deref(),
            Some("This PR has failing checks.")
        );
    }

    #[test]
    fn merge_refusals() {
        let mut app = app();
        app.merging.start(&[101]);
        press(&mut app, "m");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.status.take().unwrap().text,
            "PR #101 is already being merged"
        );

        app.handle_msg(Msg::Prs(0, Ok(vec![merged(5, "old")])));
        press(&mut app, "m");
        assert_eq!(app.status.take().unwrap().text, "PR #5 is merged");

        press(&mut app, "2m");
        assert_eq!(
            app.status.take().unwrap().text,
            "Merging only applies to pull requests"
        );

        // nothing selected: nothing happens
        let mut empty = empty_app(Kind::GitHub);
        press(&mut empty, "m");
        assert!(matches!(empty.mode, Mode::Normal));
        assert!(empty.status.is_none());
    }

    #[test]
    fn checkout() {
        let mut app = app();
        press(&mut app, "jb");
        assert_eq!(app.checkout.map(|p| p.number), Some(102));
        assert!(app.quit);

        let mut app = super::fixtures::app();
        press(&mut app, "2b");
        assert!(app.checkout.is_none());
        assert!(!app.quit);
        assert_eq!(
            app.status.unwrap().text,
            "Checkout only applies to pull requests"
        );
    }

    #[test]
    fn quitting_waits_for_work_in_flight() {
        let mut app = app();
        app.merging.start(&[101]);
        app.rebasing.start(&[103]);
        press(&mut app, "jb");
        assert!(!app.quit);
        assert_eq!(
            app.status.as_ref().unwrap().text,
            "Will quit when done merging (again to quit now)"
        );
        app.handle_msg(Msg::Merged(101, MergeMethod::Merge, Ok(())));
        assert!(!app.quit, "still rebasing");
        app.handle_msg(Msg::Rebased(103, Ok(())));
        assert!(app.quit);
        assert_eq!(app.checkout.map(|p| p.number), Some(102));

        // a failure keeps the app open to show it
        let mut app = super::fixtures::app();
        app.merging.start(&[101]);
        press(&mut app, "q");
        app.handle_msg(Msg::Merged(101, MergeMethod::Merge, Err(anyhow!("no"))));
        assert!(!app.quit);
        assert!(app.status.as_ref().unwrap().error);
        press(&mut app, "q");
        assert!(app.quit);

        // asking twice doesn't wait
        let mut app = super::fixtures::app();
        app.merging.start(&[101]);
        app.on_key(ctrl('c'));
        assert!(!app.quit);
        app.on_key(ctrl('c'));
        assert!(app.quit);
    }

    #[test]
    fn gitlab_wording() {
        let mut app = app_on(Kind::GitLab);
        let text = |app: &mut App| app.status.take().unwrap().text;
        app.handle_msg(Msg::Prs(0, Err(anyhow!("x"))));
        assert_eq!(text(&mut app), "Failed to load MRs: x");
        press(&mut app, "2m");
        assert_eq!(text(&mut app), "Merging only applies to merge requests");
        press(&mut app, "1");

        app.filter = "!102".into();
        assert_eq!(app.visible_prs().len(), 1);
        app.filter.clear();

        app.rebasing.start(&[101]);
        press(&mut app, "m");
        assert_eq!(text(&mut app), "MR !101 is being rebased");
        app.handle_msg(Msg::Rebased(101, Ok(())));
        assert_eq!(text(&mut app), "Rebased MR !101");

        // rebase-merging isn't something GitLab lets you choose
        press(&mut app, "mr");
        assert!(matches!(app.mode, Mode::Confirm { .. }));
        press(&mut app, "s");
        assert_eq!(app.merging.prs, vec![101]);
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
