//! What people see when they use the everyday commands: exit codes, messages,
//! and the state a command leaves behind.
//!
//! The storage core has its own tests in `tests/store`. These run the real
//! program.

mod branches;
mod conflicts;
mod files;
mod history;
mod looks;
mod safety;
mod support;
mod working_trees;
