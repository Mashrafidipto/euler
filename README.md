# Euler 📁

There are many terminal file managers with Vim keys, yet something always felt missing. Euler is a file manager that acts like a Neovim buffer, inspired by **mini.files** and **oil.nvim**. Since I use `mini.files` heavily in my workflow, I built Euler around that style. Most of the initial codebase was AI-generated, and I am actively reading, testing, and refining it.

## Why the name Euler?

It is a play on the word *oil* and a tribute to [Leonhard Euler](https://en.wikipedia.org/wiki/Leonhard_Euler).

---

Euler is a **Linux-only**, modal, buffer-centric terminal file manager written in Rust: **edit your filesystem like a normal text buffer** across up to 4 side-by-side directory columns.

> **Platform Support:** Linux only (uses `xdg-open`, XDG Trash `~/.local/share/Trash`, and Unix filesystem/symlink semantics).

## Highlights

- **Multi-column browsing (`mini.files` style) & `:e` split folders:** Up to 4 directories or split workspace groups open side-by-side (`[4]` -> `[2, 2]` -> `[2, 1, 1]` -> `[1, 1, 1, 1]`) with free navigation (`h` / `l` / `Ctrl-h` / `Ctrl-l`) and preserved in-memory edits.
- **Buffer-as-filesystem (`oil.nvim` style):** Create (`o`, `O`, trailing `/` for dirs), rename, move (`dd` + `p`), real file/folder copy (`yy` + `p`), and delete using Vim motions.
- **Archives & compression:** Extract archives (`.zip`, `.tar.*`, `.7z`, `.rar`, `.gz`/`.xz`/`.zst`) by stripping their extension or adding `/`; compress folders/files by adding an archive extension (e.g. `folder` → `folder.zip`). Works via rename, cut, or `yy`+`p` copy, and prompts interactively for encrypted archives.
- **Terminal integration:** Run `:!<cmd>` in the active directory or open an interactive `$SHELL` with `:!`, `:sh`, or `gt` (exports `EULER_LEVEL` to prevent accidental nested `el` launches; use `--new` to override).
- **Safe commit & global undo:** `:w` reconciles cross-column diffs, stages cyclic renames, confirms deletions (`confirm_diff`), moves deleted items to XDG Trash, and supports global `u` / `Ctrl-r` undo/redo.
- **Smart openers & symlinks:** `l` opens files in `$EDITOR` (prompting `ConfirmOpenModal` for binary/PDF/non-text files, or falling back to `xdg-open` if unset), `<Enter>` / `gx` open with `xdg-open`, `go` prompts for a program, and symlinks resolve to their original target (reporting errors if broken).
- **Separated bookmarks (`m` / `gb` / `:bm`):** Bookmark folders and files separately into `~/.config/euler/bookmarks.yaml`; folder bookmarks (and file bookmarks' parent dirs) open cleanly in split panes, while file bookmarks can also be opened directly with `gx` (`xdg-open`) or `l` (`$EDITOR`).
- **Strict Vim controls:** Dotfiles visible by default (`g.` to toggle), arrow keys disabled by default, hyphen (`-`) inert.

## Build & Usage

```bash
git clone https://github.com/Mashrafidipto/euler.git
cd euler
cargo build --release
```

Builds `target/release/euler` and the short alias `target/release/el`:

```bash
euler [PATH...]        # or: el [PATH...] (open 1..=4 folders in split groups)
euler --new [PATH...]  # allow nesting inside an Euler subshell
euler --help
```

## Essential Keys

| Key | Action |
| :--- | :--- |
| `h` / `l` | Parent column / enter dir or open file in `$EDITOR` (confirms binary/PDF) |
| `<Enter>` | Enter directory or open file with `xdg-open` |
| `Ctrl-h` / `Ctrl-l` | Switch focus across visible panes (and `:e` split groups) without shifting layout |
| `Ctrl-q` | Close active `:e` split group without quitting Euler |
| `j` / `k` | Move cursor down / up |
| `w` / `e` / `b` / `f`/`F`/`t`/`T` | Word & inline character-find motions (`n` / `N` repeat) |
| `/` / `n` / `N` / `Esc` | Live active-pane filter (glob `*.md` or name part), step matches, clear filter |
| `zk` | `flash.nvim`-style jump labels across visible columns |
| `gf` / `gd` / `gs` | Recursive fuzzy find files / folders / all (`:find [query]`) |
| `i` / `a` / `o` / `O` | Edit filenames or add lines (`/` suffix creates a directory) |
| `dd` / `yy` / `p` / `v` / `V` / `Ctrl-v` | Cut, yank, paste, or char-wise / line-wise Visual, or Multicursor |
| `u` / `Ctrl-r` | Global undo / redo (buffer edits and disk commits) |
| `g.` / `gi` / `gx` / `go` / `gt` | Toggle dotfiles / file properties / `xdg-open` / open with program / shell |
| `m` / `gb` / `:bm` | Toggle folder/file bookmark (`~/.config/euler/bookmarks.yaml`) / open Bookmark Menu |
| `:e [dir]` / `:trash` / `:bd` | Open folder or Trash (`:tr`) in split group / close split (`:close!` / `:bd!`) |
| `:d` / `:w` / `:q` | Preview pending diff / save changes / quit Euler |
| `:!<cmd>` / `:sh` | Run shell command in active dir / interactive `$SHELL` |

## Configuration

Optional YAML config at `~/.config/euler/config.yaml` (or `$XDG_CONFIG_HOME/euler/config.yaml`). Partial configs are supported—any omitted key uses its default:

```yaml
show_hidden: true
confirm_diff: true
trash_deletes: true
natural_sort: true   # natural order within always files-before-folders groups
default_editor: ""   # empty falls back to $EDITOR -> $VISUAL -> opener (e.g. "nvim")
opener: "xdg-open"
disable_arrow_keys: true
cursorline: true
```

Separated folder and file bookmarks are saved automatically to `~/.config/euler/bookmarks.yaml` (or `$XDG_CONFIG_HOME/euler/bookmarks.yaml`).

## Wiki & Full Documentation

- **[Developer & Architecture Guide](guide.md)** — Walkthrough of how Euler works internally
- **[Wiki Home](wiki/Home.md)** — Overview and quick start
- **[Architecture](wiki/Architecture.md)** — Modules, event loop, and rendering pipeline
- **[Navigation and Columns](wiki/Navigation-and-Columns.md)** — 4-column sliding viewport, symlinks, and openers
- **[Keybindings and Modes](wiki/Keybindings-and-Modes.md)** — Full reference for all 18 modes and `:commands`
- **[Diff, Execution, and Undo](wiki/Diff-Execution-and-Undo.md)** — `EntryId` diffing, cycle swaps, XDG Trash, and global undo/redo
- **[Configuration](wiki/Configuration.md)** — Full `config.yaml` options, defaults, and theme
- **[Planned Features](wiki/Planned-Features.md)** — Roadmap and design history

## License

MIT License. Copyright (c) 2026 Mashrafi Dipto.
