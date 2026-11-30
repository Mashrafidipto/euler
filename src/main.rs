//! Primary `euler` binary entrypoint.

/// Launch the Euler TUI file manager using the shared library entrypoint.
fn main() -> anyhow::Result<()> {
    euler::run()
}
