//! GitHub, via octocrab. Lists come from GraphQL because the REST API can't
//! return CI, review and diff details (or issues without PRs) in one go.

use crate::auth::Token;
use crate::forge::{
    Author, Checks, Forge, Issue, Kind, Label, MergeMethod, PullRequest, Repo, paginate,
};
use anyhow::{Context, Result, anyhow};
use octocrab::service::middleware::retry::RetryConfig;
use octocrab::{Octocrab, ReqwestClientConfig, params};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::runtime::Runtime;

pub struct GitHub {
    rt: Runtime,
    queries: Octocrab,
    /// For GraphQL mutations. Neither this nor `rest` retries failed requests:
    /// if a merge went through but the response got lost, trying again would
    /// report that it can't be merged.
    mutations: Octocrab,
    rest: Octocrab,
    owner: String,
    name: String,
}

// Review decision, CI rollup and mergeability are by far the most expensive
// fields for GitHub to compute (10s+ and intermittent 502s for 200 merged
// PRs on a busy repo), and only really matter for PRs that are still open.
const PRS: &str = "query($owner: String!, $name: String!, $after: String, $states: [PullRequestState!], $open: Boolean!) {
  repository(owner: $owner, name: $name) {
    items: pullRequests(first: 100, after: $after, states: $states, orderBy: {field: CREATED_AT, direction: DESC}) {
      nodes {
        number title state isDraft headRefName baseRefName isCrossRepository updatedAt url body additions deletions
        author { login }
        labels(first: 20) { nodes { name color } }
        reviewDecision @include(if: $open)
        mergeable @include(if: $open)
        commits(last: 1) @include(if: $open) { nodes { commit { statusCheckRollup { state } } } }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

const ISSUES: &str = "query($owner: String!, $name: String!, $after: String, $states: [IssueState!]) {
  repository(owner: $owner, name: $name) {
    items: issues(first: 100, after: $after, states: $states, orderBy: {field: CREATED_AT, direction: DESC}) {
      nodes {
        number title state updatedAt url body
        author { login }
        labels(first: 20) { nodes { name color } }
        assignees(first: 10) { nodes { login } }
        comments { totalCount }
      }
      pageInfo { hasNextPage endCursor }
    }
  }
}";

const BEHIND: &str = "query($owner: String!, $name: String!, $number: Int!, $head: String!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) { id baseRef { compare(headRef: $head) { behindBy } } }
  }
}";

const REBASE: &str = "mutation($id: ID!) {
  updatePullRequestBranch(input: {pullRequestId: $id, updateMethod: REBASE}) { clientMutationId }
}";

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
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct LabelNode {
    name: String,
    color: String,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: Commit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Commit {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
struct Rollup {
    state: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrNode {
    number: u64,
    title: String,
    state: String,
    is_draft: bool,
    head_ref_name: String,
    base_ref_name: String,
    is_cross_repository: bool,
    updated_at: String,
    url: String,
    body: String,
    additions: u64,
    deletions: u64,
    author: Option<Login>,
    labels: Option<Nodes<LabelNode>>,
    review_decision: Option<String>,
    mergeable: Option<String>,
    commits: Option<Nodes<CommitNode>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Count {
    total_count: u64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    author: Option<Login>,
    state: String,
    updated_at: String,
    url: String,
    body: String,
    labels: Option<Nodes<LabelNode>>,
    assignees: Nodes<Login>,
    comments: Count,
}

fn author(l: Login) -> Author {
    Author { login: l.login }
}

fn labels(l: Option<Nodes<LabelNode>>) -> Vec<Label> {
    l.into_iter()
        .flat_map(|l| l.nodes)
        .map(|l| Label {
            name: l.name,
            color: l.color,
        })
        .collect()
}

fn checks(state: Option<&str>) -> Checks {
    match state {
        None => Checks::None,
        Some("SUCCESS") => Checks::Passing,
        Some("FAILURE" | "ERROR") => Checks::Failing,
        Some(_) => Checks::Pending,
    }
}

impl From<PrNode> for PullRequest {
    fn from(n: PrNode) -> Self {
        let rollup = n
            .commits
            .and_then(|c| c.nodes.into_iter().next())
            .and_then(|c| c.commit.status_check_rollup);
        PullRequest {
            number: n.number,
            title: n.title,
            author: n.author.map(author),
            state: n.state,
            is_draft: n.is_draft,
            head_ref_name: n.head_ref_name,
            base_ref_name: n.base_ref_name,
            is_cross_repository: n.is_cross_repository,
            updated_at: n.updated_at,
            review_decision: n.review_decision,
            checks: checks(rollup.as_ref().map(|r| r.state.as_str())),
            mergeable: n.mergeable,
            url: n.url,
            labels: labels(n.labels),
            additions: n.additions,
            deletions: n.deletions,
            body: n.body,
        }
    }
}

impl From<IssueNode> for Issue {
    fn from(n: IssueNode) -> Self {
        Issue {
            number: n.number,
            title: n.title,
            author: n.author.map(author),
            state: n.state,
            updated_at: n.updated_at,
            url: n.url,
            labels: labels(n.labels),
            assignees: n.assignees.nodes.into_iter().map(author).collect(),
            comment_count: n.comments.total_count,
            body: n.body,
        }
    }
}

/// octocrab's own messages are either just "GitHub" or come with a backtrace.
fn explain(e: octocrab::Error) -> anyhow::Error {
    match e {
        octocrab::Error::GitHub { source, .. } => {
            let mut msg = source.message.clone();
            for e in source.errors.iter().flatten() {
                if let Some(m) = e.get("message").and_then(Value::as_str).or(e.as_str()) {
                    msg.push_str(&format!("; {m}"));
                }
            }
            if source.status_code.as_u16() == 401 {
                msg.push_str(" (check GITHUB_TOKEN, or log in again with `gh auth login`)");
            }
            anyhow!(msg)
        }
        octocrab::Error::Graphql { source, .. } => {
            let msgs: Vec<_> = source.0.into_iter().map(|e| e.message).collect();
            anyhow!(msgs.join("; "))
        }
        octocrab::Error::Service { source, .. } => {
            let mut msg = source.to_string();
            let mut cause = source.source();
            while let Some(c) = cause {
                msg.push_str(&format!(": {c}"));
                cause = c.source();
            }
            anyhow!("could not reach GitHub: {msg}")
        }
        e => e.into(),
    }
}

impl GitHub {
    pub fn new(repo: &Repo, token: Option<Token>) -> Result<Self> {
        let token = token.ok_or_else(|| {
            anyhow!(
                "no GitHub token found for {} (log in with `gh auth login`, or set {})",
                repo.host,
                if repo.host == "github.com" {
                    "GITHUB_TOKEN"
                } else {
                    "GH_HOST and GH_ENTERPRISE_TOKEN"
                }
            )
        })?;
        let host = &repo.host;
        let (rest, graphql) = if host == "github.com" || host.ends_with(".ghe.com") {
            let api = format!("https://api.{host}");
            (api.clone(), api)
        } else {
            // GitHub Enterprise Server
            (
                format!("https://{host}/api/v3"),
                format!("https://{host}/api"),
            )
        };
        Self::with_urls(&repo.path, &token.secret, &rest, &graphql)
    }

    fn with_urls(path: &str, token: &str, rest: &str, graphql: &str) -> Result<Self> {
        let (owner, name) = path
            .split_once('/')
            .ok_or_else(|| anyhow!("repo must be owner/name, got {path}"))?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let client = |url: &str, retry: RetryConfig| -> Result<Octocrab> {
            // Building the client spawns a task, so it needs the runtime.
            let _guard = rt.enter();
            Octocrab::builder()
                .base_uri(url)
                .and_then(|b| {
                    b.personal_token(token)
                        .set_connect_timeout(Some(Duration::from_secs(10)))
                        .set_read_timeout(Some(Duration::from_secs(60)))
                        .add_retry_config(retry)
                        // unlike the default client, reqwest supports proxies
                        .build_with_reqwest(ReqwestClientConfig::Default)
                })
                .map_err(explain)
        };
        Ok(GitHub {
            queries: client(graphql, RetryConfig::Simple(3))?,
            mutations: client(graphql, RetryConfig::None)?,
            rest: client(rest, RetryConfig::None)?,
            rt,
            owner: owner.into(),
            name: name.into(),
        })
    }

    /// Run a query with `$owner` and `$name` filled in.
    fn query(&self, query: &str, mut variables: Value) -> Result<Value> {
        variables["owner"] = json!(self.owner);
        variables["name"] = json!(self.name);
        self.send(&self.queries, query, variables)
    }

    fn send(&self, client: &Octocrab, query: &str, variables: Value) -> Result<Value> {
        let payload = json!({"query": query, "variables": variables});
        self.rt.block_on(client.graphql(&payload)).map_err(explain)
    }

    fn list<N: DeserializeOwned, T: From<N>>(
        &self,
        query: &str,
        mut variables: Value,
    ) -> Result<Vec<T>> {
        paginate(|after| {
            variables["after"] = json!(after);
            let data = self.query(query, variables.clone())?;
            let page: Page<N> = serde_json::from_value(data["repository"]["items"].clone())
                .context("unexpected response from GitHub")?;
            let next = page
                .page_info
                .end_cursor
                .filter(|_| page.page_info.has_next_page);
            Ok((page.nodes.into_iter().map(T::from).collect(), next))
        })
    }
}

impl Forge for GitHub {
    fn list_prs(&self, state: &str) -> Result<Vec<PullRequest>> {
        let states: &[&str] = match state {
            "open" => &["OPEN"],
            "merged" => &["MERGED"],
            "closed" => &["CLOSED", "MERGED"],
            _ => &["OPEN", "CLOSED", "MERGED"],
        };
        self.list::<PrNode, _>(PRS, json!({"states": states, "open": state == "open"}))
    }

    fn list_issues(&self, state: &str) -> Result<Vec<Issue>> {
        let states: &[&str] = match state {
            "open" => &["OPEN"],
            "closed" => &["CLOSED"],
            _ => &["OPEN", "CLOSED"],
        };
        self.list::<IssueNode, _>(ISSUES, json!({"states": states}))
    }

    fn merge_pr(&self, number: u64, method: MergeMethod) -> Result<()> {
        let method = match method {
            MergeMethod::Merge => params::pulls::MergeMethod::Merge,
            MergeMethod::Squash => params::pulls::MergeMethod::Squash,
            MergeMethod::Rebase => params::pulls::MergeMethod::Rebase,
        };
        self.rt
            .block_on(
                self.rest
                    .pulls(&self.owner, &self.name)
                    .merge(number)
                    .method(method)
                    .send(),
            )
            .map_err(explain)?;
        Ok(())
    }

    fn rebase_pr(&self, number: u64) -> Result<()> {
        let head = Kind::GitHub.head_ref(number);
        let data = self.query(BEHIND, json!({"number": number, "head": head}))?;
        let pr = &data["repository"]["pullRequest"];
        // GitHub reports an error if there's nothing to do; we don't mind.
        if pr["baseRef"]["compare"]["behindBy"] == 0 {
            return Ok(());
        }
        self.send(&self.mutations, REBASE, json!({"id": pr["id"]}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::author_login;
    use crate::mock::Server;

    fn connect(server: &Server) -> GitHub {
        GitHub::with_urls("o/r", "t0k", &server.url, &format!("{}/gql", server.url)).unwrap()
    }

    fn pr(number: u64) -> Value {
        json!({
            "number": number, "title": "t", "state": "OPEN", "isDraft": true,
            "headRefName": "feat", "baseRefName": "main", "isCrossRepository": true,
            "updatedAt": "2026-01-01T00:00:00Z", "url": "https://github.com/o/r/pull/1",
            "body": "b", "additions": 3, "deletions": 4,
            "author": {"login": "alice"},
            "labels": {"nodes": [{"name": "bug", "color": "d73a4a"}]},
            "reviewDecision": "APPROVED", "mergeable": "MERGEABLE",
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "FAILURE"}}}]},
        })
    }

    fn page(nodes: Vec<Value>, next: Option<&str>) -> Value {
        json!({"data": {"repository": {"items": {
            "nodes": nodes,
            "pageInfo": {"hasNextPage": next.is_some(), "endCursor": next},
        }}}})
    }

    #[test]
    fn lists_prs_across_pages() {
        let server = Server::start(vec![
            (200, page(vec![pr(2)], Some("cur"))),
            (200, page(vec![pr(1)], None)),
        ]);
        let prs = connect(&server).list_prs("open").unwrap();
        assert_eq!(prs.iter().map(|p| p.number).collect::<Vec<_>>(), [2, 1]);
        let p = &prs[0];
        assert_eq!(author_login(&p.author), "alice");
        assert_eq!(p.labels[0].name, "bug");
        assert_eq!(p.checks, Checks::Failing);
        assert_eq!(p.review_decision.as_deref(), Some("APPROVED"));
        assert!(p.is_draft && p.is_cross_repository);

        let reqs = server.requests();
        assert_eq!(reqs[0].line, "POST /gql/graphql");
        assert!(reqs[0].headers.contains("authorization: Bearer t0k"));
        let vars = |i: usize| reqs[i].json()["variables"].clone();
        assert_eq!(
            vars(0),
            json!({"owner": "o", "name": "r", "after": null, "states": ["OPEN"], "open": true})
        );
        assert_eq!(vars(1)["after"], "cur");
    }

    #[test]
    fn pr_without_the_expensive_fields() {
        let mut v = pr(1);
        for k in ["reviewDecision", "mergeable", "commits"] {
            v.as_object_mut().unwrap().remove(k);
        }
        v["author"] = Value::Null;
        let p: PullRequest = serde_json::from_value::<PrNode>(v).unwrap().into();
        assert_eq!(p.checks, Checks::None);
        assert!(p.author.is_none() && p.mergeable.is_none());
    }

    #[test]
    fn lists_issues() {
        let server = Server::start(vec![(
            200,
            page(
                vec![json!({
                    "number": 7, "title": "Bug", "author": {"login": "alice"}, "state": "OPEN",
                    "updatedAt": "2026-01-01T00:00:00Z", "url": "u", "body": "",
                    "labels": {"nodes": []}, "assignees": {"nodes": [{"login": "bob"}]},
                    "comments": {"totalCount": 3},
                })],
                None,
            ),
        )]);
        let issues = connect(&server).list_issues("all").unwrap();
        assert_eq!(issues[0].number, 7);
        assert_eq!(issues[0].assignees[0].login, "bob");
        assert_eq!(issues[0].comment_count, 3);
        assert_eq!(
            server.requests()[0].json()["variables"]["states"],
            json!(["OPEN", "CLOSED"])
        );
    }

    #[test]
    fn reports_api_errors() {
        let server = Server::start(vec![
            (200, json!({"errors": [{"message": "nope"}]})),
            (200, json!({"data": {"repository": null}})),
            (401, json!({"message": "Bad credentials"})),
            (405, json!({"message": "Pull Request is not mergeable"})),
        ]);
        let gh = connect(&server);
        let err = |r: Result<Vec<Issue>>| r.unwrap_err().to_string();
        assert_eq!(err(gh.list_issues("open")), "nope");
        assert!(err(gh.list_issues("open")).contains("unexpected response"));
        assert!(err(gh.list_issues("open")).starts_with("Bad credentials (check"));
        let e = gh.merge_pr(1, MergeMethod::Merge).unwrap_err();
        assert_eq!(e.to_string(), "Pull Request is not mergeable");
    }

    #[test]
    fn merges() {
        let server = Server::start(vec![(
            200,
            json!({"sha": "abc", "merged": true, "message": "ok"}),
        )]);
        connect(&server).merge_pr(5, MergeMethod::Squash).unwrap();
        let reqs = server.requests();
        assert_eq!(reqs[0].line, "PUT /repos/o/r/pulls/5/merge");
        assert_eq!(reqs[0].json(), json!({"merge_method": "squash"}));
    }

    #[test]
    fn rebases_only_when_behind() {
        let behind = |n: u64| {
            json!({"data": {"repository": {"pullRequest": {
                "id": "PR_1", "baseRef": {"compare": {"behindBy": n}},
            }}}})
        };
        let server = Server::start(vec![
            (200, behind(0)),
            (200, behind(2)),
            (
                200,
                json!({"data": {"updatePullRequestBranch": {"clientMutationId": null}}}),
            ),
        ]);
        let gh = connect(&server);
        gh.rebase_pr(5).unwrap();
        gh.rebase_pr(5).unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 3);
        assert_eq!(reqs[0].json()["variables"]["head"], "refs/pull/5/head");
        assert!(reqs[2].json()["query"].as_str().unwrap().contains("REBASE"));
        assert_eq!(reqs[2].json()["variables"], json!({"id": "PR_1"}));
    }

    #[test]
    fn only_queries_are_retried() {
        let oops = || (502, json!({"message": "Bad Gateway"}));
        let server = Server::start(vec![oops(), (200, page(vec![pr(1)], None))]);
        assert_eq!(connect(&server).list_prs("open").unwrap().len(), 1);

        let server = Server::start(vec![oops(), oops()]);
        let gh = connect(&server);
        gh.merge_pr(5, MergeMethod::Merge).unwrap_err();
        assert_eq!(server.requests().len(), 1);
        gh.send(&gh.mutations, REBASE, json!({})).unwrap_err();
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn needs_a_token() {
        let repo = Repo {
            kind: Kind::GitHub,
            host: "github.com".into(),
            path: "o/r".into(),
        };
        let err = GitHub::new(&repo, None).err().unwrap().to_string();
        assert!(err.contains("gh auth login"), "{err}");
    }
}
