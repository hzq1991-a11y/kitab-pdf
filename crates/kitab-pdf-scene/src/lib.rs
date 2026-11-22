//! PDF -> scene compiler (placeholder for P2).
//!
//! This crate will implement `hayro_interpret::Device` and turn the command stream into
//! a `kitab_core`-shaped scene, following `pdf/specs/06-device-scene.md`. It is empty on
//! purpose right now: P1 draws HEP archives only, and the shared scene model lands with
//! `pdf/specs/09-scene-model.md`.

#![forbid(unsafe_code)]
#![deny(missing_docs)]

/// Marker for the crate's eventual entry point; removed once the compiler lands.
pub const PENDING_P2: &str = "kitab-pdf-scene is filled in during P2 (spec 06)";
