//! Thin wrapper over the `gh` CLI: repo detection, listing PRs/issues, merging
//! and rebasing.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;
use std::process::Command;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Author {
    #[serde(default)]
    pub login: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Label {
    pub name: String,
    #[serde(default)]
    pub color: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    #[serde(default)]
    pub author: Option<Author>,
    pub state: String,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub head_ref_name: String,
    #[serde(default)]
    pub base_ref_name: String,
    pub updated_at: String,
    #[serde(default)]
    pub review_decision: Option<String>,
    #[serde(default)]
    pub status_check_rollup: Option<Vec<Value>>,
    #[serde(default)]
    pub mergeable: Option<String>,
    pub url: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub author: Option<Author>,
    pub state: String,
    pub updated_at: String,
    pub url: String,
    pub labels: Vec<Label>,
    pub assignees: Vec<Author>,
    pub comment_count: u64,
    pub body: String,
}

pub fn author_login(a: &Option<Author>) -> &str {
    a.as_ref().map(|a| a.login.as_str()).unwrap_or("ghost")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    None,
    Pending,
    Passing,
    Failing,
}

impl PullRequest {
    /// Summarise the status check rollup into a single state.
    pub fn checks(&self) -> Checks {
        let Some(items) = &self.status_check_rollup else {
            return Checks::None;
        };
        if items.is_empty() {
            return Checks::None;
        }
        let mut pending = false;
        for item in items {
            let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("");
            // CheckRun: status + conclusion. StatusContext: state.
            let outcome = if item.get("conclusion").is_some() || item.get("status").is_some() {
                if s("status") != "COMPLETED" {
                    "PENDING"
                } else {
                    s("conclusion")
                }
            } else {
                s("state")
            };
            match outcome {
                "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" | "ACTION_REQUIRED"
                | "STARTUP_FAILURE" => return Checks::Failing,
                "PENDING" | "EXPECTED" | "" => pending = true,
                _ => {}
            }
        }
        if pending {
            Checks::Pending
        } else {
            Checks::Passing
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn flag(self) -> &'static str {
        match self {
            MergeMethod::Merge => "--merge",
            MergeMethod::Squash => "--squash",
            MergeMethod::Rebase => "--rebase",
        }
    }
    pub fn verb(self) -> &'static str {
        match self {
            MergeMethod::Merge => "Merged",
            MergeMethod::Squash => "Squash-merged",
            MergeMethod::Rebase => "Rebase-merged",
        }
    }
}

fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run {:?}", cmd.get_program()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Parse `owner/repo` out of a GitHub remote URL (ssh, scp-style or https).
fn parse_github_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.split_once("github.com/").map(|(_, r)| r))
        .or_else(|| url.split_once("github.com:").map(|(_, r)| r))?;
    let rest = rest.trim_end_matches('/').trim_end_matches(".git");
    let mut parts = rest.splitn(3, '/');
    let owner = parts.next().filter(|s| !s.is_empty())?;
    let repo = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("{owner}/{repo}"))
}

/// Work out which GitHub repo to talk to. Prefers the `upstream` remote, then
/// `origin`, then any other GitHub remote, then whatever `gh` thinks.
pub fn detect_repo() -> Result<String> {
    let remotes = run(Command::new("git").arg("remote")).unwrap_or_default();
    let mut names: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let rank = |n: &str| match n {
        "upstream" => 0,
        "origin" => 1,
        _ => 2,
    };
    names.sort_by_key(|n| rank(n));
    for name in names {
        if let Ok(url) = run(Command::new("git").args(["remote", "get-url", name]))
            && let Some(repo) = parse_github_url(&url)
        {
            return Ok(repo);
        }
    }
    run(Command::new("gh").args([
        "repo",
        "view",
        "--json",
        "nameWithOwner",
        "-q",
        ".nameWithOwner",
    ]))
    .map(|s| s.trim().to_string())
    .map_err(|_| {
        anyhow!("no GitHub remote found for the current directory (try --repo owner/name)")
    })
}

const LIMIT: &str = "200";

pub fn list_prs(repo: &str, state: &str) -> Result<Vec<PullRequest>> {
    let mut fields = String::from(
        "number,title,author,state,isDraft,headRefName,baseRefName,updatedAt,url,labels,\
         additions,deletions,body",
    );
    // Review decision, CI rollup and mergeability are by far the most expensive
    // fields for GitHub to compute (10s+ and intermittent 502s for 200 merged
    // PRs on a busy repo), and only really matter for PRs that are still open.
    if state == "open" {
        fields.push_str(",reviewDecision,statusCheckRollup,mergeable");
    }
    let out = run(Command::new("gh").args([
        "pr", "list", "-R", repo, "--state", state, "--limit", LIMIT, "--json", &fields,
    ]))?;
    serde_json::from_str(&out).context("parsing gh pr list output")
}

// Issues are fetched via GraphQL rather than `gh issue list` because the
// latter can only report comment counts by downloading every comment body,
// which is very slow on busy repos.

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageInfo {
    has_next_page: bool,
    end_cursor: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    author: Option<Author>,
    state: String,
    updated_at: String,
    url: String,
    #[serde(default)]
    body: String,
    labels: Nodes<Label>,
    assignees: Nodes<Author>,
    comments: Count,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuePage {
    nodes: Vec<IssueNode>,
    page_info: PageInfo,
}

fn issue_query(states: &str) -> String {
    format!(
        "query($owner: String!, $name: String!, $after: String) {{
  repository(owner: $owner, name: $name) {{
    issues(first: 100, after: $after, states: [{states}], orderBy: {{field: CREATED_AT, direction: DESC}}) {{
      nodes {{
        number title state updatedAt url body
        author {{ login }}
        labels(first: 20) {{ nodes {{ name color }} }}
        assignees(first: 10) {{ nodes {{ login }} }}
        comments {{ totalCount }}
      }}
      pageInfo {{ hasNextPage endCursor }}
    }}
  }}
}}"
    )
}

/// Parse one page of the issues GraphQL response, returning the issues and the
/// cursor for the next page (if there is one).
fn parse_issue_page(out: &str) -> Result<(Vec<Issue>, Option<String>)> {
    let v: Value = serde_json::from_str(out).context("parsing GraphQL response")?;
    if let Some(errs) = v.get("errors") {
        bail!("GraphQL error: {errs}");
    }
    let page: IssuePage = serde_json::from_value(v["data"]["repository"]["issues"].clone())
        .context("parsing issues from GraphQL response")?;
    let issues = page
        .nodes
        .into_iter()
        .map(|n| Issue {
            number: n.number,
            title: n.title,
            author: n.author,
            state: n.state,
            updated_at: n.updated_at,
            url: n.url,
            labels: n.labels.nodes,
            assignees: n.assignees.nodes,
            comment_count: n.comments.total_count,
            body: n.body,
        })
        .collect();
    let next = if page.page_info.has_next_page {
        page.page_info.end_cursor
    } else {
        None
    };
    Ok((issues, next))
}

pub fn list_issues(repo: &str, state: &str) -> Result<Vec<Issue>> {
    let (owner, name) = repo
        .split_once('/')
        .ok_or_else(|| anyhow!("repo must be owner/name, got {repo}"))?;
    let states = match state {
        "open" => "OPEN",
        "closed" => "CLOSED",
        _ => "OPEN, CLOSED",
    };
    let query = issue_query(states);
    let limit: usize = LIMIT.parse().unwrap_or(200);

    let mut issues = vec![];
    let mut after: Option<String> = None;
    while issues.len() < limit {
        let mut cmd = Command::new("gh");
        cmd.args(["api", "graphql", "-f"])
            .arg(format!("query={query}"))
            .args([
                "-F",
                &format!("owner={owner}"),
                "-F",
                &format!("name={name}"),
            ]);
        if let Some(a) = &after {
            cmd.args(["-f", &format!("after={a}")]);
        }
        let (page, next) = parse_issue_page(&run(&mut cmd)?)?;
        issues.extend(page);
        match next {
            Some(cursor) => after = Some(cursor),
            None => break,
        }
    }
    issues.truncate(limit);
    Ok(issues)
}

pub fn merge_pr(repo: &str, number: u64, method: MergeMethod) -> Result<()> {
    run(Command::new("gh").args([
        "pr",
        "merge",
        &number.to_string(),
        "-R",
        repo,
        method.flag(),
    ]))?;
    Ok(())
}

/// Bring a PR's branch up to date by rebasing it onto its base branch.
pub fn rebase_pr(repo: &str, number: u64) -> Result<()> {
    run(Command::new("gh").args([
        "pr",
        "update-branch",
        &number.to_string(),
        "-R",
        repo,
        "--rebase",
    ]))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_remote_urls() {
        for u in [
            "git@github.com:owner/repo.git",
            "ssh://git@github.com/owner/repo.git",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git/",
        ] {
            assert_eq!(parse_github_url(u).as_deref(), Some("owner/repo"), "{u}");
        }
        assert_eq!(parse_github_url("git@gitlab.com:owner/repo.git"), None);
    }

    fn pr_with_rollup(rollup: Option<Value>) -> PullRequest {
        let mut v = serde_json::json!({
            "number": 1,
            "title": "t",
            "state": "OPEN",
            "updatedAt": "2026-01-01T00:00:00Z",
            "url": "https://github.com/o/r/pull/1",
        });
        if let Some(r) = rollup {
            v["statusCheckRollup"] = r;
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn parses_more_remote_url_shapes() {
        assert_eq!(
            parse_github_url("  ssh://git@github.com:owner/repo.git\n").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(
            parse_github_url("https://github.com/owner/repo/tree/main").as_deref(),
            Some("owner/repo")
        );
        assert_eq!(parse_github_url("https://github.com/owner"), None);
        assert_eq!(parse_github_url("https://github.com//repo"), None);
        assert_eq!(parse_github_url(""), None);
    }

    #[test]
    fn pr_deserialises_with_defaults() {
        let pr = pr_with_rollup(None);
        assert_eq!(pr.number, 1);
        assert!(!pr.is_draft);
        assert!(pr.author.is_none());
        assert!(pr.labels.is_empty());
        assert_eq!((pr.additions, pr.deletions), (0, 0));
        assert_eq!(pr.body, "");
    }

    #[test]
    fn author_login_falls_back_to_ghost() {
        assert_eq!(author_login(&None), "ghost");
        let a = Some(Author {
            login: "octocat".into(),
        });
        assert_eq!(author_login(&a), "octocat");
    }

    #[test]
    fn checks_rollup_summary() {
        use serde_json::json;
        let cases = [
            (None, Checks::None),
            (Some(json!([])), Checks::None),
            (
                Some(json!([{"status": "COMPLETED", "conclusion": "SUCCESS"}])),
                Checks::Passing,
            ),
            (
                Some(
                    json!([{"status": "COMPLETED", "conclusion": "SKIPPED"}, {"state": "SUCCESS"}]),
                ),
                Checks::Passing,
            ),
            (
                Some(json!([{"status": "IN_PROGRESS", "conclusion": null}])),
                Checks::Pending,
            ),
            (Some(json!([{"state": "PENDING"}])), Checks::Pending),
            (Some(json!([{"state": "EXPECTED"}])), Checks::Pending),
            (Some(json!([{}])), Checks::Pending),
            (
                Some(
                    json!([{"status": "IN_PROGRESS"}, {"status": "COMPLETED", "conclusion": "FAILURE"}]),
                ),
                Checks::Failing,
            ),
            (Some(json!([{"state": "ERROR"}])), Checks::Failing),
            (
                Some(json!([{"status": "COMPLETED", "conclusion": "TIMED_OUT"}])),
                Checks::Failing,
            ),
            (
                Some(json!([{"status": "COMPLETED", "conclusion": "CANCELLED"}])),
                Checks::Failing,
            ),
            (
                Some(json!([{"status": "COMPLETED", "conclusion": "ACTION_REQUIRED"}])),
                Checks::Failing,
            ),
            (
                Some(json!([{"status": "COMPLETED", "conclusion": "STARTUP_FAILURE"}])),
                Checks::Failing,
            ),
        ];
        for (rollup, want) in cases {
            let desc = format!("{rollup:?}");
            assert_eq!(pr_with_rollup(rollup).checks(), want, "{desc}");
        }
    }

    #[test]
    fn merge_method_flags_and_verbs() {
        assert_eq!(MergeMethod::Merge.flag(), "--merge");
        assert_eq!(MergeMethod::Squash.flag(), "--squash");
        assert_eq!(MergeMethod::Rebase.flag(), "--rebase");
        assert_eq!(MergeMethod::Merge.verb(), "Merged");
        assert_eq!(MergeMethod::Squash.verb(), "Squash-merged");
        assert_eq!(MergeMethod::Rebase.verb(), "Rebase-merged");
    }

    #[test]
    fn issue_query_includes_states() {
        let q = issue_query("OPEN, CLOSED");
        assert!(q.contains("states: [OPEN, CLOSED]"), "{q}");
        assert!(q.contains("pageInfo { hasNextPage endCursor }"));
    }

    fn issue_page(has_next: bool, cursor: Option<&str>) -> String {
        serde_json::json!({
            "data": {"repository": {"issues": {
                "nodes": [{
                    "number": 7,
                    "title": "Bug",
                    "author": {"login": "alice"},
                    "state": "OPEN",
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "url": "https://github.com/o/r/issues/7",
                    "labels": {"nodes": [{"name": "bug", "color": "d73a4a"}]},
                    "assignees": {"nodes": [{"login": "bob"}]},
                    "comments": {"totalCount": 3}
                }],
                "pageInfo": {"hasNextPage": has_next, "endCursor": cursor}
            }}}
        })
        .to_string()
    }

    #[test]
    fn parses_issue_page() {
        let (issues, next) = parse_issue_page(&issue_page(false, Some("abc"))).unwrap();
        assert_eq!(next, None);
        assert_eq!(issues.len(), 1);
        let i = &issues[0];
        assert_eq!(i.number, 7);
        assert_eq!(author_login(&i.author), "alice");
        assert_eq!(i.labels[0].name, "bug");
        assert_eq!(i.labels[0].color, "d73a4a");
        assert_eq!(i.assignees[0].login, "bob");
        assert_eq!(i.comment_count, 3);
        assert_eq!(i.body, "");

        let (_, next) = parse_issue_page(&issue_page(true, Some("abc"))).unwrap();
        assert_eq!(next.as_deref(), Some("abc"));
    }

    #[test]
    fn issue_page_errors() {
        let err = parse_issue_page(r#"{"errors": [{"message": "nope"}]}"#).unwrap_err();
        assert!(err.to_string().contains("GraphQL error"), "{err}");
        assert!(parse_issue_page("not json").is_err());
        assert!(parse_issue_page(r#"{"data": {"repository": null}}"#).is_err());
    }

    #[test]
    fn run_reports_stdout_and_stderr() {
        let out = run(Command::new("sh").args(["-c", "echo hi"])).unwrap();
        assert_eq!(out, "hi\n");
        let err = run(Command::new("sh").args(["-c", "echo boom >&2; exit 1"])).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert!(run(&mut Command::new("/nonexistent/binary")).is_err());
    }

    #[test]
    fn list_issues_rejects_bad_repo() {
        let err = list_issues("no-slash", "open").unwrap_err();
        assert!(err.to_string().contains("owner/name"), "{err}");
    }
}
