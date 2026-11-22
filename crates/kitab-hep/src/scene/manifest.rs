//! Typed view of `manifest.json`.
//!
//! Only the fields this reader actually validates are modelled; everything else is
//! ignored so newer scene schemas keep loading (the container version is checked in
//! [`crate::container`], the scene schema version is informational here).

use crate::error::HepError;
use serde::Deserialize;

/// Descriptor for one binary section, as it appears under `scene`.
#[derive(Debug, Clone, Deserialize)]
pub struct SectionDesc {
    /// Entry name, e.g. `geometry/clip-paths.d512`.
    #[serde(default)]
    pub file: Option<String>,
    /// Number of records the section is expected to hold.
    #[serde(default)]
    pub count: Option<u32>,
    /// Clip paths only: total edge count across all paths.
    #[serde(default, rename = "edgeCount")]
    pub edge_count: Option<u32>,
    /// Raster layers only: number of atlases.
    #[serde(default, rename = "atlasCount")]
    pub atlas_count: Option<u32>,
}

/// The subset of `scene` used for validation.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SceneManifest {
    /// Number of pages in the document.
    #[serde(default, rename = "pageCount")]
    pub page_count: u32,
    /// Pages per atlas row (HEPR packs pages into a grid).
    #[serde(default, rename = "pagesPerRow")]
    pub pages_per_row: u32,
    /// Total path count (fill + stroke paths).
    #[serde(default, rename = "pathCount")]
    pub path_count: u32,
    /// Total segment count.
    #[serde(default, rename = "segmentCount")]
    pub segment_count: u32,
    /// Fill path count.
    #[serde(default, rename = "fillPathCount")]
    pub fill_path_count: u32,
    /// Fill segment count (segments across all filled paths).
    #[serde(default, rename = "fillSegmentCount")]
    pub fill_segment_count: u32,
    /// Text instance count.
    #[serde(default, rename = "textInstanceCount")]
    pub text_instance_count: u32,
    /// Text glyph count.
    #[serde(default, rename = "textGlyphCount")]
    pub text_glyph_count: u32,
    /// Image paint operations.
    #[serde(default, rename = "imagePaintOpCount")]
    pub image_paint_op_count: u32,
    /// Largest half stroke width in the document.
    #[serde(default, rename = "maxHalfWidth")]
    pub max_half_width: f64,
    /// Clip path section descriptor.
    #[serde(default, rename = "clipPaths")]
    pub clip_paths: Option<SectionDesc>,
    /// Draw run section descriptor.
    #[serde(default, rename = "drawRuns")]
    pub draw_runs: Option<SectionDesc>,
    /// Raster layer section descriptor.
    #[serde(default, rename = "rasterLayers")]
    pub raster_layers: Option<SectionDesc>,
    /// Paint graph section descriptor.
    #[serde(default, rename = "paintGraph")]
    pub paint_graph: Option<SectionDesc>,
    /// Flat `[minX, minY, maxX, maxY]` rect per page, in page space.
    #[serde(default, rename = "pageRects")]
    pub page_rects: Vec<f64>,
    /// Flat `[first, count]` primitive window per page.
    #[serde(default, rename = "pagePrimitiveRanges")]
    pub page_primitive_ranges: Vec<u32>,
    /// Flat `[first, count]` text instance window per page.
    #[serde(default, rename = "pageTextRanges")]
    pub page_text_ranges: Vec<u32>,
}

impl SceneManifest {
    /// Text instance window `[first, end)` of `page`, when the manifest lists one.
    pub fn page_text_range(&self, page: u32) -> Option<(u32, u32)> {
        let start = page as usize * 2;
        let values = self.page_text_ranges.get(start..start + 2)?;
        let first = values[0];
        Some((first, first.saturating_add(values[1])))
    }

    /// Primitive window `[first, end)` of `page`, when the manifest lists one.
    pub fn page_primitive_range(&self, page: u32) -> Option<(u32, u32)> {
        let start = page as usize * 2;
        let values = self.page_primitive_ranges.get(start..start + 2)?;
        let first = values[0];
        Some((first, first.saturating_add(values[1])))
    }
}

/// One packed texture section (`textures/*`).
#[derive(Debug, Clone, Deserialize)]
pub struct TextureDesc {
    /// Texture name, e.g. `text-instance-a`.
    pub name: String,
    /// Entry name of the payload.
    pub file: String,
    /// `interleaved` or `channel-major`.
    #[serde(default)]
    pub layout: String,
    /// Number of logical items (instances or glyphs).
    #[serde(default, rename = "logicalItemCount")]
    pub logical_item_count: u32,
    /// Components per item.
    #[serde(default)]
    pub channels: u8,
    /// `float32` or `uint8-normalized`.
    #[serde(default, rename = "componentType")]
    pub component_type: String,
    /// Whether the payload is byte-shuffled (then XOR-delta decoded).
    #[serde(default, rename = "byteShuffle")]
    pub byte_shuffle: bool,
    /// Per-channel quantization minimum (`uint16-range-delta-columns` only).
    #[serde(default, rename = "quantizationMin")]
    pub quantization_min: [f32; 4],
    /// Per-channel quantization maximum (`uint16-range-delta-columns` only).
    #[serde(default, rename = "quantizationMax")]
    pub quantization_max: [f32; 4],
    /// Byte length of each delta column (`uint16-range-delta-columns` only).
    #[serde(default, rename = "columnByteLengths")]
    pub column_byte_lengths: [u32; 4],
}

/// `manifest.strokeGeometry`.
#[derive(Debug, Clone, Deserialize)]
pub struct StrokeGeometryDesc {
    /// Entry holding the chained endpoints.
    #[serde(default, rename = "endpointsFile")]
    pub endpoints_file: String,
    /// Entry holding the bitset, style words and control points.
    #[serde(default, rename = "metaFile")]
    pub meta_file: String,
    /// Segment count.
    #[serde(default, rename = "segmentCount")]
    pub segment_count: u32,
    /// Segments that are quadratics.
    #[serde(default, rename = "curveCount")]
    pub curve_count: u32,
    /// Per-channel quantization minimum of `[startX, startY, endX, endY]`.
    #[serde(default, rename = "quantizationMin")]
    pub quantization_min: [f32; 4],
    /// Per-channel quantization maximum of `[startX, startY, endX, endY]`.
    #[serde(default, rename = "quantizationMax")]
    pub quantization_max: [f32; 4],
    /// Quantization range of the control points.
    #[serde(default, rename = "ctrlQuantizationMin")]
    pub ctrl_quantization_min: [f32; 2],
    /// Quantization range of the control points.
    #[serde(default, rename = "ctrlQuantizationMax")]
    pub ctrl_quantization_max: [f32; 2],
    /// Byte length of each endpoint column.
    #[serde(default, rename = "endpointColumnByteLengths")]
    pub endpoint_column_byte_lengths: [u32; 4],
    /// Sparse clip boxes entry, when any segment is clipped.
    #[serde(default, rename = "clipBoundsFile")]
    pub clip_bounds_file: Option<String>,
    /// Number of segments carrying a clip box.
    #[serde(default, rename = "clippedSegmentCount")]
    pub clipped_segment_count: u32,
}

/// `manifest.textInstances`.
#[derive(Debug, Clone, Deserialize)]
pub struct TextInstancesDesc {
    /// Entry holding the `e`/`f` origins.
    #[serde(default, rename = "positionsFile")]
    pub positions_file: String,
    /// Entry holding glyph indices.
    #[serde(default, rename = "glyphIndexFile")]
    pub glyph_index_file: String,
    /// `u16` or `u32`.
    #[serde(default, rename = "glyphIndexFormat")]
    pub glyph_index_format: String,
    /// Instance count.
    #[serde(default)]
    pub count: u32,
    /// Byte lengths of the three origin columns.
    #[serde(default, rename = "positionColumnByteLengths")]
    pub position_column_byte_lengths: [u32; 3],
}

/// `manifest.textGlyphSegments`.
#[derive(Debug, Clone, Deserialize)]
pub struct TextSegmentsDesc {
    /// Entry holding the outline segments.
    #[serde(default)]
    pub file: String,
    /// Segment count.
    #[serde(default, rename = "segmentCount")]
    pub segment_count: u32,
    /// Per-axis quantization minimum, in glyph design units.
    #[serde(default, rename = "quantizationMin")]
    pub quantization_min: [f32; 2],
    /// Per-axis quantization maximum, in glyph design units.
    #[serde(default, rename = "quantizationMax")]
    pub quantization_max: [f32; 2],
}

/// The whole manifest document.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Manifest {
    /// Scene schema version (9-16 today).
    #[serde(default, rename = "formatVersion")]
    pub format_version: u32,
    /// Size of the source PDF, if the archive was built from one.
    #[serde(default, rename = "sourcePdfByteLength")]
    pub source_pdf_byte_length: Option<u64>,
    /// Scene-level counts and descriptors.
    #[serde(default)]
    pub scene: SceneManifest,
    /// Packed texture sections.
    #[serde(default)]
    pub textures: Vec<TextureDesc>,
    /// Text instance descriptor.
    #[serde(default, rename = "textInstances")]
    pub text_instances: Option<TextInstancesDesc>,
    /// Text outline descriptor.
    #[serde(default, rename = "textGlyphSegments")]
    pub text_glyph_segments: Option<TextSegmentsDesc>,
    /// Stroke geometry descriptor.
    #[serde(default, rename = "strokeGeometry")]
    pub stroke_geometry: Option<StrokeGeometryDesc>,
    /// LOD index references.
    #[serde(default)]
    pub lod: Option<crate::scene::lod::LodManifest>,
}

impl Manifest {
    /// Parse `manifest.json` bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, HepError> {
        let text = std::str::from_utf8(bytes).map_err(|e| HepError::Manifest {
            detail: format!("not UTF-8: {e}"),
        })?;
        serde_json::from_str(text).map_err(|e| HepError::Manifest {
            detail: e.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_counts_and_descriptors() {
        let json = br#"{
            "formatVersion": 16,
            "sourcePdfByteLength": 60307,
            "scene": {
                "pageCount": 40,
                "pathCount": 0,
                "textGlyphCount": 71281,
                "clipPaths": {"file": "geometry/clip-paths.d512", "count": 1, "edgeCount": 4},
                "drawRuns": {"file": "geometry/draw-runs.varint", "count": 920}
            },
            "unknownFutureField": {"x": 1}
        }"#;
        let m = Manifest::parse(json).unwrap();
        assert_eq!(m.format_version, 16);
        assert_eq!(m.scene.page_count, 40);
        assert_eq!(m.scene.text_glyph_count, 71281);
        let clip = m.scene.clip_paths.unwrap();
        assert_eq!(clip.count, Some(1));
        assert_eq!(clip.edge_count, Some(4));
        assert_eq!(m.scene.draw_runs.unwrap().count, Some(920));
    }

    #[test]
    fn rejects_garbage() {
        assert!(matches!(
            Manifest::parse(b"not json"),
            Err(HepError::Manifest { .. })
        ));
        assert!(matches!(
            Manifest::parse(&[0xff, 0xfe]),
            Err(HepError::Manifest { .. })
        ));
    }
}
