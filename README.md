# git-workbench

[![CI](https://github.com/growse/git-workbench/actions/workflows/ci.yml/badge.svg)](https://github.com/growse/git-workbench/actions/workflows/ci.yml)

A terminal UI for browsing the pull requests and issues of the GitHub repo you're in. You can read them, filter them, merge PRs and check out PR branches without going to the browser.

![git-workbench demo](docs/demo.avif)

<sub>Recorded with [asciinema](https://asciinema.org); `asciinema play docs/demo.cast` plays the original.</sub>

## Features

- Works out the repo from your git remotes (`upstream`, then `origin`, then any other GitHub remote), or takes `-R owner/repo`.
- Separate tabs for PRs and issues. PRs show state, CI result, review decision, diff size and whether there are merge conflicts.
- A preview pane with the selected item's details and its description rendered from markdown, including tables, code blocks, task lists and GitHub alerts. HTML comments left over from PR templates are hidden.
- Merge with `m`, choosing merge, squash or rebase. It warns you first if the PR is a draft, has conflicts or has failing checks.
- Rebase a PR's branch onto its base with `u` (`gh pr update-branch --rebase`).
- Select several rows with `space` (or all visible rows with `a`), and `m`, `u` and `o` then act on all of them. Merges run one after another so they don't trip over each other on the base branch.
- `b` exits and runs `gh pr checkout` for the selected PR.
- Filter by title, author, label or number with `/`, and switch between open, merged, closed and all with `s`.
- Loading and merging happen in the background, so the UI doesn't freeze while waiting on GitHub.

## Requirements

- The [GitHub CLI](https://cli.github.com/) (`gh`), logged in (`gh auth login`). git-workbench uses it for all API calls, so it inherits your auth, hosts and permissions.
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

## Usage

```sh
cd some/github/clone
git-workbench
```

Or point it at any repo explicitly:

```sh
git-workbench -R owner/repo
```

### Keys

| Key                        | Action                                         |
| -------------------------- | ---------------------------------------------- |
| `j` / `k`, `↓` / `↑`       | Move selection                                 |
| `g` / `G`                  | Jump to top / bottom                           |
| `PgUp` / `PgDn`            | Move 10 rows                                   |
| `Tab`, `h` / `l`, `1` / `2` | Switch between PRs and issues                 |
| `space`                    | Select / deselect the row and move down        |
| `a`                        | Select / deselect all visible rows             |
| `o`                        | Open in browser                                |
| `m`                        | Merge PR (then `m` merge, `s` squash, `r` rebase, `Esc` cancel) |
| `u`                        | Rebase PR branch onto its base (then `u` to confirm) |
| `b`                        | Check out the PR's branch locally and quit     |
| `/`                        | Filter by title, author, label or `#number`    |
| `s`                        | Cycle state filter (open / merged / closed / all) |
| `Enter` / `p`              | Toggle the preview pane                        |
| `J` / `K`                  | Scroll the preview                             |
| `r` / `R`                  | Refresh current tab / everything               |
| `?`                        | Help                                           |
| `Esc`                      | Clear selection, then filter, then quit        |
| `q`                        | Quit                                           |

### Notes

- Up to 200 items are loaded per tab.
- Review decision, CI status and mergeability are only fetched for open PRs. They're slow for GitHub to compute and don't matter much once a PR is closed.
- With rows selected, `o`, `m` and `u` act on all of them (even ones hidden by the filter), and the confirmation lists what will be changed. Without a selection they act on the highlighted row. `b` always uses the highlighted row.
- `b` runs `gh pr checkout` after the TUI exits, so it needs to be run from a clone of the repo. `gh` will refuse if uncommitted changes are in the way.

## Development

```sh
just run      # run it (args pass through: just run -R owner/repo)
just test     # tests + clippy
just coverage # test coverage report (--html or --open for an HTML report)
just build    # release build
```

## License

[Apache 2.0](LICENSE)
