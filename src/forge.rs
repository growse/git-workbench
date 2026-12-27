//! What the UI needs from a code host, independent of whether it's GitHub or
//! GitLab, and working out which of them the current repo lives on.

use crate::auth::{self, Hosts};
use crate::{github::GitHub, gitlab::GitLab};
use anyhow::{Context, Result, anyhow, bail};
use std::process::Command;
use std::sync::Arc;

/// How many PRs or issues are loaded at most.
pub const LIMIT: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    GitHub,
    GitLab,
}

impl Kind {
    /// The usual abbreviation for a proposed change: "PR" or "MR".
    pub fn short(self) -> &'static str {
        match self {
            Kind::GitHub => "PR",
            Kind::GitLab => "MR",
        }
    }

    pub fn long(self) -> &'static str {
        match self {
            Kind::GitHub => "pull request",
            Kind::GitLab => "merge request",
        }
    }

    /// What the CI tab is called.
    pub fn runs_heading(self) -> &'static str {
        match self {
            Kind::GitHub => "Actions",
            Kind::GitLab => "Pipelines",
        }
    }

    /// What one row of the CI tab is.
    pub fn run_noun(self) -> &'static str {
        match self {
            Kind::GitHub => "workflow run",
            Kind::GitLab => "pipeline",
        }
    }

    pub fn heading(self) -> &'static str {
        match self {
            Kind::GitHub => "Pull Requests",
            Kind::GitLab => "Merge Requests",
        }
    }

    /// What goes in front of a PR/MR number. Issues are `#` everywhere.
    pub fn sigil(self) -> char {
        match self {
            Kind::GitHub => '#',
            Kind::GitLab => '!',
        }
    }

    pub fn icon(self) -> [&'static str; 3] {
        match self {
            Kind::GitHub => [r" /\_/\ ", r"( o.o )", r" > ^ < "],
            Kind::GitLab => [r"/\___/\", r"\  V  /", r" `\_/' "],
        }
    }

    /// The merge methods that can be picked per merge. On GitLab, whether
    /// merging rebases is a project setting rather than a choice.
    pub fn merge_methods(self) -> &'static [MergeMethod] {
        match self {
            Kind::GitHub => &[MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase],
            Kind::GitLab => &[MergeMethod::Merge, MergeMethod::Squash],
        }
    }

    /// The ref on the host that points at the head of a PR/MR.
    pub fn head_ref(self, number: u64) -> String {
        match self {
            Kind::GitHub => format!("refs/pull/{number}/head"),
            Kind::GitLab => format!("refs/merge-requests/{number}/head"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub kind: Kind,
    /// Where the web UI and API live, including the port if it's unusual.
    pub host: String,
    /// `owner/name`, or `group/subgroup/…/name` on GitLab.
    pub path: String,
}

#[derive(Debug, Clone, Default)]
pub struct Author {
    pub login: String,
}

#[derive(Debug, Clone)]
pub struct Label {
    pub name: String,
    pub color: String,
}

/// A GitHub pull request or GitLab merge request. States use GitHub's names.
#[derive(Debug, Clone)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub author: Option<Author>,
    pub state: String,
    pub is_draft: bool,
    pub head_ref_name: String,
    pub base_ref_name: String,
    /// The head branch is in a different repo (a fork).
    pub is_cross_repository: bool,
    pub updated_at: String,
    pub review_decision: Option<String>,
    pub checks: Checks,
    pub mergeable: Option<String>,
    pub url: String,
    pub labels: Vec<Label>,
    pub additions: u64,
    pub deletions: u64,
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

/// Where a CI run has got to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Queued,
    Running,
    /// For someone to approve it or start a manual job.
    Waiting,
    Success,
    Failed,
    Cancelled,
    Skipped,
}

impl RunStatus {
    /// Still going, so worth checking on again.
    pub fn active(self) -> bool {
        matches!(
            self,
            RunStatus::Queued | RunStatus::Running | RunStatus::Waiting
        )
    }
}

/// A GitHub Actions workflow run or a GitLab pipeline.
#[derive(Debug, Clone)]
pub struct Run {
    /// Unique in the repo, unlike `number` on GitHub, which counts per workflow.
    pub id: u64,
    pub number: u64,
    /// The workflow's name. Empty on GitLab, which has no such thing.
    pub workflow: String,
    pub title: String,
    pub branch: String,
    /// What started it, e.g. `push` or `schedule`.
    pub event: String,
    pub status: RunStatus,
    pub actor: Option<Author>,
    pub url: String,
    pub created_at: String,
    pub started_at: Option<String>,
    /// How long it took in seconds, once it's finished, if known.
    pub duration: Option<u64>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    pub fn verb(self) -> &'static str {
        match self {
            MergeMethod::Merge => "Merged",
            MergeMethod::Squash => "Squash-merged",
            MergeMethod::Rebase => "Rebase-merged",
        }
    }
}

/// A connection to one repo. Calls block, so make them off the UI thread.
/// `state` is one of `open`, `merged` (PRs only), `closed` or `all`.
pub trait Forge: Send + Sync {
    fn list_prs(&self, state: &str) -> Result<Vec<PullRequest>>;
    fn list_issues(&self, state: &str) -> Result<Vec<Issue>>;
    /// `state` is one of `all`, `running` (or waiting to), `failed` or `success`.
    fn list_runs(&self, state: &str) -> Result<Vec<Run>>;
    fn merge_pr(&self, number: u64, method: MergeMethod) -> Result<()>;
    /// Bring a PR's branch up to date by rebasing it onto its base branch.
    fn rebase_pr(&self, number: u64) -> Result<()>;
}

pub fn connect(repo: &Repo) -> Result<Arc<dyn Forge>> {
    let Repo { kind, host, .. } = repo.clone();
    let token = move || auth::token(kind, &host);
    Ok(match kind {
        Kind::GitHub => Arc::new(GitHub::new(repo, token())?),
        Kind::GitLab => Arc::new(GitLab::new(repo, token)),
    })
}

/// Follow cursors until there are no more pages or enough items. `fetch`
/// returns a page and the cursor of the next one.
pub fn paginate<T>(
    fetch: impl FnMut(Option<String>) -> Result<(Vec<T>, Option<String>)>,
) -> Result<Vec<T>> {
    paginate_up_to(LIMIT, fetch)
}

pub fn paginate_up_to<T>(
    limit: usize,
    mut fetch: impl FnMut(Option<String>) -> Result<(Vec<T>, Option<String>)>,
) -> Result<Vec<T>> {
    let mut items = vec![];
    let mut after = None;
    loop {
        let (page, next) = fetch(after)?;
        items.extend(page);
        if next.is_none() || items.len() >= limit {
            items.truncate(limit);
            return Ok(items);
        }
        after = next;
    }
}

// ---------- repo detection ----------

/// Run a command and return its stdout, or its stderr as the error.
pub fn run(cmd: &mut Command) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("failed to run {:?}", cmd.get_program()))?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

#[derive(Debug, PartialEq)]
struct RemoteUrl {
    host: String,
    path: String,
    ssh: bool,
}

/// Split up a remote URL (ssh, scp-style or http).
fn parse_url(url: &str) -> Option<RemoteUrl> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://").unwrap_or(("scp", url));
    let ssh = !matches!(scheme, "http" | "https");
    let (authority, path) = if scheme == "scp" {
        rest.split_once(':')?
    } else {
        rest.split_once('/')?
    };
    if authority.contains('/') {
        return None;
    }
    let authority = authority.rsplit('@').next()?;
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    let mut host = host.to_lowercase();
    if host.is_empty() || host.starts_with('-') {
        return None;
    }
    let mut path = path.to_string();
    if !port.is_empty() {
        if port.parse::<u16>().is_err() {
            // ssh://git@host:owner/repo, a common mix-up of the two syntaxes
            path = format!("{port}/{path}");
        } else if scheme == "https" && port != "443" {
            // An ssh port says nothing about where the API is; an https one does.
            host = format!("{host}:{port}");
        }
    }
    Some(RemoteUrl { host, path, ssh })
}

/// Which forge a host runs, if it's a public one or the user has told us.
fn known_kind(host: &str, hosts: &Hosts) -> Option<Kind> {
    if host == "github.com" || host.ends_with(".ghe.com") {
        Some(Kind::GitHub)
    } else if host == "gitlab.com" || hosts.gitlab.iter().any(|h| h == host) {
        Some(Kind::GitLab)
    } else if hosts.github.iter().any(|h| h == host) {
        Some(Kind::GitHub)
    } else {
        None
    }
}

/// Which forge a host runs, going by its name if need be.
fn kind_of(host: &str, hosts: &Hosts) -> Option<Kind> {
    if let Some(kind) = known_kind(host, hosts) {
        Some(kind)
    } else if host.contains("gitlab") {
        Some(Kind::GitLab)
    } else if host.contains("github") {
        Some(Kind::GitHub)
    } else {
        None
    }
}

/// Look up what an alias in the user's ssh config really points at.
fn ssh_hostname(alias: &str) -> Option<String> {
    let out = run(Command::new("ssh").args(["-G", alias])).ok()?;
    out.lines()
        .find_map(|l| l.strip_prefix("hostname "))
        .map(|h| h.trim().to_lowercase())
}

fn resolve(
    url: &str,
    hosts: &Hosts,
    ssh_hostname: impl Fn(&str) -> Option<String>,
) -> Option<Repo> {
    let RemoteUrl {
        mut host,
        path,
        ssh,
    } = parse_url(url)?;
    // It could be an alias from the ssh config, like `github.com-work`. But the
    // config may also map a perfectly good name to, say, an IP address.
    if ssh
        && known_kind(&host, hosts).is_none()
        && let Some(real) = ssh_hostname(&host)
        && kind_of(&real, hosts).is_some()
    {
        host = real;
    }
    // Where github.com and gitlab.com offer ssh over port 443.
    let host = match host.as_str() {
        "ssh.github.com" => "github.com".into(),
        "altssh.gitlab.com" => "gitlab.com".into(),
        _ => host,
    };
    let kind = kind_of(&host, hosts)?;
    Some(Repo {
        kind,
        host,
        path: repo_path(kind, &path)?,
    })
}

/// Clean up the path from a URL, dropping anything after the repo itself.
fn repo_path(kind: Kind, path: &str) -> Option<String> {
    let path = match kind {
        Kind::GitLab => path.split("/-/").next()?,
        Kind::GitHub => path,
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts: Vec<&str> = path.split('/').collect();
    if kind == Kind::GitHub {
        parts.truncate(2);
    }
    if parts.len() < 2 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(parts.join("/"))
}

/// The current directory's git remotes that we know how to talk to, as
/// (name, repo). `upstream` comes first, then `origin`, then the others.
pub fn remotes() -> Vec<(String, Repo)> {
    let out = run(Command::new("git").arg("remote")).unwrap_or_default();
    let mut names: Vec<&str> = out.lines().map(str::trim).collect();
    names.sort_by_key(|n| match *n {
        "upstream" => 0,
        "origin" => 1,
        _ => 2,
    });
    let hosts = Hosts::load();
    names
        .into_iter()
        .filter_map(|name| {
            let url = run(Command::new("git").args(["remote", "get-url", name])).ok()?;
            Some((name.to_string(), resolve(&url, &hosts, ssh_hostname)?))
        })
        .collect()
}

pub fn detect_repo() -> Result<Repo> {
    remotes().into_iter().next().map(|(_, r)| r).ok_or_else(|| {
        anyhow!(
            "no GitHub or GitLab remote found for the current directory (try --repo owner/name). \
             For a self-hosted instance, log in with gh or glab, or set GH_HOST or GITLAB_HOST"
        )
    })
}

/// Parse a `--repo` argument: `owner/name` (on github.com), `host/owner/name`
/// or a URL.
pub fn parse_repo_arg(arg: &str) -> Result<Repo> {
    parse_repo(arg, &Hosts::load())
}

fn parse_repo(arg: &str, hosts: &Hosts) -> Result<Repo> {
    let is_url = arg.contains("://") || arg.contains('@');
    let first = arg.split('/').next().unwrap_or_default();
    let url = if is_url {
        arg.to_string()
    } else if arg.matches('/').count() >= 2 && first.contains(['.', ':']) {
        format!("https://{arg}")
    } else if arg.matches('/').count() == 1 {
        format!("https://github.com/{arg}")
    } else {
        bail!("repo must be owner/name or host/owner/name, got {arg}");
    };
    resolve(&url, hosts, ssh_hostname).ok_or_else(|| {
        anyhow!(
            "can't tell whether {arg} is on GitHub or GitLab (set GH_HOST or GITLAB_HOST to its host)"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Hosts {
        Hosts {
            github: vec!["code.corp.example".into()],
            gitlab: vec!["git.example.org".into(), "git.example.org:8443".into()],
        }
    }

    fn resolved(url: &str) -> Option<(Kind, String, String)> {
        let alias = |h: &str| match h {
            "work" | "github.com-work" => Some("github.com".to_string()),
            "altssh" => Some("altssh.gitlab.com".to_string()),
            "git.example.org" | "gitlab.example.com" => Some("10.0.0.5".to_string()),
            _ => None,
        };
        resolve(url, &hosts(), alias).map(|r| (r.kind, r.host, r.path))
    }

    #[test]
    fn resolves_remote_urls() {
        use Kind::*;
        for (url, kind, host, path) in [
            ("git@github.com:o/r.git", GitHub, "github.com", "o/r"),
            ("ssh://git@github.com/o/r.git", GitHub, "github.com", "o/r"),
            (
                "  ssh://git@github.com:o/r.git\n",
                GitHub,
                "github.com",
                "o/r",
            ),
            (
                "ssh://git@ssh.github.com:443/o/r",
                GitHub,
                "github.com",
                "o/r",
            ),
            ("https://github.com/o/r", GitHub, "github.com", "o/r"),
            (
                "https://tok@GitHub.com/o/r.git/",
                GitHub,
                "github.com",
                "o/r",
            ),
            (
                "https://github.com/o/r/tree/main",
                GitHub,
                "github.com",
                "o/r",
            ),
            ("git@work:o/r.git", GitHub, "github.com", "o/r"),
            ("git@github.com-work:o/r", GitHub, "github.com", "o/r"),
            ("git@altssh:o/r", GitLab, "gitlab.com", "o/r"),
            (
                "git@code.corp.example:o/r",
                GitHub,
                "code.corp.example",
                "o/r",
            ),
            ("git@gitlab.com:g/r.git", GitLab, "gitlab.com", "g/r"),
            (
                "https://gitlab.com/g/s/r.git",
                GitLab,
                "gitlab.com",
                "g/s/r",
            ),
            (
                "https://gitlab.com/g/s/r/-/merge_requests/3",
                GitLab,
                "gitlab.com",
                "g/s/r",
            ),
            (
                "ssh://git@gitlab.example.com:2222/g/r.git",
                GitLab,
                "gitlab.example.com",
                "g/r",
            ),
            ("git@git.example.org:g/r", GitLab, "git.example.org", "g/r"),
            (
                "https://git.example.org:8443/g/r",
                GitLab,
                "git.example.org:8443",
                "g/r",
            ),
        ] {
            assert_eq!(
                resolved(url),
                Some((kind, host.to_string(), path.to_string())),
                "{url}"
            );
        }
        for url in [
            "",
            "/srv/git/repo.git",
            "./a:b/c",
            "file:///srv/github.com/o/r",
            "https://github.com/owner",
            "https://github.com//repo",
            "git@bitbucket.org:o/r.git",
            "git@-oProxyCommand=x:o/github",
        ] {
            assert_eq!(resolved(url), None, "{url}");
        }
    }

    #[test]
    fn parses_repo_arguments() {
        let parse = |s: &str| parse_repo(s, &hosts()).map(|r| (r.kind, r.host, r.path));
        let gh = |p: &str| (Kind::GitHub, "github.com".to_string(), p.to_string());
        let gl = |p: &str| (Kind::GitLab, "gitlab.com".to_string(), p.to_string());
        assert_eq!(parse("o/r").unwrap(), gh("o/r"));
        assert_eq!(parse("github.com/o/r").unwrap(), gh("o/r"));
        assert_eq!(parse("https://github.com/o/r").unwrap(), gh("o/r"));
        assert_eq!(parse("gitlab.com/g/s/r").unwrap(), gl("g/s/r"));
        assert_eq!(parse("git@gitlab.com:g/r.git").unwrap(), gl("g/r"));
        for bad in ["nope", "g/s/r", "example.com/o/r", ""] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn paginates_up_to_the_limit() {
        let mut seen = vec![];
        let items = paginate(|after| {
            seen.push(after.clone());
            Ok(match after.as_deref() {
                None => (vec![1, 2], Some("a".into())),
                _ => (vec![3], None),
            })
        })
        .unwrap();
        assert_eq!(items, vec![1, 2, 3]);
        assert_eq!(seen, vec![None, Some("a".to_string())]);

        let mut calls = 0;
        let items = paginate(|_| {
            calls += 1;
            Ok((vec![0; 150], Some("more".into())))
        })
        .unwrap();
        assert_eq!((items.len(), calls), (LIMIT, 2));
        assert!(paginate::<u8>(|_| bail!("no")).is_err());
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
    fn icons_are_ascii_and_square() {
        for k in [Kind::GitHub, Kind::GitLab] {
            for l in k.icon() {
                assert!(l.is_ascii() && l.len() == 7, "{l:?}");
            }
        }
    }

    #[test]
    fn run_reports_stdout_and_stderr() {
        let out = run(Command::new("sh").args(["-c", "echo hi"])).unwrap();
        assert_eq!(out, "hi\n");
        let err = run(Command::new("sh").args(["-c", "echo boom >&2; exit 1"])).unwrap_err();
        assert_eq!(err.to_string(), "boom");
        assert!(run(&mut Command::new("/nonexistent/binary")).is_err());
    }
}
