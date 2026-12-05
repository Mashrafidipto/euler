//! Euler: A modal, buffer-centric TUI file manager inspired by oil.nvim.

pub mod app;
pub mod buffer;
pub mod config;
pub mod engine;
pub mod input;
pub mod ui;

use anyhow::Result;
use app::App;
use config::Config;
use std::path::PathBuf;
use ui::Terminal;

/// CLI help text printed when `-h` or `--help` is passed.
pub const HELP: &str = r#"Euler: A buffer-centric TUI file manager inspired by oil.nvim

Usage:
    euler [PATH] or el [PATH]   Open directory (default: current directory)
    euler --new [PATH]          Allow launching a nested Euler inside a subshell
    euler -h, --help            Show this help message
    euler -v, --version         Show version

Keybindings (Normal Mode):
    h                   Navigate to parent directory (..)
    l                   Enter directory / open file in $EDITOR
    <Enter>             Enter directory / open file in xdg-open
    j, k                Move cursor down / up (Arrow keys disabled)
    w, e, b             Jump word forward / end of word / backward
    0, $                Jump to start / end of filename
    f/F/t/T<c>, n/N     Find / till character on line and repeat (most recent / or f/F)
    /, n, N             Live active-pane filter (glob e.g. *.md or name part), next / prev, Esc clear
    zk                  Flash jump labels across visible columns
    gf / gd / gs        Recursive fuzzy find files / folders / all (:find [q])
    v, V, Ctrl-v        Visual mode / Visual Line / Multicursor (w/e/v/i/a/I/A/d/c/r/x/D/C)
    i, a, I, A          Insert before / after / start / end of filename
    o, O                Insert line below / above (trailing / creates dir)
    dd, D, x            Delete line (move/trash) / to end of line / single char
    cw, C, cc, r        Change word / to end of line / whole line / replace char
    yy, p, P            Yank / paste below (after) / paste above (before)
    u, Ctrl-r           Undo / Redo buffer edits or FS transactions
    g.                  Toggle hidden files (dotfiles, visible by default)
    gx                  Open item with xdg-open
    go                  Open item in a user-specified program
    gt                  Open interactive shell in active directory
    Ctrl-q              Close active :e split group without quitting Euler
    :!<cmd>, :sh        Run shell command / interactive shell
    :e [folder]         Open folder (or cursor folder) in split pane group (up to 4)
    :close[!] [n], :bd  Close active or numbered split group (! force discard)
    :d, :diff           Preview pending diff and changes without committing
    :w, :w!, :wq, :x    Save changes (! skips confirm) / Save and quit
    :h, :set [no]cul    Open scrollable cheatsheet / Toggle cursorline
    :q, :q!             Quit / Force quit
"#;

/// Parsed CLI action derived from command-line arguments.
#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    /// Print CLI help and exit.
    Help,
    /// Print package version and exit.
    Version,
    /// Launch the interactive TUI rooted at `path` (or current directory).
    Launch {
        path: Option<PathBuf>,
        allow_nested: bool,
    },
}

/// Parse command-line flags (`-h`/`--help`, `-v`/`--version`, `--new`) and optional target path.
fn parse_cli_args(args: &[String]) -> CliAction {
    let mut allow_nested = false;
    let mut path: Option<PathBuf> = None;

    for arg in args.iter().skip(1) {
        match arg.as_str() {
            "-h" | "--help" => return CliAction::Help,
            "-v" | "--version" => return CliAction::Version,
            "--new" => allow_nested = true,
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            _ => {}
        }
    }

    CliAction::Launch { path, allow_nested }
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

/// Parse CLI arguments, enforce the `EULER_LEVEL` nesting guard, load configuration,
/// initialize raw terminal state, and run the main event loop.
pub fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();

    let (target_dir, allow_nested) = match parse_cli_args(&args) {
        CliAction::Help => {
            println!("{}", HELP);
            return Ok(());
        }
        CliAction::Version => {
            println!("Euler version {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliAction::Launch { path, allow_nested } => {
            let dir = path
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            (dir, allow_nested)
        }
    };

    let env_level = std::env::var("EULER_LEVEL").ok();
    if let Some(msg) = nesting_guard_message(env_level.as_deref(), allow_nested) {
        eprintln!("{}", msg);
        return Ok(());
    }

    let (config, config_warning) = Config::load_with_warning();
    let mut terminal = Terminal::init()?;
    let mut app = App::new(&target_dir, config)?;
    if let Some(warn) = config_warning {
        app.set_status(warn);
    }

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
            parse_cli_args(&s(&["el", "--new", "/tmp"])),
            CliAction::Launch {
                path: Some(PathBuf::from("/tmp")),
                allow_nested: true,
            }
        );
        assert_eq!(
            parse_cli_args(&s(&["el", "/tmp"])),
            CliAction::Launch {
                path: Some(PathBuf::from("/tmp")),
                allow_nested: false,
            }
        );

        assert_eq!(nesting_guard_message(None, false), None);
        assert_eq!(nesting_guard_message(Some("0"), false), None);
        assert_eq!(nesting_guard_message(Some("1"), true), None);
        let msg = nesting_guard_message(Some("2"), false).unwrap();
        assert!(msg.contains("Already inside Euler (level 2)"));
    }
}
