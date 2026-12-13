//! Checking out a PR's branch with plain git.

use crate::forge::{self, PullRequest, Repo, run};
use anyhow::{Result, bail};
use std::path::Path;
use std::process::Command;

pub fn checkout(repo: &Repo, pr: &PullRequest) -> Result<()> {
    let remote = forge::remotes()
        .into_iter()
        .find(|(_, r)| r.host == repo.host && r.path.eq_ignore_ascii_case(&repo.path))
        .map(|(name, _)| name);
    let url = format!("https://{}/{}.git", repo.host, repo.path);
    checkout_in(Path::new("."), repo, pr, remote.as_deref(), &url)
}

fn checkout_in(
    dir: &Path,
    repo: &Repo,
    pr: &PullRequest,
    remote: Option<&str>,
    url: &str,
) -> Result<()> {
    let git = || {
        let mut c = Command::new("git");
        c.arg("-C").arg(dir);
        c
    };
    // Let git talk to the terminal, for progress and credential prompts.
    let show = |args: &[&str]| -> Result<()> {
        if !git().args(args).status()?.success() {
            bail!("git {} failed", args[0]);
        }
        Ok(())
    };
    let quiet = |args: &[&str]| run(git().args(args));
    let exists = |branch: &str| {
        let name = format!("refs/heads/{branch}");
        quiet(&["show-ref", "--verify", "--quiet", &name]).is_ok()
    };

    let head = pr.head_ref_name.as_str();
    // The name comes from the server; don't let it pass for an option.
    if head.starts_with('-') || quiet(&["check-ref-format", "--branch", head]).is_err() {
        bail!("unusable branch name {head:?}");
    }

    // A branch in this repo: track it, so pushing and pulling just work.
    // Once a PR is closed its branch may well be gone.
    if let Some(remote) = remote
        && !pr.is_cross_repository
        && pr.state == "OPEN"
    {
        let tracking = format!("refs/remotes/{remote}/{head}");
        show(&["fetch", remote, &format!("+refs/heads/{head}:{tracking}")])?;
        return if exists(head) {
            show(&["switch", head])?;
            show(&["merge", "--ff-only", &tracking])
        } else {
            // Not `--track`, which refuses branches that the remote isn't
            // configured to fetch, as in a shallow or single-branch clone.
            show(&["switch", "-c", head, "--no-track", &tracking])?;
            let merge = format!("refs/heads/{head}");
            show(&["config", &format!("branch.{head}.remote"), remote])?;
            show(&["config", &format!("branch.{head}.merge"), &merge])
        };
    }

    // Otherwise use the ref the host keeps for the PR. Its branch name might
    // already mean something else here (a fork's `main`, say), in which case
    // fall back to one of our own.
    let source = remote.unwrap_or(url);
    let pr_ref = repo.kind.head_ref(pr.number);
    let is_ours = |branch: &str| {
        quiet(&["config", &format!("branch.{branch}.merge")]).is_ok_and(|m| m.trim() == pr_ref)
    };
    // Branches that haven't been checked out here yet count as taken too.
    let on_a_remote = || {
        let pattern = format!("refs/remotes/*/{head}");
        quiet(&["for-each-ref", &pattern]).is_ok_and(|refs| !refs.trim().is_empty())
    };
    let taken = || exists(head) || head == pr.base_ref_name || on_a_remote();
    let branch = if is_ours(head) || !taken() {
        head.to_string()
    } else {
        format!("{}-{}", repo.kind.short().to_lowercase(), pr.number)
    };
    show(&["fetch", source, &pr_ref])?;
    if exists(&branch) {
        show(&["switch", &branch])?;
        show(&["merge", "--ff-only", "FETCH_HEAD"])
    } else {
        show(&["switch", "-c", &branch, "FETCH_HEAD"])?;
        // So that `git pull` fetches updates to the PR.
        show(&["config", &format!("branch.{branch}.remote"), source])?;
        show(&["config", &format!("branch.{branch}.merge"), &pr_ref])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::fixtures::pr;
    use crate::forge::Kind;
    use std::path::PathBuf;

    struct Sandbox(PathBuf);

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    impl Sandbox {
        /// An upstream with a `feature` branch and PR/MR refs, and a clone.
        fn new(name: &str) -> Self {
            let dir = format!("git-workbench-{name}-{}", std::process::id());
            let s = Sandbox(std::env::temp_dir().join(dir));
            std::fs::create_dir_all(s.0.join("up")).unwrap();
            s.git("up", &["init", "-q", "-b", "main"]);
            s.commit("up", "base");
            s.git("up", &["switch", "-q", "-c", "feature"]);
            s.commit("up", "feature work");
            s.git("up", &["switch", "-q", "--detach"]);
            s.commit("up", "fork work");
            for r in ["refs/pull/5/head", "refs/merge-requests/5/head"] {
                s.git("up", &["update-ref", r, "HEAD"]);
            }
            s.git("up", &["switch", "-q", "main"]);
            s.git(".", &["clone", "-q", "up", "work"]);
            s
        }

        fn git(&self, dir: &str, args: &[&str]) -> String {
            let mut c = Command::new("git");
            c.arg("-C").arg(self.0.join(dir));
            c.args(["-c", "user.name=t", "-c", "user.email=t@example.com"]);
            c.args(["-c", "commit.gpgsign=false"]);
            run(c.args(args)).unwrap().trim().to_string()
        }

        fn commit(&self, dir: &str, msg: &str) {
            self.git(dir, &["commit", "-q", "--allow-empty", "-m", msg]);
        }

        fn checkout(&self, kind: Kind, pr: &PullRequest) -> Result<()> {
            let repo = Repo {
                kind,
                host: "example.com".into(),
                path: "o/r".into(),
            };
            checkout_in(&self.0.join("work"), &repo, pr, Some("origin"), "unused")
        }

        /// The current branch, its upstream ref and its last commit.
        fn state(&self) -> (String, String, String) {
            let branch = self.git("work", &["branch", "--show-current"]);
            let merge = self.git("work", &["config", &format!("branch.{branch}.merge")]);
            (
                branch,
                merge,
                self.git("work", &["log", "-1", "--format=%s"]),
            )
        }
    }

    fn state(a: &str, b: &str, c: &str) -> (String, String, String) {
        (a.into(), b.into(), c.into())
    }

    #[test]
    fn same_repo_branches_are_tracked() {
        let s = Sandbox::new("same");
        let p = pr(5, "t");
        s.checkout(Kind::GitHub, &p).unwrap();
        assert_eq!(
            s.state(),
            state("feature", "refs/heads/feature", "feature work")
        );

        // again, after someone pushed
        s.git("up", &["switch", "-q", "feature"]);
        s.commit("up", "more");
        s.git("work", &["switch", "-q", "main"]);
        s.checkout(Kind::GitHub, &p).unwrap();
        assert_eq!(s.state(), state("feature", "refs/heads/feature", "more"));
    }

    #[test]
    fn forks_use_the_pr_ref() {
        let s = Sandbox::new("fork");
        let mut p = pr(5, "t");
        p.is_cross_repository = true;
        p.head_ref_name = "theirs".into();
        let mr_ref = "refs/merge-requests/5/head";
        s.checkout(Kind::GitLab, &p).unwrap();
        assert_eq!(s.state(), state("theirs", mr_ref, "fork work"));
        s.checkout(Kind::GitLab, &p).unwrap();
        assert_eq!(s.state().0, "theirs");

        // a fork's main mustn't end up in ours
        p.head_ref_name = "main".into();
        s.checkout(Kind::GitHub, &p).unwrap();
        assert_eq!(s.state(), state("pr-5", "refs/pull/5/head", "fork work"));
        assert_eq!(s.git("work", &["log", "-1", "--format=%s", "main"]), "base");
    }

    #[test]
    fn single_branch_clones() {
        let s = Sandbox::new("single");
        std::fs::remove_dir_all(s.0.join("work")).unwrap();
        s.git(".", &["clone", "-q", "--single-branch", "up", "work"]);
        s.checkout(Kind::GitHub, &pr(5, "t")).unwrap();
        assert_eq!(
            s.state(),
            state("feature", "refs/heads/feature", "feature work")
        );
        assert_eq!(
            s.git("work", &["config", "branch.feature.remote"]),
            "origin"
        );
    }

    #[test]
    fn forks_dont_take_the_names_of_remote_branches() {
        let s = Sandbox::new("taken");
        let mut p = pr(5, "t");
        p.is_cross_repository = true;
        assert_eq!(p.head_ref_name, "feature", "which origin has as well");
        s.checkout(Kind::GitHub, &p).unwrap();
        assert_eq!(s.state(), state("pr-5", "refs/pull/5/head", "fork work"));
    }

    #[test]
    fn rejects_hostile_branch_names() {
        let s = Sandbox::new("hostile");
        for name in ["--orphan", "a..b", ""] {
            let mut p = pr(5, "t");
            p.head_ref_name = name.into();
            assert!(s.checkout(Kind::GitHub, &p).is_err(), "{name}");
        }
    }
}
