//! What people see when they use the everyday commands: exit codes, messages,
//! and the state a command leaves behind.
//!
//! The storage core has its own tests in `tests/store`. These run the real
//! program.

mod branches;
mod combine;
mod conflicts;
mod files;
mod footprint;
mod history;
mod looks;
mod mp4_stream;
mod provenance;
mod safety;
mod support;
mod working_trees;
