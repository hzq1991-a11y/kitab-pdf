//! Scene sections of a HEP archive.
//!
//! [`DecodedScene::load`] reads `manifest.json` and the geometry sections this engine
//! needs, then cross-checks the decoded record counts against the manifest and rejects
//! mismatches (spec 03 §9). Sections that a document does not use are absent.

pub mod clip;
pub mod draw_runs;
pub mod fills;
pub mod lod;
pub mod manifest;
pub mod paint_graph;
pub mod raster_layers;
pub mod raster_pixels;
pub mod strokes;
pub mod text;

pub use clip::{ClipPath, ClipPaths, D512_SCALE, FillRule};
pub use draw_runs::{DrawRun, DrawRuns, RunKind};
pub use fills::{FillPath, Fills};
pub use lod::Lod;
pub use manifest::{Manifest, SceneManifest, SectionDesc};
pub use paint_graph::{BlendMode, Bounds, Group, MaskSubtype, PaintGraph, PaintNode, SoftMask};
pub use raster_layers::{Atlas, RasterLayer, RasterLayers, Storage};
pub use strokes::{StrokeSegment, Strokes};
pub use text::{GlyphMeta, GlyphSegments, Segment, Text, TextInstances};

use crate::container::HepFile;
use crate::error::HepError;

/// Everything this reader decodes from a HEP archive in P1.
#[derive(Debug, Clone, Default)]
pub struct DecodedScene {
    /// Parsed `manifest.json`.
    pub manifest: Manifest,
    /// Clip paths, when present.
    pub clip_paths: Option<ClipPaths>,
    /// Draw runs, when present.
    pub draw_runs: Option<DrawRuns>,
    /// Raster layers, when present.
    pub raster_layers: Option<RasterLayers>,
    /// Paint graph, when present.
    pub paint_graph: Option<PaintGraph>,
    /// Text instances and outlines, when present.
    pub text: Option<Text>,
    /// LOD indexes, when present.
    pub lod: Option<Lod>,
    /// Filled paths, when present.
    pub fills: Option<Fills>,
    /// Stroked segments, when present.
    pub strokes: Option<Strokes>,
    /// Decoded raster pixels, aligned with the raster layer list.
    pub rasters: Vec<Option<crate::scene::raster_pixels::RasterImage>>,
}

impl DecodedScene {
    /// Load the scene sections of `file` and validate them against the manifest.
    pub fn load(file: &HepFile<'_>) -> Result<Self, HepError> {
        let manifest = Manifest::parse(&file.read("manifest.json")?)?;
        let scene = &manifest.scene;

        let clip_paths = match section(scene.clip_paths.as_ref(), "geometry/clip-paths.d512") {
            Some(name) if file.entry(name).is_some() => {
                let decoded = ClipPaths::parse(&file.read(name)?)?;
                check_count(
                    "clipPaths",
                    scene.clip_paths.as_ref().and_then(|d| d.count),
                    decoded.paths.len(),
                )?;
                check_count(
                    "clipPaths.edgeCount",
                    scene.clip_paths.as_ref().and_then(|d| d.edge_count),
                    decoded.edges.len(),
                )?;
                Some(decoded)
            }
            _ => None,
        };

        let draw_runs = match section(scene.draw_runs.as_ref(), "geometry/draw-runs.varint") {
            Some(name) if file.entry(name).is_some() => {
                let decoded = DrawRuns::parse(&file.read(name)?)?;
                check_count(
                    "drawRuns",
                    scene.draw_runs.as_ref().and_then(|d| d.count),
                    decoded.runs.len(),
                )?;
                Some(decoded)
            }
            _ => None,
        };

        let paint_graph = match section(scene.paint_graph.as_ref(), "geometry/paint-graph.varint") {
            Some(name) if file.entry(name).is_some() => {
                let decoded = PaintGraph::parse(&file.read(name)?)?;
                if let Some(runs) = &draw_runs {
                    validate_run_references(&decoded, runs.runs.len())?;
                }
                Some(decoded)
            }
            _ => None,
        };

        let raster_layers = match section(
            scene.raster_layers.as_ref(),
            "geometry/raster-layers.varint",
        ) {
            Some(name) if file.entry(name).is_some() => {
                let decoded = RasterLayers::parse(&file.read(name)?)?;
                check_count(
                    "rasterLayers",
                    scene.raster_layers.as_ref().and_then(|d| d.count),
                    decoded.layers.len(),
                )?;
                check_count(
                    "rasterLayers.atlasCount",
                    scene.raster_layers.as_ref().and_then(|d| d.atlas_count),
                    decoded.atlases.len(),
                )?;
                Some(decoded)
            }
            _ => None,
        };

        let text = Text::load(file, &manifest)?;
        let lod = Lod::load(file, &manifest)?;
        let fills = Fills::load(file, &manifest)?;
        let strokes = Strokes::load(file, &manifest)?;
        let rasters = match &raster_layers {
            Some(layers) => layers.load_pixels(file)?,
            None => Vec::new(),
        };

        Ok(Self {
            manifest,
            clip_paths,
            draw_runs,
            raster_layers,
            paint_graph,
            text,
            lod,
            fills,
            strokes,
            rasters,
        })
    }

    /// Number of draw-run references in the paint graph, including nested ones.
    pub fn referenced_runs(&self) -> usize {
        fn walk(nodes: &[PaintNode]) -> usize {
            nodes
                .iter()
                .map(|node| match node {
                    PaintNode::Draw { .. } => 1,
                    PaintNode::Retained { .. } => 0,
                    PaintNode::Group(group) => {
                        walk(&group.children)
                            + group.soft_mask.as_ref().map_or(0, |m| walk(&m.children))
                    }
                })
                .sum()
        }
        self.paint_graph.as_ref().map_or(0, |g| walk(&g.roots))
    }
}

/// The manifest may name a section explicitly, but only the documented default is
/// accepted so a hostile manifest cannot redirect reads to an unexpected entry.
fn section(_desc: Option<&SectionDesc>, default: &'static str) -> Option<&'static str> {
    Some(default)
}

fn check_count(label: &'static str, declared: Option<u32>, actual: usize) -> Result<(), HepError> {
    if let Some(declared) = declared.filter(|declared| u64::from(*declared) != actual as u64) {
        return Err(HepError::InvalidValue {
            section: "manifest",
            detail: format!("{label} declares {declared} but the section holds {actual}"),
        });
    }
    Ok(())
}

fn validate_run_references(graph: &PaintGraph, run_count: usize) -> Result<(), HepError> {
    fn walk(nodes: &[PaintNode], run_count: usize) -> Result<(), HepError> {
        for node in nodes {
            match node {
                PaintNode::Draw { run, .. } => {
                    if *run as usize >= run_count {
                        return Err(HepError::InvalidValue {
                            section: "paint-graph",
                            detail: format!("draw node references run {run} of {run_count}"),
                        });
                    }
                }
                PaintNode::Retained { .. } => {}
                PaintNode::Group(group) => {
                    walk(&group.children, run_count)?;
                    if let Some(mask) = &group.soft_mask {
                        walk(&mask.children, run_count)?;
                    }
                }
            }
        }
        Ok(())
    }
    walk(&graph.roots, run_count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn sample_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/hep")
    }

    fn samples() -> Vec<PathBuf> {
        let dir = sample_dir();
        if !dir.is_dir() {
            return Vec::new();
        }
        let mut out: Vec<_> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "hep"))
            .collect();
        out.sort();
        out
    }

    #[test]
    fn decodes_every_sample_archive() {
        let files = samples();
        if files.is_empty() {
            eprintln!("skipping: no .hep samples at {}", sample_dir().display());
            return;
        }
        for path in files {
            let bytes = std::fs::read(&path).unwrap();
            let file = HepFile::parse(&bytes).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            let scene =
                DecodedScene::load(&file).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            assert!(
                scene.manifest.scene.page_count > 0,
                "{}: pageCount",
                path.display()
            );
            if let Some(clips) = &scene.clip_paths {
                for path in &clips.paths {
                    if let Some(parent) = path.parent {
                        assert!(usize::try_from(parent).unwrap() < clips.paths.len());
                    }
                }
            }
            eprintln!(
                "{}: v{} pages={} clips={:?} runs={:?} rasters={:?} paint={:?}",
                path.file_name().unwrap().to_string_lossy(),
                file.version(),
                scene.manifest.scene.page_count,
                scene.clip_paths.as_ref().map(|c| c.paths.len()),
                scene.draw_runs.as_ref().map(|r| r.runs.len()),
                scene.raster_layers.as_ref().map(|r| r.layers.len()),
                scene.paint_graph.as_ref().map(|g| g.node_count()),
            );
        }
    }
}

