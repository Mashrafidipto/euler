//! Filesystem reconciliation, execution, archive handling, and undo/redo engine.

pub mod archive;
pub mod diff;
pub mod executor;
pub mod finder;
pub mod undo;

pub use archive::ArchiveFormat;
pub use diff::{
    compute_diff, compute_diff_actions, finalize_plan_actions, ArchiveResolutionChoice, FsAction,
    FsPlan,
};
pub use executor::{execute_plan, execute_plan_with_terminal, PartialExecutionError};
pub use finder::{FindEntry, FindEntryKind, FindFilter, FindMatch, FindSession};
pub use undo::UndoAction;
