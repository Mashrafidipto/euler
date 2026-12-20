# Architecture

Euler uses a decoupled **State–Action–View** design inspired by [oil.nvim](https://github.com/stevearc/oil.nvim) (**edit your filesystem like a normal text buffer**) and **mini.files** (multi-column side-by-side browsing). Instead of a separate TUI widget crate, it renders directly on `crossterm` via an atomic per-frame synchronized ANSI buffer.

> **Design Note:** Early planning (`plan.md`) envisioned `ratatui`, `walkdir`, `trash`, and `config.toml`. The production codebase replaced those with direct `crossterm` rendering, `std::fs` directory loading, a built-in XDG Trash implementation, and YAML configuration (`config.yaml`). See [Planned Features](./Planned-Features.md) for the historical roadmap.

---

## Dependencies ([Cargo.toml](../Cargo.toml))

| Crate | Purpose |
| :--- | :--- |
| `crossterm` (`0.28.1`) | Raw terminal mode, alternate screen, keyboard/resize events, styled output |
| `natord` (`1.0.9`) | Natural version sorting (`2.txt` before `10.txt`) |
| `serde` / `serde_yaml` (`1.0` / `0.9.34`) | Loading `~/.config/euler/config.yaml` and `~/.config/euler/bookmarks.yaml` |
| `anyhow` (`1.0`) | Error propagation and context |
| `ignore` (`0.4`) | Parallel `.gitignore`-aware recursive file/folder search (`FindSession`) |

---

## Module Structure

```
src/
├── main.rs               # `euler` binary entrypoint -> euler::run()
├── bin/el.rs             # `el` short-name binary entrypoint -> euler::run()
├── lib.rs                # CLI arg parsing (-h/--help, -v/--version, --new, --, [PATH...]), Config/App/Terminal bootstrap
├── app.rs                # App controller: multi-column state, input dispatch, undo/redo, openers
├── bookmarks.rs          # Bookmarks struct, BookmarkTab, separated YAML persistence (bookmarks.yaml)
├── config.rs             # Config struct and YAML/XDG loader
├── buffer/
│   ├── mod.rs
│   ├── line.rs           # BufferLine, EntryId, FileType, ItemMeta
│   ├── filter.rs         # Live '/' glob/substring filter & match-part ranking
│   └── dir_buffer.rs     # DirectoryBuffer: disk loading (files before folders), baseline snapshot, dirty check, line edits
├── engine/
│   ├── mod.rs
│   ├── archive.rs        # Archive format detection, extraction (with encrypted TTY prompt), compression
│   ├── diff.rs           # compute_diff_actions, finalize_plan_actions, FsAction, FsPlan, cycle staging & DAG sort
│   ├── executor.rs       # execute_plan_with_terminal, PartialExecutionError rollback, EXDEV fallback, XDG Trash
│   ├── finder.rs         # FindSession parallel ignore-aware walker & fuzzy scorer
│   └── undo.rs           # UndoAction (CreatedFile, CreatedDir, Copied, Renamed, Extracted, Compressed, ConvertedArchive, Trashed)
├── input/
│   ├── mod.rs
│   ├── mode.rs           # Mode enum (18 interactive modes), BookmarkTab, FileProperties, FlashMatch
│   └── motions.rs        # Vim word motions (w/e/b), f/F/t/T char-find, Multicursor & Visual range helpers
└── ui/
    ├── mod.rs
    ├── terminal.rs       # Terminal raw-mode lifecycle & synchronized atomic frame rendering engine
    └── theme.rs          # Theme color definitions
tests/
└── diff_test.rs          # Integration tests for diffing, cycles, collisions, and execution
```

---

## Data & Control Flow

```
  Keyboard / Resize Event (crossterm::event::read)
          │
          ▼
     App::handle_key  ──(drops arrow keys if config.disable_arrow_keys)──▶  Mode Handler
          │                                                                      │
          │                                                    mutates DirectoryBuffer / App
          ▼                                                                      │
  App::collect_all_diffs (:d / :w / :wq)                                         │
          │  ├─ runs engine::compute_diff_actions per dirty DirectoryBuffer      │
          │  ├─ cancels Delete matched by cross-column Move/Rename/Archive       │
          │  └─ runs finalize_plan_actions (collisions, cycles, DAG sort)        │
          ▼                                                                      │
  DiffModal (:d) / ArchiveChoiceModal / ConfirmModal (deletions & confirm_diff)  │
          │                                                                      │
          ▼                                                                      │
  engine::execute_plan_with_terminal                                             │
          │  ├─ executes topologically ordered plan (or rolls back on error)     │
          │  └─ returns Vec<UndoAction> pushed to App::undo_history              │
          ▼                                                                      ▼
  Terminal::render (header, up to 4 DirectoryBuffers, status bar, command/error bar, modals)
```

---

## Event Loop & Async Error Reporting

In `App::run` ([src/app.rs](../src/app.rs)):
- Rendering is **event-driven** (`needs_render` flag) rather than polling at a fixed frame rate.
- Poll timeout is `60s` while idle, or capped by the remaining 4-second `status_msg` lifetime (`50ms` while `FindSession` is scanning), redrawing only on actual state changes or status expiry.
- Detached external openers (`xdg-open`, GUI apps launched via `go`) run on a background waiter thread and send any non-zero exit status or `stderr` failure back to the UI loop over an `std::sync::mpsc` channel (`opener_tx` / `opener_rx`), which is drained before every render.
- Interactive terminal programs (`$EDITOR`, `vim`, `nvim`, `less`, etc.) call `Terminal::suspend()`, run with inherited stdio, restore raw mode + alternate screen via `Terminal::resume()`, and call `App::reload_clean_columns()` to refresh clean panes and child previews.
