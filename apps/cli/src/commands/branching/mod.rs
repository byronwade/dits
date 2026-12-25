//! Branching and history operations.

pub mod branch;
pub mod checkout;
pub mod cherry_pick;
pub mod merge;
mod outcome;
pub mod rebase;
pub mod reflog;
pub mod reset;
pub mod restore;
pub mod stash;
pub mod tag;

pub use branch::{branch, switch, BranchArgs};
pub use checkout::{checkout, CheckoutMode};
pub use cherry_pick::cherry_pick;
use clap::Args;
pub use merge::merge;
pub use outcome::{print_instructions, warn_if_detached};
pub use rebase::rebase;
pub use reflog::reflog;
pub use reset::{reset, ResetArgs};
pub use restore::{recover, restore, RestoreArgs};
pub use stash::stash;
pub use tag::{tag, TagSort};

/// What to do with an operation that stopped at a conflict.
#[derive(Args, Debug, Default)]
#[group(multiple = false)]
pub struct Resume {
    /// Record the resolved files and carry on
    #[arg(long = "continue")]
    pub proceed: bool,
    /// Give up and return to the state before the command
    #[arg(long)]
    pub abort:   bool,
}

/// Like [`Resume`], for operations that repeat several commits.
#[derive(Args, Debug, Default)]
#[group(multiple = false)]
pub struct ResumeSequence {
    /// Record the resolved files and carry on with the next commit
    #[arg(long = "continue")]
    pub proceed: bool,
    /// Leave out the commit that caused the conflict and carry on
    #[arg(long)]
    pub skip:    bool,
    /// Give up and return to the state before the command
    #[arg(long)]
    pub abort:   bool,
}
