//! # dits-core
//!
//! The pure-compute heart of Dits: content-defined chunking (FastCDC) and
//! BLAKE3 content addressing. This crate has no I/O, async, or platform
//! dependencies, so the *exact same engine* compiles to the native CLI and to
//! a `wasm32` target for the browser Playground.
//!
//! - [`hash`] — BLAKE3 content addresses ([`struct@Hash`], [`Hasher`]).
//! - [`chunk`] — FastCDC chunking ([`Chunk`], [`ChunkRef`], [`ChunkerConfig`],
//!   [`chunk_data`], [`chunk_data_with_refs`], [`stream_chunk_reader`]).
//!
//! The optional `parallel` feature adds rayon-based parallel hashing for native
//! callers; it is off by default and must not be enabled for wasm.

pub mod anchors;
pub mod assemble;
pub mod chunk;
pub mod column;
pub mod combine;
pub mod compose;
pub mod delivery;
pub mod entropy;
pub mod field_index;
pub mod hash;
pub mod jpeg;
pub mod lighting;
pub mod look;
pub mod opus;
pub mod pixels;
pub mod predict;
pub mod prores;
pub mod quantize;
pub mod range_index;
pub mod recipe;
pub mod residual;
pub mod reverse;
pub mod sample_layout;
pub mod samples;
pub mod sites;
pub mod strided;
pub mod weighted;
pub mod y4m;

pub use chunk::{
    chunk_data, chunk_data_with_refs, stream_chunk_reader, Chunk, ChunkRef, ChunkStreamError,
    ChunkerConfig, StreamChunkSummary,
};
pub use hash::{Hash, Hasher};

#[cfg(feature = "parallel")]
pub use chunk::{chunk_data_parallel, chunk_data_with_refs_parallel};
