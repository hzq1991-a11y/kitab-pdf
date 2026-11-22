//! HEP archive reader for the kitab PDF engine.
//!
//! This crate is the Rust counterpart of HEPR's `hepReader`: it parses the container
//! (v1-v4), decodes chunk codecs, and exposes the scene sections this engine draws.
//! Specs: `pdf/specs/02-hep-container.md` (container) and `03-hep-scene.md` (sections).
//!
//! ```no_run
//! let bytes = std::fs::read("doc.hep").unwrap();
//! let file = kitab_hep::HepFile::parse(&bytes).unwrap();
//! let scene = kitab_hep::scene::DecodedScene::load(&file).unwrap();
//! println!("{} pages, {:?}", scene.manifest.scene.page_count, scene.draw_runs.map(|r| r.runs.len()));
//! ```
//!
//! Invariants this crate guarantees:
//! - no `unsafe`, no panics on hostile input (every failure is a [`HepError`]);
//! - the container index is validated before any payload is touched;
//! - every payload is CRC-checked before it is decoded into a section;
//! - section decoders consume their payload exactly (trailing bytes are an error);
//! - decoded counts are cross-checked against `manifest.json`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod codec;
pub mod container;
pub mod error;
pub mod scene;
pub mod varint;

pub use container::{CHUNK_RECORD_LEN, Chunk, Entry, HEADER_LEN, HepFile, MAX_VERSION};
pub use error::HepError;
