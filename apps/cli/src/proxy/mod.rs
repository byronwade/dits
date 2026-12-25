//! Proxy generation and management (Phase 6).
//!
//! This module provides functionality for generating lightweight proxy files
//! from high-resolution video assets. Proxies enable editing workflows over
//! slow network connections while maintaining frame-accurate timecode.
//!
//! Key features:
//! - FFmpeg-based proxy generation (1080p, 720p)
//! - Timecode preservation for NLE compatibility
//! - Thumbnail and sprite generation
//! - Isolated checkout views for cached proxies

mod config;
mod generator;
mod store;
mod variant;

pub use config::{ProxyCodec, ProxyConfig, ProxyResolution};
pub use generator::{GenerationError, ProxyGenerator, ProxyResult};
pub use store::ProxyStore;
pub use variant::{ProxyVariant, VariantType};
