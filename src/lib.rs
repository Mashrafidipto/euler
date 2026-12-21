//! Euler: A modal, buffer-centric TUI file manager inspired by oil.nvim.

pub mod app;
pub mod bookmarks;
pub mod buffer;
pub mod config;
pub mod engine;
pub mod input;
pub mod ui;

use anyhow::Result;
use app::App;
use config::Config;
use std::path::{Path, PathBuf};
use ui::Terminal;

/// Maximum number of directories opened as split groups from the command line.
const MAX_CLI_FOLDERS: usize = 4;

/// CLI help text printed when `-h` or `--help` is passed.
pub const HELP: &str = r#"Euler: A buffer-centric TUI file manager inspired by oil.nvim

Usage:
    euler [PATH...] or el [PATH...]   Open 1 to 4 directories (default: cwd; extra ignored)
    euler --new [PATH...]            Allow launching a nested Euler inside a subshell
    euler -h, --help                 Show this help message
    euler -v, --version              Show version

Keybindings (Normal Mode):
    h                   Focus left column (or load parent dir '..' at leftmost)
    l                   Enter directory / open file in editor (no-op on '.')
    <Enter>             Enter directory / open file or '.' with configured opener
    Ctrl-h / Ctrl-l     Switch focus across visible panes (incl. :e split groups)
    j, k                Move cursor down / up (Arrow keys disabled by default)
    gg / G, Ctrl-d/u    First / last entry, move down / up 10 lines
    w, e, b             Jump word forward / end of word / backward
    0, $                Jump to start / end of filename
    f/F/t/T<c>, n/N     Find / till char on line and repeat (most recent / or f/F/t/T)
    /, n, N             Live active-pane filter (glob e.g. *.md or name part), next / prev, Esc clear
    zk                  Flash jump labels in active split group
    gf / gd / gs        Recursive fuzzy find files / folders / all (:find [q])
    v, V, Ctrl-v        Visual / Visual Line / Multicursor (h/l/w/e/b/0/$/f/F/t/T/n/N/v/o/i/a/I/A/d/c/s/r/x/D/C)
    i, a, I, A          Insert before / after / start / end of filename
    o, O                Insert line below / above (trailing / creates dir)
    dd, d<m>, D, x      Cut line / delete motion (dw, d$, ...) / to end / char
    cc, c<m>, C, r      Change line / motion (cw, c$, ...) / to end / replace char
    yy, p, P            Yank / paste below (after) / paste above (before)
    u, Ctrl-r           Undo / Redo buffer edits or FS transactions
    m, gb, :bm          Toggle folder/file bookmark / Open Bookmark Menu (:bookmark[s])
    g.                  Toggle hidden files (dotfiles, visible by default)
    gi                  Show file/folder properties modal
    gx                  Open item with configured opener (default: xdg-open)
    go                  Open item in a user-specified program
    gt                  Open interactive shell in active directory
    Ctrl-q              Close active :e split group without quitting Euler
    :!<cmd>, :!, :sh    Run shell command / interactive shell (:shell)
    :e [folder], :edit  Open folder (or cursor folder) in split pane group (up to 4)
    :trash, :tr         Open XDG Trash files directory in a split pane group
    :close[!] [n], :bd  Close active or numbered split group (:clo[!] [n], ! discard)
    :d, :diff           Preview pending diff and changes without committing
    :w, :w!, :wq, :x    Save (:write; ! skips confirm except Trash/archive) / Save & quit
    :h, :set [no]cul    Open cheatsheet (:help) / Toggle cursorline (:set [no]cursorline)
    :q, :q!             Quit (:quit) / Force quit
"#;

/// Parsed CLI action derived from command-line arguments.
#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    /// Print CLI help and exit.
    Help,
    /// Print package version and exit.
    Version,
    /// Launch the interactive TUI rooted at 1..=4 directories (or current directory if empty).
    Launch {
        paths: Vec<PathBuf>,
        ignored_extra: usize,
        allow_nested: bool,
    },
}

/// Parse command-line flags (`-h`/`--help`, `-v`/`--version`, `--new`, `--`) and up to 4 target paths,
/// ignoring any extra folder arguments beyond 4.
fn parse_cli_args(args: &[String]) -> CliAction {
    let mut allow_nested = false;
    let mut end_of_flags = false;
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut ignored_extra = 0usize;

    for arg in args.iter().skip(1) {
        if !end_of_flags {
            match arg.as_str() {
                "--" => {
                    end_of_flags = true;
                    continue;
                }
                "-h" | "--help" => return CliAction::Help,
                "-v" | "--version" => return CliAction::Version,
                "--new" => {
                    allow_nested = true;
                    continue;
                }
                _ => {}
            }
        }
        if paths.len() < MAX_CLI_FOLDERS {
            paths.push(PathBuf::from(arg));
        } else {
            ignored_extra += 1;
        }
    }

    CliAction::Launch {
        paths,
        ignored_extra,
        allow_nested,
    }
}

/// Validate that a CLI target path exists, is (or links to) a readable directory, and return a clean error message otherwise.
fn validate_cli_folder(path: &Path) -> std::result::Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("cannot open folder '': path is empty".to_string());
    }
    match std::fs::symlink_metadata(path) {
        Ok(sym) if sym.file_type().is_symlink() => match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(format!("'{}' is not a directory", path.display())),
            Err(e) => {
                let msg = match std::fs::read_link(path) {
                    Ok(target) => format!(
                        "cannot open link '{}' -> '{}': {}",
                        path.display(),
                        target.display(),
                        e
                    ),
                    Err(_) => format!("cannot open link '{}': {}", path.display(), e),
                };
                return Err(msg);
            }
        },
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(format!("'{}' is not a directory", path.display())),
        Err(e) => return Err(format!("cannot open folder '{}': {}", path.display(), e)),
    }
    if let Err(e) = std::fs::read_dir(path) {
        return Err(format!("cannot open folder '{}': {}", path.display(), e));
    }
    Ok(())
}

/// Return a user-facing guard message when `EULER_LEVEL > 0` and `--new` was not passed.
fn nesting_guard_message(euler_level: Option<&str>, allow_nested: bool) -> Option<String> {
    if allow_nested {
        return None;
    }
    let level = euler_level
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)?;
    Some(format!(
        "Already inside Euler (level {}). Press Ctrl-D or type 'exit' to resume (or pass --new to nest).",
        level
    ))
}

/// Parse CLI arguments, enforce the `EULER_LEVEL` nesting guard, validate target directories,
/// load configuration, initialize raw terminal state, and run the main event loop.
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    let (target_dirs, ignored_extra, allow_nested) = match parse_cli_args(&args) {
        CliAction::Help => {
            println!("{}", HELP);
            return Ok(());
        }
        CliAction::Version => {
            println!("Euler version {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Launch {
            paths,
            ignored_extra,
            allow_nested,
        } => {
            let dirs = if paths.is_empty() {
                vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
            } else {
                paths
            };
            (dirs, ignored_extra, allow_nested)
        }
    };

    let env_level = std::env::var("EULER_LEVEL").ok();
    if let Some(msg) = nesting_guard_message(env_level.as_deref(), allow_nested) {
        eprintln!("{}", msg);
        return Ok(());
    }

    for dir in &target_dirs {
        if let Err(msg) = validate_cli_folder(dir) {
            return Err(anyhow::anyhow!(msg));
        }
    }

    let (config, config_warning) = Config::load_with_warning();
    let mut app = App::new_with_dirs(&target_dirs, config)?;
    if let Some(warn) = config_warning {
        app.set_status(warn);
    } else if ignored_extra > 0 {
        let plural = if ignored_extra == 1 { "" } else { "s" };
        app.set_status(format!(
            "Opened first {} folders (ignored {} extra argument{})",
            MAX_CLI_FOLDERS, ignored_extra, plural
        ));
    }
    let mut terminal = Terminal::init()?;

    if let Err(e) = app.run(&mut terminal) {
        let _ = terminal.restore();
        return Err(e);
    }

    terminal.restore()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cli_args_and_nesting_guard() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        assert_eq!(parse_cli_args(&s(&["el", "--help"])), CliAction::Help);
        assert_eq!(parse_cli_args(&s(&["el", "-v"])), CliAction::Version);
        assert_eq!(
            parse_cli_args(&s(&["el"])),
            CliAction::Launch {
                paths: vec![],
                ignored_extra: 0,
                allow_nested: false,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["el", "--new", "/tmp"])),
            CliAction::Launch {
                paths: vec![PathBuf::from("/tmp")],
                ignored_extra: 0,
                allow_nested: true,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["el", "a/", "b/", "c/"])),
            CliAction::Launch {
                paths: vec![
                    PathBuf::from("a/"),
                    PathBuf::from("b/"),
                    PathBuf::from("c/"),
                ],
                ignored_extra: 0,
                allow_nested: false,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["el", "a/", "b/", "c/", "d/", "e/", "f/"])),
            CliAction::Launch {
                paths: vec![
                    PathBuf::from("a/"),
                    PathBuf::from("b/"),
                    PathBuf::from("c/"),
                    PathBuf::from("d/"),
                ],
                ignored_extra: 2,
                allow_nested: false,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["el", "--new", "--", "--help", "b/"])),
            CliAction::Launch {
                paths: vec![PathBuf::from("--help"), PathBuf::from("b/")],
                ignored_extra: 0,
                allow_nested: true,
            }
        );

        assert_eq!(nesting_guard_message(None, false), None);
        assert_eq!(nesting_guard_message(Some("0"), false), None);
        assert_eq!(nesting_guard_message(Some("1"), true), None);
        let msg = nesting_guard_message(Some("2"), false).unwrap();
        assert!(msg.contains("Already inside Euler (level 2)"));
    }

    #[test]
    fn test_validate_cli_folder_rejects_invalid_targets() {
        let temp_dir =
            std::env::temp_dir().join(format!("euler_cli_validate_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let valid_dir = temp_dir.join("valid_dir");
        std::fs::create_dir_all(&valid_dir).unwrap();
        let file_path = temp_dir.join("notes.txt");
        std::fs::write(&file_path, "hi").unwrap();

        assert!(validate_cli_folder(&valid_dir).is_ok());
        assert!(validate_cli_folder(Path::new("")).is_err());

        let missing_err = validate_cli_folder(&temp_dir.join("no_such_dir")).unwrap_err();
        assert!(missing_err.contains("no_such_dir"), "got: {}", missing_err);

        let file_err = validate_cli_folder(&file_path).unwrap_err();
        assert!(file_err.contains("not a directory"), "got: {}", file_err);

        #[cfg(unix)]
        {
            let dir_link = temp_dir.join("dir_link");
            std::os::unix::fs::symlink(&valid_dir, &dir_link).unwrap();
            assert!(validate_cli_folder(&dir_link).is_ok());

            let broken_link = temp_dir.join("broken_link");
            std::os::unix::fs::symlink(temp_dir.join("ghost"), &broken_link).unwrap();
            let link_err = validate_cli_folder(&broken_link).unwrap_err();
            assert!(link_err.contains("cannot open link"), "got: {}", link_err);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
