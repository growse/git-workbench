# git-workbench

[![CI](https://github.com/growse/git-workbench/actions/workflows/ci.yml/badge.svg)](https://github.com/growse/git-workbench/actions/workflows/ci.yml)

A terminal UI for browsing the pull requests (or merge requests) and issues of the GitHub or GitLab repo you're in. You can read them, filter them, merge PRs and check out PR branches without going to the browser.

![git-workbench demo](docs/demo.avif)

<sub>Recorded with [asciinema](https://asciinema.org); `asciinema play docs/demo.cast` plays the original.</sub>

## Features

- Supports GitHub and GitLab, including self-hosted instances, and detects which one you're using. On GitLab you get MRs, `!123` and a different icon; below, "PR" means either.
- Works out the repo from your git remotes (`upstream`, then `origin`, then any other GitHub or GitLab remote), or takes `-R owner/repo`.
- Separate tabs for PRs, issues and CI: GitHub Actions runs, or GitLab pipelines.
  The CI tab reloads itself every 15 seconds while something on it is still running.
- PRs show state, CI result, review decision, diff size and whether there are merge conflicts.
- A preview pane with the selected item's details and its description rendered from markdown, including tables, code blocks, task lists and GitHub alerts. HTML comments left over from PR templates are hidden.
- Merge with `m`, choosing merge, squash or (on GitHub) rebase. It warns you first if the PR is a draft, has conflicts or has failing checks.
- Rebase a PR's branch onto its base with `u`.
- Select several rows with `space` (or all visible rows with `a`), and `m`, `u` and `o` then act on all of them. Merges run one after another so they don't trip over each other on the base branch.
- `b` exits and checks out the selected PR's branch.
- Filter by title, author, label or number with `/`, and switch between open, merged, closed and all with `s`.
- Loading and merging happen in the background, so the UI doesn't freeze while waiting on the network.

## Requirements

- `git`, and a token (see [Authentication](#authentication)).
- A terminal with truecolor support.

## Install

```sh
cargo install git-workbench
```

Or from source:

```sh
git clone https://github.com/growse/git-workbench
cd git-workbench
cargo install --path .
```

## Authentication

If you've logged in with [`gh`](https://cli.github.com/) or [`glab`](https://gitlab.com/gitlab-org/cli), that login is used, whether it's saved in a config file or the system keyring. The tools themselves aren't run and don't need to be installed. `glab`'s browser logins expire after a couple of hours; running any `glab` command that uses the API renews them.

Otherwise, set an environment variable. These take precedence over saved logins:

| Host                     | Variables                                  |
| ------------------------ | ------------------------------------------ |
| github.com               | `GH_TOKEN` or `GITHUB_TOKEN`               |
| GitHub Enterprise Server | `GH_HOST` and `GH_ENTERPRISE_TOKEN`        |
| gitlab.com               | `GITLAB_TOKEN`                             |
| Self-hosted GitLab       | `GITLAB_HOST` and `GITLAB_TOKEN`           |

Tokens are only sent to the host they're for. Public GitLab projects can be browsed without one.

A self-hosted instance is recognised if you've logged in to it, if it's named in `GH_HOST` or `GITLAB_HOST`, or if its hostname contains `github` or `gitlab`.

## Usage

```sh
cd some/clone
git-workbench
```

Or point it at any repo explicitly:

```sh
git-workbench -R owner/repo                  # on github.com
git-workbench -R gitlab.com/group/subgroup/repo
```

### Keys

| Key                        | Action                                         |
| -------------------------- | ---------------------------------------------- |
| `j` / `k`, `↓` / `↑`       | Move selection                                 |
| `g` / `G`                  | Jump to top / bottom                           |
| `PgUp` / `PgDn`            | Move 10 rows                                   |
| `Tab`, `h` / `l`, `1`–`3`  | Switch between PRs, issues and CI             |
| `space`                    | Select / deselect the row and move down        |
| `a`                        | Select / deselect all visible rows             |
| `o`                        | Open in browser                                |
| `m`                        | Merge PR (then `m` merge, `s` squash, `r` rebase (GitHub only), `Esc` cancel) |
| `u`                        | Rebase PR branch onto its base (then `u` to confirm) |
| `b`                        | Check out the PR's branch locally and quit     |
| `/`                        | Filter by title, author, label or `#number`    |
| `s`                        | Cycle state filter (open / merged / closed / all; for CI, all / running / failed / success) |
| `Enter` / `p`              | Toggle the preview pane                        |
| `J` / `K`                  | Scroll the preview                             |
| `r` / `R`                  | Refresh current tab / everything               |
| `?`                        | Help                                           |
| `Esc`                      | Clear selection, then filter, then quit        |
| `q`                        | Quit                                           |

### Notes

- Up to 200 items are loaded per tab.
- Review decision, CI status and mergeability are only fetched for open PRs. They're slow to compute and don't matter much once a PR is closed.
- With rows selected, `o`, `m` and `u` act on all of them (even ones hidden by the filter), and the confirmation lists what will be changed. Without a selection they act on the highlighted row. `b` always uses the highlighted row.
- On GitLab, whether merging creates a merge commit or fast-forwards is a project setting, and `m` also respects the MR's own squash setting.
- Quitting while something is being merged or rebased waits for it to finish. Quit again to leave immediately.
- `b` runs `git` after the TUI exits, so it needs to be run from a clone of the repo. It will refuse if uncommitted changes are in the way. Branches from forks track the PR itself, so you can pull updates but not push to the fork.

## Development

```sh
just run      # run it (args pass through: just run -R owner/repo)
just test     # tests + clippy
just coverage # test coverage report (--html or --open for an HTML report)
just build    # release build
```

## License

[Apache 2.0](LICENSE)
