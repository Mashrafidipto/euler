# Euler Wiki

Welcome to the documentation wiki for **Euler** (`v1.0.1`), a **Linux-only**, modal, buffer-centric terminal file manager written in Rust.

> **Platform Support:** Euler targets **Linux only** (relies on `xdg-open`, the XDG Trash specification at `$XDG_DATA_HOME/Trash` / `~/.local/share/Trash`, and Unix permissions/symlink handling).

Euler combines two core ideas:
1. **Buffer-as-Filesystem (`oil.nvim` style):** Every open directory is an editable text buffer. Renaming, creating, copying, moving, and deleting entries are done with Vim motions and committed safely with `:w`.
2. **Multi-Column Browsing (`mini.files` style):** Up to 4 directory columns are displayed side-by-side in a sliding viewport (`MAX_COLUMNS = 4`), allowing free navigation between parent and child directories without forcing saves on every move.

---

## Quick Start

### Build & Run

```bash
cargo build --release
```

Two binaries are built in `target/release/`:
- `euler` — Primary binary ([src/main.rs](../src/main.rs))
- `el` — Short alias binary ([src/bin/el.rs](../src/bin/el.rs))

```bash
# Open current working directory
euler
el

# Open a specific directory
euler ~/Projects/my-app
el ~/Projects/my-app

# CLI flags
euler --help     # -h
euler --version  # -v
```

---

## Wiki Pages

| Page | Description |
| :--- | :--- |
| **[Architecture](./Architecture.md)** | Module layout, `App` state, terminal event loop, and crate dependencies |
| **[Navigation and Columns](./Navigation-and-Columns.md)** | 4-column sliding viewport, previews, symlinks, and external openers (`l`, `Enter`, `gx`, `go`) |
| **[Keybindings and Modes](./Keybindings-and-Modes.md)** | Complete reference for all 18 modes, Vim motions, editing, and colon commands |
| **[Diff, Execution, and Undo](./Diff-Execution-and-Undo.md)** | `EntryId` tracking, multi-column diffs, cycle resolution, XDG Trash, and global undo/redo |
| **[Configuration](./Configuration.md)** | `config.yaml` schema, `bookmarks.yaml` storage, environment fallbacks, runtime `:set` options, and UI theme |
| **[Planned Features](./Planned-Features.md)** | Historical design notes (formerly `plan.md` / `planed_keywords.md`) and planned-but-unimplemented features |

> **Code Walkthrough & API Docs:** See [guide.md](../guide.md) for a guided walkthrough of how Euler works internally, or generate API docs with `cargo doc --no-deps --open`.
