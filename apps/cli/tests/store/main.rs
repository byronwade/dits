//! Behaviour of the storage core through its public library interface.
//!
//! Every test runs on real files in a temporary directory. Tests that make sure
//! something is *refused* also check that nothing changed.

mod bisect;
mod capture;
mod indexed;
mod ingest;
mod mp4;
mod operations;
mod reader;
mod recipe;
mod restore;
#[cfg(target_os = "linux")]
mod sparse_scan;
mod state;
mod support;
mod worktree;
