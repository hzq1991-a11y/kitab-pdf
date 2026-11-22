//! Oracle tests for the paint-graph decoder.
//!
//! The fixtures are produced by HEPR's own encoder (`encodeScenePaintGraphForStorage`),
//! so these tests check our reader against the *writer*, not against our own idea of
//! the format. Regenerate with
//! `node pdf/spike/tools/gen_paintgraph.mjs pdf/spike/fixtures`.

use kitab_hep::scene::paint_graph::{BlendMode, MaskSubtype, PaintGraph, PaintNode};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/fixtures")
        .join(name);
    if !path.is_file() {
        eprintln!("skipping: {} is missing", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap())
}

fn draw_run(node: &PaintNode) -> u32 {
    match node {
        PaintNode::Draw {
            run,
            optional_content,
        } => {
            assert!(optional_content.is_none());
            *run
        }
        other => panic!("expected a draw node, got {other:?}"),
    }
}

#[test]
fn group_with_bounds_and_alpha_is_shape() {
    let Some(bytes) = fixture("paint-graph-group.bin") else {
        return;
    };
    let graph = PaintGraph::parse(&bytes).unwrap();
    assert_eq!(graph.roots.len(), 2);
    assert_eq!(draw_run(&graph.roots[0]), 0);
    let PaintNode::Group(group) = &graph.roots[1] else {
        panic!("expected group")
    };
    assert!((group.alpha - 0.5).abs() < 1e-12);
    assert_eq!(group.blend, BlendMode::Multiply);
    assert!(group.isolated);
    assert!(!group.knockout);
    assert_eq!(group.alpha_is_shape, Some(true));
    let bounds = group.bounds.expect("bounds");
    assert_eq!(
        (bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y),
        (1.0, 2.0, 30.0, 40.0)
    );
    let runs: Vec<u32> = group.children.iter().map(draw_run).collect();
    assert_eq!(runs, [1, 3]);
}

#[test]
fn luminosity_soft_mask_with_transfer_and_backdrop() {
    let Some(bytes) = fixture("paint-graph-mask.bin") else {
        return;
    };
    let graph = PaintGraph::parse(&bytes).unwrap();
    let PaintNode::Group(group) = &graph.roots[0] else {
        panic!("expected group")
    };
    assert!((group.alpha - 0.75).abs() < 1e-12);
    assert_eq!(group.blend, BlendMode::Screen);
    assert!(group.knockout);
    assert!(!group.isolated);
    let mask = group.soft_mask.as_ref().expect("soft mask");
    assert_eq!(mask.subtype, MaskSubtype::Luminosity);
    assert_eq!(mask.transfer, vec![0.0, 0.25, 0.5, 1.0]);
    let backdrop = mask.backdrop.expect("backdrop");
    assert!((backdrop[0] - 0.1).abs() < 1e-12);
    assert!((backdrop[1] - 0.2).abs() < 1e-12);
    assert!((backdrop[2] - 0.3).abs() < 1e-12);
    assert_eq!(mask.children.len(), 1);
    assert_eq!(draw_run(&mask.children[0]), 0);
    assert_eq!(draw_run(&group.children[0]), 1);
}

#[test]
fn consecutive_identical_groups_decode_as_repeated_group() {
    let Some(bytes) = fixture("paint-graph-repeat.bin") else {
        return;
    };
    // The writer compresses three identical groups into one repeated-group node.
    assert!(
        bytes.len() < 24,
        "expected the compact repeated form, got {} bytes",
        bytes.len()
    );
    let graph = PaintGraph::parse(&bytes).unwrap();
    assert_eq!(graph.roots.len(), 3);
    let runs: Vec<u32> = graph
        .roots
        .iter()
        .map(|node| match node {
            PaintNode::Group(group) => {
                assert_eq!(group.children.len(), 1);
                draw_run(&group.children[0])
            }
            other => panic!("expected group, got {other:?}"),
        })
        .collect();
    assert_eq!(runs, [5, 6, 7]);
    assert_eq!(graph.node_count(), 6);
    assert_eq!(graph.depth(), 2);
}

#[test]
fn fixtures_are_written_compact() {
    // Guards the generator: a byte count that explodes means the encoder stopped
    // using the delta/repeat forms and the oracle would silently become trivial.
    for (name, limit) in [
        ("paint-graph-group.bin", 64),
        ("paint-graph-mask.bin", 80),
        ("paint-graph-repeat.bin", 24),
    ] {
        if let Some(bytes) = fixture(name) {
            assert!(bytes.len() <= limit, "{name} grew to {} bytes", bytes.len());
        }
    }
}

#[test]
fn fixture_dir_is_optional() {
    // A clean checkout without the spike directory must still build and pass.
    let path: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/fixtures");
    if !path.is_dir() {
        eprintln!("no fixture directory at {}", path.display());
    }
}
