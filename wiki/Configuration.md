# Configuration

Euler loads configuration from:
1. `$XDG_CONFIG_HOME/euler/config.yaml` (if `XDG_CONFIG_HOME` is set and non-empty), or
2. `$HOME/.config/euler/config.yaml`
*(Falls back to `config.yml` in the same directory if `config.yaml` does not exist.)*

Partial configuration files, empty files, and comment-only files are supported: any omitted key falls back to `Config::default()` ([src/config.rs](../src/config.rs)). If the file exists but cannot be read or contains invalid YAML/types, Euler uses `Config::default()` and displays the error in the status bar on startup. Unknown keys (such as planned fields listed in [Planned Features](./Planned-Features.md)) are safely ignored.

---

## `config.yaml` Options

```yaml
# Show dotfiles (entries starting with '.') on launch (toggleable with g.)
show_hidden: true

# Prompt with ConfirmModal on :w / :wq when deletions are present
confirm_diff: true

# Move deleted items to XDG Trash (true) or unlink permanently (false)
trash_deletes: true

# Put files before folders, using natural version ordering within each group (e.g. "2.txt" before "10.txt")
natural_sort: true

# Terminal editor command for `l` on files.
# Default reads $EDITOR, then $VISUAL; if empty, falls back to `opener` (xdg-open).
default_editor: "nvim"

# Detached system opener used by <Enter>, `gx`, and empty `default_editor` fallback
opener: "xdg-open"

# Ignore Up/Down/Left/Right arrow keys across all modes
disable_arrow_keys: true

# Highlight the active cursor line (toggleable at runtime with :set [no]cursorline)
cursorline: true
```

---

## Default Editor Resolution

When `config.yaml` omits `default_editor` (or leaves `default_editor` empty/`null`; the YAML alias `editor` is also accepted):
1. Checks `$EDITOR` (ignoring empty/whitespace-only values).
2. Falls back to `$VISUAL` (ignoring empty/whitespace-only values).
3. Defaults to `""` (empty string) — **not** a hardcoded editor.

When opening a file (or `.`) with `l`:
- If `default_editor` resolves to empty, Euler falls back to `config.opener` (`xdg-open`).
- When an editor is configured, Euler expands leading `~/`, checks `$PATH` (plus `~/.local/share/bob/nvim-bin`, `~/.local/bin`, `~/.cargo/bin`), maps `"neovim"` to `"nvim"` if no `neovim` executable exists, and shows an explicit `Error:` status if the binary still cannot be found instead of silently opening `xdg-open`.

---

## Runtime Toggles

| Trigger | Effect |
| :--- | :--- |
| `g.` (Normal mode) | Toggles `show_hidden` and reloads all clean columns |
| `m` (Normal mode) | Toggles the selected folder (or `.`) or file in `~/.config/euler/bookmarks.yaml` |
| `:set cursorline` / `:set cul` | Enables active cursor line highlighting |
| `:set nocursorline` / `:set nocul` | Disables active cursor line highlighting |

---

## Bookmarks (`bookmarks.yaml`)

Folder and file bookmarks are stored separately in `~/.config/euler/bookmarks.yaml` (or `$XDG_CONFIG_HOME/euler/bookmarks.yaml`) using two lists:

```yaml
folders:
  - /home/user/Projects/euler
files:
  - /home/user/notes/todo.md
```

Use `m` in Normal mode to toggle a bookmark, and `gb` or `:bm` to open the separated Bookmark Menu (`Tab`/`1`/`2` to switch `[Folders]` / `[Files]`, `Enter` for pane/parent-dir navigation, `gx` for `opener`, `l` for `$EDITOR`, and `dd` to delete).

---

## UI Colors (`Theme`)

Defined in [src/ui/theme.rs](../src/ui/theme.rs):
- Directories (`📁 `): `Cyan`
- Files (`📄 `): `White`
- Archives (`📦 `): `Yellow`
- Symlinks (`🔗 `): `Magenta`
- Dotfiles: `DarkGrey`
- Active cursor character: `Black` on `Yellow` (bold)
- Cursorline background: `AnsiValue(240)`
- Inactive column breadcrumb row: `AnsiValue(236)`
- Diff modal badges: `Green` (create), `Yellow` (rename), `Cyan` (move), `Red` (delete)
