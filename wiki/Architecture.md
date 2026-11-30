# Architecture

Euler uses a decoupled **State–Action–View** design built directly on `crossterm` (without a separate widget framework) and buffered ANSI output.

---

## Dependencies ([Cargo.toml](../Cargo.toml))

| Crate | Purpose |
| :--- | :--- |
| `crossterm` (`0.28.1`) | Raw terminal mode, alternate screen, keyboard/resize events, styled output |
| `natord` (`1.0.9`) | Natural version sorting (`2.txt` before `10.txt`) |
| `serde` / `serde_yaml` (`1.0` / `0.9.34`) | Loading `~/.config/euler/config.yaml` |
| `anyhow` (`1.0`) | Error propagation and context |

---

## Module Structure

```
src/
├── main.rs               # `euler` binary entrypoint -> euler::run()
├── bin/el.rs             # `el` short-name binary entrypoint -> euler::run()
├── lib.rs                # CLI arg parsing (-h, -v, [PATH]), Config/Terminal/App bootstrap
├── app.rs                # App controller: multi-column state, input dispatch, undo/redo, openers
├── config.rs             # Config struct and YAML/XDG loader
├── buffer/
│   ├── mod.rs
│   ├── line.rs           # BufferLine, EntryId, FileType, ItemMeta
│   └── dir_buffer.rs     # DirectoryBuffer: disk loading, baseline snapshot, dirty check, line edits
├── engine/
│   ├── mod.rs
│   ├── archive.rs        # Archive format detection, extraction (with encrypted TTY prompt), compression
│   ├── diff.rs           # compute_diff, FsAction, FsPlan, collision & rename cycle resolution
│   ├── executor.rs       # execute_plan_with_terminal, EXDEV fallback, XDG Trash
│   └── undo.rs           # UndoAction (revert / reapply)
├── input/
│   ├── mod.rs
│   ├── mode.rs           # Mode enum (11 interactive modes) and FlashMatch
│   └── motions.rs        # Vim word motions (w/e/b), f/F/t/T char-find, visual range helpers
└── ui/
    ├── mod.rs
    ├── terminal.rs       # Terminal raw-mode lifecycle & 64 KiB BufWriter rendering engine
    └── theme.rs          # Theme color definitions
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
  App::collect_all_diffs (:w / :wq)                                              │
          │  ├─ runs engine::compute_diff per dirty DirectoryBuffer              │
          │  └─ cancels Delete when matched by cross-column Move/Rename          │
          ▼                                                                      │
  Mode::ConfirmModal (only when deletions exist & confirm_diff == true)          │
          │                                                                      │
          ▼                                                                      │
  engine::execute_plan                                                           │
          │  ├─ applies CreateDir -> staged Renames -> Moves -> CreateFile -> Delete
          │  └─ returns Vec<UndoAction> pushed to App::undo_history              │
          ▼                                                                      ▼
  Terminal::render (header, up to 4 DirectoryBuffers, status bar, command/error bar, modals)
```

---

## Event Loop & Async Error Reporting

In `App::run` ([src/app.rs](../src/app.rs)):
- Rendering is **event-driven** (`needs_render` flag) rather than polling at a fixed frame rate.
- Poll timeout is `60s` while idle, or `150ms` while a temporary status message is active (status messages expire after `4s`).
- Detached external openers (`xdg-open`, GUI apps launched via `go`) run on a background waiter thread and send any non-zero exit status or `stderr` failure back to the UI loop over an `std::sync::mpsc` channel (`opener_tx` / `opener_rx`), which is drained before every render.
- Interactive terminal programs (`$EDITOR`, `vim`, `nvim`, `less`, etc.) call `Terminal::suspend()`, run with inherited stdio, and restore raw mode + alternate screen via `Terminal::resume()`.
