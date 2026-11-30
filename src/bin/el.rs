//! Short-name `el` alias binary entrypoint for Euler.

/// Launch the Euler TUI file manager using the shared library entrypoint.
fn main() -> anyhow::Result<()> {
    euler::run()
}
