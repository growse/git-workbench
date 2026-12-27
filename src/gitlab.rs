//! GitLab, via the gitlab crate. Lists come from GraphQL because the REST
//! API leaves pipelines, approvals and diff sizes out of its lists.

use crate::auth::Token;
use crate::forge::{
    Author, Checks, Forge, Issue, Label, MergeMethod, PullRequest, Repo, Run, RunStatus, paginate,
};
use ::gitlab::api::projects::merge_requests::{
    MergeMergeRequest, MergeRequest, RebaseMergeRequest,
};
use ::gitlab::api::{Query, ignore};
use ::gitlab::{Gitlab, GitlabBuilder};
use anyhow::{Context, Result, anyhow, bail};
use graphql_client::{GraphQLQuery, QueryBody};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub struct GitLab {
    /// Finds the current token. Logins made with glab in a browser only last a
    /// couple of hours, so it may change while we're running.
    token: Box<dyn Fn() -> Option<Token> + Send + Sync>,
    /// Connecting checks the token with a request, so it's put off until a
    /// background thread first needs it.
    session: Mutex<Option<Arc<Session>>>,
    host: String,
    path: String,
    poll: Duration,
    /// Use http. Only for tests.
    insecure: bool,
}

struct Session {
    api: Gitlab,
    /// The token in use, if any.
    secret: Option<String>,
}

// Mergeability and pipelines don't matter much once an MR is closed.
const MRS: &str =
    "query items($path: ID!, $after: String, $state: MergeRequestState, $open: Boolean!) {
  project(fullPath: $path) {
    items: mergeRequests(first: 100, after: $after, state: $state, sort: CREATED_DESC) {
      nodes {
        iid title state draft sourceBranch targetBranch updatedAt webUrl description
        author { username }
        labels(first: 20) { nodes { title color } }
        diffStatsSummary { additions deletions }
        sourceProject { fullPath }
        approved @include(if: $open)
        approvedBy(first: 1) @include(if: $open) { nodes { username } }
        conflicts @include(if: $open)
        detailedMergeStatus @include(if: $open)
        headPipeline @include(if: $open) { status }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

const PIPELINES: &str = "query items($path: ID!, $after: String, $status: PipelineStatusEnum) {
  project(fullPath: $path) {
    items: pipelines(first: 100, after: $after, status: $status) {
      nodes {
        id iid name status ref source createdAt startedAt duration path
        user { username }
        commit { title }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

const ISSUES: &str = "query items($path: ID!, $after: String, $state: IssuableState) {
  project(fullPath: $path) {
    items: issues(first: 100, after: $after, state: $state, sort: CREATED_DESC) {
      nodes {
        iid title state updatedAt webUrl description userNotesCount
        author { username }
        labels(first: 20) { nodes { title color } }
        assignees(first: 10) { nodes { username } }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

/// The crate expects a type per query, generated from GitLab's (huge) schema.
/// This lets us send any query and pick the response apart ourselves.
struct AnyQuery;

impl GraphQLQuery for AnyQuery {
    type Variables = Value;
    type ResponseData = Value;
    fn build_query(_: Self::Variables) -> QueryBody<Self::Variables> {
        unreachable!("queries are built by GitLab::list")
    }
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page<T> {
    nodes: Vec<T>,
    page_info: PageInfo,
}

#[derive(Deserialize)]
struct User {
    username: String,
}

#[derive(Deserialize)]
struct LabelNode {
    title: String,
    color: String,
}

#[derive(Deserialize)]
struct DiffStats {
    additions: u64,
    deletions: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Project {
    full_path: String,
}

#[derive(Deserialize)]
struct Pipeline {
    status: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MrNode {
    iid: String,
    title: String,
    state: String,
    draft: bool,
    source_branch: String,
    target_branch: String,
    updated_at: String,
    web_url: Option<String>,
    description: Option<String>,
    author: Option<User>,
    labels: Option<Nodes<LabelNode>>,
    diff_stats_summary: Option<DiffStats>,
    source_project: Option<Project>,
    approved: Option<bool>,
    approved_by: Option<Nodes<User>>,
    conflicts: Option<bool>,
    detailed_merge_status: Option<String>,
    head_pipeline: Option<Pipeline>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    iid: String,
    title: String,
    state: String,
    updated_at: String,
    web_url: String,
    description: Option<String>,
    user_notes_count: u64,
    author: Option<User>,
    labels: Option<Nodes<LabelNode>>,
    assignees: Option<Nodes<User>>,
}

/// The parts of an MR from the REST API that say whether GitLab is busy with it.
#[derive(Deserialize)]
struct MrStatus {
    #[serde(default)]
    detailed_merge_status: String,
    #[serde(default)]
    rebase_in_progress: bool,
    merge_error: Option<String>,
}

impl MrStatus {
    /// GitLab works out mergeability in the background, and refuses to merge
    /// until that's done (e.g. just after something else was merged).
    fn checking(&self) -> bool {
        matches!(
            self.detailed_merge_status.as_str(),
            "unchecked" | "checking" | "preparing" | "approvals_syncing"
        )
    }
}

fn author(u: User) -> Author {
    Author { login: u.username }
}

fn labels(l: Option<Nodes<LabelNode>>) -> Vec<Label> {
    l.into_iter()
        .flat_map(|l| l.nodes)
        .map(|l| Label {
            name: l.title,
            color: l.color,
        })
        .collect()
}

/// Translate a state to GitHub's name for it.
fn state(s: &str) -> String {
    match s {
        // locked: in the middle of being merged
        "opened" | "locked" => "OPEN",
        "merged" => "MERGED",
        _ => "CLOSED",
    }
    .into()
}

fn checks(pipeline: Option<&str>) -> Checks {
    match pipeline {
        None => Checks::None,
        Some("SUCCESS" | "SKIPPED") => Checks::Passing,
        Some("FAILED" | "CANCELED" | "CANCELING") => Checks::Failing,
        Some(_) => Checks::Pending,
    }
}

fn pull_request(n: MrNode, path: &str) -> Result<PullRequest> {
    let status = n.detailed_merge_status.as_deref();
    let anyone_approved = n.approved_by.is_some_and(|a| !a.nodes.is_empty());
    let review = match status {
        Some("REQUESTED_CHANGES") => Some("CHANGES_REQUESTED"),
        Some("NOT_APPROVED") => Some("REVIEW_REQUIRED"),
        // The status only gives one of the reasons an MR can't be merged, so it
        // may not mention that more approvals are needed. On the other hand,
        // `approved` is also true if none were needed in the first place.
        _ if anyone_approved && n.approved == Some(true) => Some("APPROVED"),
        _ if anyone_approved => Some("REVIEW_REQUIRED"),
        _ => None,
    };
    let mergeable = match (n.conflicts, status) {
        (Some(true), _) => Some("CONFLICTING"),
        (Some(false), Some("UNCHECKED" | "CHECKING" | "PREPARING")) => None,
        (Some(false), _) => Some("MERGEABLE"),
        (None, _) => None,
    };
    Ok(PullRequest {
        number: n.iid.parse().context("bad merge request number")?,
        title: n.title,
        author: n.author.map(author),
        state: state(&n.state),
        is_draft: n.draft,
        head_ref_name: n.source_branch,
        base_ref_name: n.target_branch,
        // no source project: the fork was deleted, or we can't see it
        is_cross_repository: n
            .source_project
            .is_none_or(|p| !p.full_path.eq_ignore_ascii_case(path)),
        updated_at: n.updated_at,
        review_decision: review.map(Into::into),
        checks: checks(n.head_pipeline.as_ref().map(|p| p.status.as_str())),
        mergeable: mergeable.map(Into::into),
        url: n.web_url.unwrap_or_default(),
        labels: labels(n.labels),
        additions: n.diff_stats_summary.as_ref().map_or(0, |d| d.additions),
        deletions: n.diff_stats_summary.as_ref().map_or(0, |d| d.deletions),
        body: n.description.unwrap_or_default(),
    })
}

fn issue(n: IssueNode) -> Result<Issue> {
    Ok(Issue {
        number: n.iid.parse().context("bad issue number")?,
        title: n.title,
        author: n.author.map(author),
        state: state(&n.state),
        updated_at: n.updated_at,
        url: n.web_url,
        labels: labels(n.labels),
        assignees: n
            .assignees
            .into_iter()
            .flat_map(|a| a.nodes)
            .map(author)
            .collect(),
        comment_count: n.user_notes_count,
        body: n.description.unwrap_or_default(),
    })
}

impl GitLab {
    /// Without a token, public projects can still be read.
    pub fn new(repo: &Repo, token: impl Fn() -> Option<Token> + Send + Sync + 'static) -> Self {
        GitLab {
            token: Box::new(token),
            session: Mutex::new(None),
            host: repo.host.clone(),
            path: repo.path.clone(),
            poll: Duration::from_secs(1),
            insecure: false,
        }
    }

    fn connect(&self, token: Option<Token>) -> Result<Arc<Session>> {
        let mut builder = match &token {
            Some(t) => GitlabBuilder::new(&self.host, &t.secret),
            None => GitlabBuilder::new_unauthenticated(&self.host),
        };
        if token.as_ref().is_some_and(|t| t.oauth) {
            builder.oauth2_token();
        }
        if self.insecure {
            builder.insecure();
        }
        let api = builder.user_agent("git-workbench").build().map_err(|e| {
            let e = e.to_string();
            let hint = if e.contains("401") {
                " (check GITLAB_TOKEN, or refresh the login with `glab auth status`)"
            } else {
                ""
            };
            anyhow!("could not connect to {}: {e}{hint}", self.host)
        })?;
        Ok(Arc::new(Session {
            api,
            secret: token.map(|t| t.secret),
        }))
    }

    fn session(&self) -> Result<Arc<Session>> {
        let mut current = self.session.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(s) = &*current {
            return Ok(s.clone());
        }
        let s = self.connect((self.token)())?;
        Ok(current.insert(s).clone())
    }

    /// After something failed, find out if that's because of the token. Returns
    /// a new session if there's a new token, or an error if there's no working one.
    fn renew(&self, old: &Session) -> Result<Option<Arc<Session>>> {
        let mut current = self.session.lock().unwrap_or_else(|e| e.into_inner());
        // Another thread may have beaten us to it.
        if let Some(s) = &*current
            && s.secret != old.secret
        {
            return Ok(Some(s.clone()));
        }
        let token = (self.token)();
        if token.is_none() && old.secret.is_none() {
            return Ok(None);
        }
        *current = None;
        let s = current.insert(self.connect(token)?).clone();
        Ok((s.secret != old.secret).then_some(s))
    }

    /// Make a request that only reads, trying again if the token was renewed.
    fn read<T>(&self, request: impl Fn(&Session) -> Result<T>) -> Result<T> {
        let session = self.session()?;
        request(&session).or_else(|e| match self.renew(&session)? {
            Some(renewed) => request(&renewed),
            None => Err(e),
        })
    }

    /// Merging and rebasing always need a token, so say so up front.
    fn require_login(&self) -> Result<()> {
        let session = self.session()?;
        if session.secret.is_none() && self.renew(&session)?.is_none() {
            bail!("not logged in to {} ({})", self.host, self.login_hint());
        }
        Ok(())
    }

    fn login_hint(&self) -> String {
        if self.host == "gitlab.com" {
            "log in with `glab auth login`, or set GITLAB_TOKEN".into()
        } else {
            "log in with `glab auth login`, or set GITLAB_HOST and GITLAB_TOKEN".into()
        }
    }

    fn list<N: DeserializeOwned, T>(
        &self,
        query: &'static str,
        mut variables: Value,
        convert: impl Fn(N) -> Result<T>,
    ) -> Result<Vec<T>> {
        variables["path"] = json!(self.path);
        self.read(|session| {
            paginate(|after| {
                let mut variables = variables.clone();
                variables["after"] = json!(after);
                let data = session.api.graphql::<AnyQuery>(&QueryBody {
                    variables,
                    query,
                    // Always sent, so it has to match the name in the query.
                    operation_name: "items",
                })?;
                if data["project"].is_null() {
                    let hint = if session.secret.is_some() {
                        String::new()
                    } else {
                        format!("; if it's private, {}", self.login_hint())
                    };
                    bail!("{} not found on {}{hint}", self.path, self.host);
                }
                let page: Page<N> = serde_json::from_value(data["project"]["items"].clone())
                    .context("unexpected response from GitLab")?;
                let next = page
                    .page_info
                    .end_cursor
                    .filter(|_| page.page_info.has_next_page);
                let items = page
                    .nodes
                    .into_iter()
                    .map(&convert)
                    .collect::<Result<_>>()?;
                Ok((items, next))
            })
        })
    }

    /// Poll an MR until GitLab is no longer `busy` with it.
    fn wait(
        &self,
        number: u64,
        timeout: Duration,
        busy: impl Fn(&MrStatus) -> bool,
    ) -> Result<MrStatus> {
        let endpoint = MergeRequest::builder()
            .project(self.path.as_str())
            .merge_request(number)
            .include_rebase_in_progress(true)
            .build()?;
        let start = Instant::now();
        loop {
            let status: MrStatus = self.read(|s| Ok(endpoint.query(&s.api)?))?;
            if !busy(&status) || start.elapsed() >= timeout {
                return Ok(status);
            }
            sleep(self.poll);
        }
    }
}

#[derive(Deserialize)]
struct CommitTitle {
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PipelineNode {
    id: String,
    iid: String,
    name: Option<String>,
    status: String,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    source: Option<String>,
    created_at: String,
    started_at: Option<String>,
    duration: Option<u64>,
    path: Option<String>,
    user: Option<User>,
    commit: Option<CommitTitle>,
}

fn pipeline_status(s: &str) -> RunStatus {
    match s {
        "SUCCESS" => RunStatus::Success,
        "FAILED" => RunStatus::Failed,
        "CANCELED" => RunStatus::Cancelled,
        "SKIPPED" => RunStatus::Skipped,
        "MANUAL" => RunStatus::Waiting,
        "RUNNING" | "CANCELING" => RunStatus::Running,
        // CREATED, PENDING, PREPARING, SCHEDULED, WAITING_FOR_RESOURCE, …
        _ => RunStatus::Queued,
    }
}

/// Turn a pipeline's ref into something short: MR pipelines run on
/// `refs/merge-requests/12/head` (or `/merge`), which is better put as `!12`.
fn short_ref(r: &str) -> String {
    if let Some(rest) = r.strip_prefix("refs/merge-requests/")
        && let Some((n, _)) = rest.split_once('/')
    {
        return format!("!{n}");
    }
    r.strip_prefix("refs/heads/").unwrap_or(r).to_string()
}

impl GitLab {
    fn run(&self, n: PipelineNode) -> Result<Run> {
        let id = n.id.rsplit('/').next().unwrap_or_default();
        Ok(Run {
            id: id.parse().context("bad pipeline id")?,
            number: n.iid.parse().context("bad pipeline number")?,
            workflow: String::new(),
            // A pipeline only has a name if its config gives it one.
            title: n
                .name
                .filter(|s| !s.is_empty())
                .or(n.commit.and_then(|c| c.title))
                .unwrap_or_default(),
            branch: n.git_ref.as_deref().map(short_ref).unwrap_or_default(),
            event: n.source.unwrap_or_default(),
            status: pipeline_status(&n.status),
            actor: n.user.map(author),
            url: n
                .path
                .map(|p| format!("https://{}{p}", self.host))
                .unwrap_or_default(),
            created_at: n.created_at,
            started_at: n.started_at,
            duration: n.duration,
        })
    }
}

impl Forge for GitLab {
    fn list_runs(&self, state: &str) -> Result<Vec<Run>> {
        let statuses: &[Option<&str>] = match state {
            "failed" => &[Some("FAILED")],
            "success" => &[Some("SUCCESS")],
            // Everything that hasn't finished yet.
            "running" => &[
                Some("RUNNING"),
                Some("PENDING"),
                Some("CREATED"),
                Some("MANUAL"),
            ],
            _ => &[None],
        };
        let mut runs = vec![];
        for s in statuses {
            runs.extend(self.list(PIPELINES, json!({"status": s}), |n| self.run(n))?);
        }
        // Newest first; ids only go up.
        runs.sort_by_key(|r| std::cmp::Reverse(r.id));
        runs.truncate(crate::forge::LIMIT);
        Ok(runs)
    }

    fn list_prs(&self, state: &str) -> Result<Vec<PullRequest>> {
        let gitlab_state = if state == "open" { "opened" } else { state };
        self.list(
            MRS,
            json!({"state": gitlab_state, "open": state == "open"}),
            |n| pull_request(n, &self.path),
        )
    }

    fn list_issues(&self, state: &str) -> Result<Vec<Issue>> {
        let state = if state == "open" { "opened" } else { state };
        self.list(ISSUES, json!({"state": state}), issue)
    }

    fn merge_pr(&self, number: u64, method: MergeMethod) -> Result<()> {
        self.require_login()?;
        let mut req = MergeMergeRequest::builder();
        req.project(self.path.as_str()).merge_request(number);
        match method {
            // Leaves squashing up to the MR's and project's settings.
            MergeMethod::Merge => {}
            MergeMethod::Squash => {
                req.squash(true);
            }
            MergeMethod::Rebase => bail!("GitLab can't rebase as part of merging"),
        }
        let req = req.build()?;
        // If it's still checking after this, let the merge report the problem.
        self.wait(number, Duration::from_secs(30), MrStatus::checking)?;
        ignore(req).query(&self.session()?.api)?;
        Ok(())
    }

    fn rebase_pr(&self, number: u64) -> Result<()> {
        self.require_login()?;
        let req = RebaseMergeRequest::builder()
            .project(self.path.as_str())
            .merge_request(number)
            .build()?;
        // Reading something first makes sure that the token still works.
        self.wait(number, Duration::ZERO, |_| false)?;
        ignore(req).query(&self.session()?.api)?;
        // That only started it; find out how it went.
        let status = self.wait(number, Duration::from_secs(120), |s| s.rebase_in_progress)?;
        if status.rebase_in_progress {
            bail!("GitLab is still rebasing it");
        }
        match status.merge_error.filter(|e| !e.is_empty()) {
            Some(e) => bail!("{e}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::{Kind, author_login};
    use crate::mock::Server;

    fn connect(server: &Server, token: Option<(&str, bool)>) -> GitLab {
        let repo = Repo {
            kind: Kind::GitLab,
            host: server.url.trim_start_matches("http://").into(),
            path: "g/s/r".into(),
        };
        let token = token.map(|(secret, oauth)| (secret.to_string(), oauth));
        let mut gl = GitLab::new(&repo, move || {
            let (secret, oauth) = token.clone()?;
            Some(Token { secret, oauth })
        });
        gl.insecure = true;
        gl.poll = Duration::ZERO;
        gl
    }

    fn user() -> (u16, Value) {
        (200, json!({"id": 1, "username": "me"}))
    }

    fn mr(extra: Value) -> Value {
        let mut v = json!({
            "iid": "12", "title": "t", "state": "opened", "draft": false,
            "sourceBranch": "feat", "targetBranch": "main",
            "updatedAt": "2026-01-01T00:00:00Z", "webUrl": "u", "description": null,
            "author": {"username": "alice"},
            "labels": {"nodes": [{"title": "bug", "color": "#d73a4a"}]},
            "diffStatsSummary": {"additions": 3, "deletions": 4},
            "sourceProject": {"fullPath": "G/s/r"},
            "approved": true, "approvedBy": {"nodes": []}, "conflicts": false,
            "detailedMergeStatus": "MERGEABLE", "headPipeline": {"status": "SUCCESS"},
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    fn page(nodes: Vec<Value>, next: Option<&str>) -> (u16, Value) {
        (
            200,
            json!({"data": {"project": {"items": {
                "nodes": nodes,
                "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
            }}}}),
        )
    }

    #[test]
    fn lists_mrs_without_a_token() {
        let server = Server::start(vec![
            page(vec![mr(json!({}))], Some("cur")),
            page(vec![mr(json!({"iid": "11"}))], None),
        ]);
        let prs = connect(&server, None).list_prs("open").unwrap();
        assert_eq!(prs.iter().map(|p| p.number).collect::<Vec<_>>(), [12, 11]);
        let p = &prs[0];
        assert_eq!(author_login(&p.author), "alice");
        assert_eq!((p.additions, p.deletions), (3, 4));
        assert_eq!((p.state.as_str(), p.checks), ("OPEN", Checks::Passing));
        assert!(!p.is_cross_repository);

        let reqs = server.requests();
        assert_eq!(reqs[0].line, "POST /api/graphql");
        assert_eq!(reqs[0].json()["operationName"], "items");
        for q in [MRS, ISSUES] {
            assert!(q.starts_with("query items("));
        }
        assert_eq!(
            reqs[0].json()["variables"],
            json!({"path": "g/s/r", "after": null, "state": "opened", "open": true})
        );
        assert_eq!(reqs[1].json()["variables"]["after"], "cur");
    }

    #[test]
    fn maps_mr_status() {
        let get = |extra| {
            let n = serde_json::from_value(mr(extra)).unwrap();
            let p = pull_request(n, "g/s/r").unwrap();
            (p.review_decision, p.mergeable)
        };
        let want = |r: Option<&str>, m: Option<&str>| (r.map(String::from), m.map(String::from));
        let ok = Some("MERGEABLE");
        assert_eq!(get(json!({})), want(None, ok));
        assert_eq!(
            get(json!({"approvedBy": {"nodes": [{"username": "x"}]}})),
            want(Some("APPROVED"), ok)
        );
        // one approval out of two, hidden behind another problem
        assert_eq!(
            get(json!({
                "approved": false, "approvedBy": {"nodes": [{"username": "x"}]},
                "detailedMergeStatus": "DISCUSSIONS_NOT_RESOLVED",
            })),
            want(Some("REVIEW_REQUIRED"), ok)
        );
        for (status, review, merge) in [
            ("NOT_APPROVED", Some("REVIEW_REQUIRED"), ok),
            ("REQUESTED_CHANGES", Some("CHANGES_REQUESTED"), ok),
            ("CHECKING", None, None),
        ] {
            assert_eq!(
                get(json!({"detailedMergeStatus": status})),
                want(review, merge)
            );
        }
        assert_eq!(
            get(json!({"conflicts": true})),
            want(None, Some("CONFLICTING"))
        );

        for (p, c) in [
            (None, Checks::None),
            (Some("FAILED"), Checks::Failing),
            (Some("RUNNING"), Checks::Pending),
            (Some("MANUAL"), Checks::Pending),
        ] {
            assert_eq!(checks(p), c);
        }
        assert_eq!(state("merged"), "MERGED");
        assert_eq!(state("closed"), "CLOSED");
    }

    #[test]
    fn forks_and_missing_fields() {
        let mut v = mr(json!({"sourceProject": {"fullPath": "someone/r"}}));
        for k in [
            "approvedBy",
            "conflicts",
            "detailedMergeStatus",
            "headPipeline",
        ] {
            v.as_object_mut().unwrap().remove(k);
        }
        let p = pull_request(serde_json::from_value(v).unwrap(), "g/s/r").unwrap();
        assert!(p.is_cross_repository);
        assert!(p.mergeable.is_none() && p.review_decision.is_none());
    }

    #[test]
    fn lists_issues_with_a_token() {
        let server = Server::start(vec![
            user(),
            page(
                vec![json!({
                    "iid": "7", "title": "Bug", "state": "closed", "userNotesCount": 2,
                    "updatedAt": "2026-01-01T00:00:00Z", "webUrl": "u", "description": "d",
                    "author": {"username": "alice"}, "labels": {"nodes": []},
                    "assignees": {"nodes": [{"username": "bob"}]},
                })],
                None,
            ),
        ]);
        let issues = connect(&server, Some(("t0k", false)))
            .list_issues("closed")
            .unwrap();
        assert_eq!((issues[0].number, issues[0].comment_count), (7, 2));
        assert_eq!(issues[0].state, "CLOSED");
        assert_eq!(issues[0].assignees[0].login, "bob");
        let reqs = server.requests();
        assert_eq!(reqs[0].line, "GET /api/v4/user");
        assert!(
            reqs[1]
                .headers
                .to_lowercase()
                .contains("private-token: t0k")
        );
    }

    fn pipeline(id: u64, status: &str, extra: Value) -> Value {
        let mut v = json!({
            "id": format!("gid://gitlab/Ci::Pipeline/{id}"), "iid": (id - 1).to_string(),
            "name": null, "status": status, "ref": "refs/merge-requests/12/merge",
            "source": "merge_request_event", "createdAt": "2026-01-01T00:00:00Z",
            "startedAt": "2026-01-01T00:00:02Z", "duration": 311,
            "path": format!("/g/s/r/-/pipelines/{id}"),
            "user": {"username": "alice"}, "commit": {"title": "Fix it"},
        });
        for (k, x) in extra.as_object().unwrap() {
            v[k] = x.clone();
        }
        v
    }

    #[test]
    fn lists_pipelines() {
        let server = Server::start(vec![page(
            vec![
                pipeline(900, "FAILED", json!({})),
                pipeline(
                    800,
                    "RUNNING",
                    json!({"name": "Nightly", "ref": "main", "duration": null}),
                ),
            ],
            None,
        )]);
        let gl = connect(&server, None);
        let runs = gl.list_runs("all").unwrap();
        let r = &runs[0];
        assert_eq!((r.id, r.number, r.status), (900, 899, RunStatus::Failed));
        assert_eq!((r.title.as_str(), r.branch.as_str()), ("Fix it", "!12"));
        assert_eq!(r.event, "merge_request_event");
        assert_eq!(r.duration, Some(311));
        assert!(r.url.ends_with("/g/s/r/-/pipelines/900"), "{}", r.url);
        assert_eq!(author_login(&r.actor), "alice");
        let r = &runs[1];
        assert_eq!((r.title.as_str(), r.branch.as_str()), ("Nightly", "main"));
        assert_eq!((r.status, r.duration), (RunStatus::Running, None));
        let vars = server.requests()[0].json()["variables"].clone();
        assert_eq!(
            vars,
            json!({"path": "g/s/r", "after": null, "status": null})
        );
    }

    #[test]
    fn running_pipelines_include_pending_ones() {
        let server = Server::start(vec![
            page(vec![pipeline(5, "RUNNING", json!({}))], None),
            page(vec![pipeline(7, "PENDING", json!({}))], None),
            page(vec![], None),
            page(vec![pipeline(6, "MANUAL", json!({}))], None),
        ]);
        let runs = connect(&server, None).list_runs("running").unwrap();
        assert_eq!(runs.iter().map(|r| r.id).collect::<Vec<_>>(), [7, 6, 5]);
        let statuses: Vec<_> = server
            .requests()
            .iter()
            .map(|r| r.json()["variables"]["status"].clone())
            .collect();
        assert_eq!(
            statuses,
            [
                json!("RUNNING"),
                json!("PENDING"),
                json!("CREATED"),
                json!("MANUAL")
            ]
        );
    }

    #[test]
    fn maps_pipeline_statuses_and_refs() {
        use RunStatus::*;
        for (s, want) in [
            ("SUCCESS", Success),
            ("FAILED", Failed),
            ("CANCELED", Cancelled),
            ("SKIPPED", Skipped),
            ("MANUAL", Waiting),
            ("RUNNING", Running),
            ("CANCELING", Running),
            ("PENDING", Queued),
            ("WAITING_FOR_RESOURCE", Queued),
        ] {
            assert_eq!(pipeline_status(s), want, "{s}");
        }
        assert_eq!(short_ref("refs/merge-requests/4847/head"), "!4847");
        assert_eq!(short_ref("refs/heads/feature"), "feature");
        assert_eq!(short_ref("v1.2.3"), "v1.2.3");
        assert_eq!(short_ref("refs/workloads/abc"), "refs/workloads/abc");
    }

    #[test]
    fn explains_failures() {
        let server = Server::start(vec![
            (200, json!({"data": {"project": null}})),
            (200, json!({"errors": [{"message": "too complex"}]})),
        ]);
        let gl = connect(&server, None);
        let err = gl.list_prs("open").unwrap_err().to_string();
        assert!(err.contains("g/s/r not found"), "{err}");
        assert!(err.contains("glab auth login"), "{err}");
        let err = gl.list_prs("open").unwrap_err().to_string();
        assert!(err.contains("too complex"), "{err}");
        let err = gl.merge_pr(1, MergeMethod::Merge).unwrap_err().to_string();
        assert!(err.contains("not logged in"), "{err}");

        let server = Server::start(vec![(401, json!({"message": "401 Unauthorized"}))]);
        let gl = connect(&server, Some(("old", true)));
        let err = gl.list_prs("open").err().unwrap().to_string();
        assert!(err.contains("glab auth status"), "{err}");
        assert!(
            server.requests()[0]
                .headers
                .to_lowercase()
                .contains("authorization: bearer old")
        );
    }

    #[test]
    fn merging_waits_for_the_mergeability_check() {
        let server = Server::start(vec![
            user(),
            (200, json!({"detailed_merge_status": "checking"})),
            (200, json!({"detailed_merge_status": "mergeable"})),
            (200, json!({"state": "merged"})),
        ]);
        connect(&server, Some(("t", false)))
            .merge_pr(5, MergeMethod::Squash)
            .unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(
            reqs[3].line,
            "PUT /api/v4/projects/g%2Fs%2Fr/merge_requests/5/merge"
        );
        assert_eq!(reqs[3].body, "squash=true");
    }

    #[test]
    fn rebasing_waits_for_the_outcome() {
        let server = Server::start(vec![
            user(),
            (200, json!({"rebase_in_progress": false})),
            (202, json!({"rebase_in_progress": true})),
            (200, json!({"rebase_in_progress": true})),
            (
                200,
                json!({"rebase_in_progress": false, "merge_error": null}),
            ),
            (200, json!({"rebase_in_progress": false})),
            (202, json!({"rebase_in_progress": true})),
            (
                200,
                json!({"rebase_in_progress": false, "merge_error": "Rebase failed: conflict"}),
            ),
        ]);
        let gl = connect(&server, Some(("t", false)));
        gl.rebase_pr(5).unwrap();
        let err = gl.rebase_pr(5).unwrap_err();
        assert_eq!(err.to_string(), "Rebase failed: conflict");
        assert_eq!(
            server.requests()[2].line,
            "PUT /api/v4/projects/g%2Fs%2Fr/merge_requests/5/rebase"
        );
    }

    /// A connection whose token changes from "old" to "new" on request.
    fn renewable(server: &Server) -> (GitLab, Arc<Mutex<Option<String>>>) {
        let secret = Arc::new(Mutex::new(Some("old".to_string())));
        let mut gl = connect(server, None);
        let current = secret.clone();
        gl.token = Box::new(move || {
            let secret = current.lock().unwrap().clone()?;
            Some(Token {
                secret,
                oauth: true,
            })
        });
        (gl, secret)
    }

    #[test]
    fn picks_up_renewed_tokens() {
        let denied = || (401, json!({"message": "401 Unauthorized"}));
        let server = Server::start(vec![
            user(),
            page(vec![], None),
            // expired, and not renewed yet
            denied(),
            denied(),
            // trying again after renewing it
            user(),
            page(vec![], None),
            // expired and renewed in between
            denied(),
            user(),
            page(vec![], None),
        ]);
        let (gl, secret) = renewable(&server);
        gl.list_prs("open").unwrap();
        let err = gl.list_prs("open").unwrap_err().to_string();
        assert!(err.contains("glab auth status"), "{err}");
        *secret.lock().unwrap() = Some("new".into());
        gl.list_prs("open").unwrap();
        *secret.lock().unwrap() = Some("newer".into());
        gl.list_prs("open").unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 9);
        assert!(
            reqs[8]
                .headers
                .to_lowercase()
                .contains("authorization: bearer newer")
        );
    }

    #[test]
    fn logging_in_while_running() {
        let server = Server::start(vec![
            page(vec![], None),
            user(),
            (200, json!({"detailed_merge_status": "mergeable"})),
            (200, json!({"state": "merged"})),
        ]);
        let (gl, secret) = renewable(&server);
        let token = secret.lock().unwrap().take();
        gl.list_prs("open").unwrap();
        assert!(gl.merge_pr(5, MergeMethod::Merge).is_err());
        *secret.lock().unwrap() = token;
        gl.merge_pr(5, MergeMethod::Merge).unwrap();
    }
}
