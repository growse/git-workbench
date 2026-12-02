# git-workbench 🛠️🐙

> Because alt-tabbing to a browser to see if CI went green is a lifestyle choice, and not a good one.

[![CI](https://github.com/growse/git-workbench/actions/workflows/ci.yml/badge.svg)](https://github.com/growse/git-workbench/actions/workflows/ci.yml)

A keyboard-driven terminal UI for the pull requests and issues of whatever GitHub repo you're standing in. Browse them, read them, merge them, check them out — without leaving the terminal.

![git-workbench demo](docs/demo.avif)

<sub>Recorded with [asciinema](https://asciinema.org). Prefer the real thing? `asciinema play docs/demo.cast`</sub>

## Features

- 📂 **Zero config** — run it inside a clone and it finds the repo from your `upstream` remote (falling back to `origin`, then any GitHub remote)
- 🗂️ **Two tabs** — pull requests and issues, one row each with title, author, status and age
- 🚦 **PR status at a glance** — open / draft / merged / closed, CI result (✓ ✗ ●), review decision, diff size, merge conflicts
- 👀 **Side-by-side preview** — the selected PR or issue's metadata and description, right next to the list
- 📝 **Proper markdown rendering** — box-drawn tables, code blocks, nested and task lists, quotes, GitHub `> [!WARNING]` alerts, highlighted `@mentions` and `#refs`; HTML comments from PR templates are stripped
- 🔀 **Merge from the list** — `m`, then pick merge, squash or rebase; warns you about drafts, conflicts and failing checks first, and multiple merges can run at once
- 🌿 **Check out a PR** — `b` drops you out of the TUI onto the PR's branch, ready to poke at
- 🌐 **Open in browser** — `o` for when you really do need the web UI
- 🔍 **Filter** — `/` to narrow by title, author, label or number
- 🔁 **State cycling** — `s` flips between open, merged, closed and all
- ⚡ **Never blocks** — everything is fetched in the background; the UI stays responsive while GitHub thinks about it
- 🦀 **Written in Rust** — guaranteed\* to have no bugs

<sub>\* not a guarantee</sub>

## Requirements

- The [GitHub CLI](https://cli.github.com/) (`gh`), logged in (`gh auth login`). git-workbench uses it for all API calls, so it inherits your auth, hosts and permissions.
- A terminal with truecolor support (most modern ones).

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
| `o`                        | Open in browser                                |
| `m`                        | Merge PR (then `m` merge, `s` squash, `r` rebase, `Esc` cancel) |
| `b`                        | Check out the PR's branch locally and quit     |
| `/`                        | Filter by title, author, label or `#number`    |
| `s`                        | Cycle state filter (open / merged / closed / all) |
| `Enter` / `p`              | Toggle the preview pane                        |
| `J` / `K`                  | Scroll the preview                             |
| `r` / `R`                  | Refresh current tab / everything               |
| `?`                        | Help                                           |
| `q` / `Esc`                | Quit                                           |

### Notes

- Up to 200 items are loaded per tab.
- For merged and closed PRs, review decision, CI status and mergeability aren't fetched — they're the slowest things to ask GitHub for, and rarely interesting once a PR is done.
- `b` runs `gh pr checkout` after the TUI exits, so you need to be inside a clone of the repo, and `gh` will refuse if you have uncommitted changes in the way.

## Development

```sh
just run      # run it (args pass through: just run -R owner/repo)
just test     # tests + clippy
just build    # release build
```

## License

[Apache 2.0](LICENSE)
