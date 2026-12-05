# Planned Features & Design History

This page consolidates the remaining unimplemented specifications and design background merged from the original `plan.md` and `planed_keywords.md` documents. For currently implemented behavior, refer to [Keybindings and Modes](./Keybindings-and-Modes.md), [Configuration](./Configuration.md), and [Architecture](./Architecture.md).

---

## Planned Commands, Motions & Operations

The following items from the original keyword spec and [todo.md](../todo.md) are **not yet implemented**:

| Item | Category | Planned Behavior |
| :--- | :--- | :--- |
| **`ciw`** | Text Editing | Change inner word under cursor (currently `cw` is implemented) |
| **`:e [path]` / `:edit [path]`** | Command Mode | Navigate directly to `[path]` (currently `:e` reloads the active directory) |
| **`:cd [path]`** | Command Mode | Change root/active directory to `[path]` (default `$HOME`) |
| **`:trash`** | Command Mode | Open the XDG Trash directory (`$XDG_DATA_HOME/Trash/files`) in a buffer |
| **Symlink creation** | Filesystem | Dedicated buffer syntax or command for creating symbolic links (`todo.md` item 18, deferred) |

---

## Planned `config.yaml` Settings

These configuration keys appeared in early planning (`planed_keywords.md`), though `Config` ([src/config.rs](../src/config.rs)) currently ignores unknown YAML keys without error:

| Planned Key | Type | Planned Default | Notes |
| :--- | :--- | :--- | :--- |
| **`auto_save_on_nav`** | `boolean` | `false` | Prompt to save automatically when navigating across directories |
| **`columns`** | `list` | `["icon", "permissions", "size", "mtime"]` | Extra metadata columns displayed alongside filenames |
| **`line_numbers`** | `string` | `"relative"` | Toggle between `"relative"`, `"absolute"`, and `"none"` (currently fixed absolute line numbers) |
| **`theme`** | `string` | `"default"` | Select or customize color palettes (currently uses `Theme::default()` in [src/ui/theme.rs](../src/ui/theme.rs)) |

---

## Design Evolution (from `plan.md`)

Euler started from a 7-phase implementation plan inspired by `oil.nvim` and `mini.files`:
1. **Terminal UI:** Originally planned with `ratatui`, later implemented directly over `crossterm` with a 64 KiB `BufWriter` in [src/ui/terminal.rs](../src/ui/terminal.rs) for low-latency multi-column rendering.
2. **Directory & Trash:** Originally planned with `walkdir` and the `trash` crate, later implemented using `std::fs` and a built-in XDG Trash writer (`$XDG_DATA_HOME/Trash` / `~/.local/share/Trash`) in [src/engine/executor.rs](../src/engine/executor.rs).
3. **Configuration:** Originally drafted as `config.toml`, implemented as YAML (`~/.config/euler/config.yaml` / `.yml`) via `serde_yaml` in [src/config.rs](../src/config.rs).
4. **Beyond the original plan:** Added 4-column `mini.files`-style sliding navigation with files-first directory sorting, cross-column `Move`/`Copy` reconciliation with automatic failure rollback, archive extraction/compression/conversion ([src/engine/archive.rs](../src/engine/archive.rs)), `:!<cmd>`/`gt` subshells with `EULER_LEVEL`, screen-wide `/pattern` search (with Unicode case-folding), `zk` Flash labels, `gf`/`gd`/`gs`/`:find` `.gitignore`-aware recursive fuzzy finder (`FindSession`), inline `f`/`F`/`t`/`T` motions, char-wise `v` + line-wise `V` Visual modes, `Ctrl-v` Multicursor & live `MultiInsert`, and `:d` pending-diff preview.
