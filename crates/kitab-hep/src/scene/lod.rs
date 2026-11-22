//! LOD indexes (`lod-vector/index.json`, `lod-text/index.json`).
//!
//! LOD sections are *caches*: HEPR rebuilds them when missing and the reader only
//! warns on failure (`readHepLod`). Our engine takes the same view the renderer
//! derives its own levels from the scene (spec 09 `RenderPlan`), so this module parses
//! and validates the index documents (versions, counts, file names) but deliberately
//! does not decode the residual payloads. Decoding them is only useful if we ever want
//! to compare our LOD against HEPR's, which is a P3 quality task.
//!
//! ```text
//! lod-vector/index.json  { lod: { vector: {version, file, literals, levels, pointRecipes} } }
//! lod-text/index.json    { lod: { text: {version, textEncoding, counts, runs, clusters, pages} } }
//! ```
//!
//! Version rules (from `hepLod.js` / `hepLodEncoding.js`):
//! - vector: 1..=5; `5` requires `pointRecipes`, `<5` forbids it, `>=3` requires
//!   `tileIndexes == "rebuild"`;
//! - text: 1..=3; `3` requires `textEncoding == "predictive"`.

use crate::error::HepError;
use serde::Deserialize;

/// `manifest.lod` entry for one LOD kind.
#[derive(Debug, Clone, Deserialize)]
pub struct LodRef {
    /// Index format version.
    #[serde(default)]
    pub version: u32,
    /// Entry name of the index JSON.
    #[serde(default)]
    pub file: String,
}

/// `manifest.lod`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LodManifest {
    /// Vector LOD index.
    #[serde(default)]
    pub vector: Option<LodRef>,
    /// Text LOD index.
    #[serde(default)]
    pub text: Option<LodRef>,
}

/// A packed column set referenced by a LOD index (`{array, file, length}`).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LodColumnSet {
    /// Element type: `u32`, `f32` or `f64`.
    #[serde(default, rename = "array")]
    pub element: String,
    /// Entry name of the payload.
    #[serde(default)]
    pub file: String,
    /// Element count.
    #[serde(default)]
    pub length: u32,
}

/// One vector LOD level.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VectorLevel {
    /// Number of records at this level.
    #[serde(default)]
    pub records: u32,
}

/// Literal columns of a vector LOD index.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct VectorLiterals {
    /// Canonical segment count.
    #[serde(default, rename = "segmentCount")]
    pub segment_count: u32,
    /// Endpoint column set.
    #[serde(default)]
    pub endpoints: Option<LodColumnSet>,
    /// Primitive metadata column set.
    #[serde(default, rename = "primitiveMeta")]
    pub primitive_meta: Option<LodColumnSet>,
    /// Primitive bounds column set.
    #[serde(default, rename = "primitiveBounds")]
    pub primitive_bounds: Option<LodColumnSet>,
    /// Style column set.
    #[serde(default)]
    pub styles: Option<LodColumnSet>,
}

/// `lod-vector/index.json` (only the validated subset).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LodVectorIndex {
    /// Format version (1..=5), when the index repeats it.
    #[serde(default)]
    pub version: Option<u32>,
    /// Entry name, when the index repeats it.
    #[serde(default)]
    pub file: Option<String>,
    /// `rebuild` for version >= 3.
    #[serde(default, rename = "tileIndexes")]
    pub tile_indexes: Option<String>,
    /// Literal record payloads.
    #[serde(default)]
    pub literals: Option<VectorLiterals>,
    /// Level descriptors.
    #[serde(default)]
    pub levels: Vec<VectorLevel>,
    /// Point recipes, version 5 only.
    #[serde(default, rename = "pointRecipes")]
    pub point_recipes: Option<serde_json::Value>,
}

/// One LOD text node column set.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TextNodeColumns {
    /// Node count.
    #[serde(default)]
    pub count: u32,
    /// Encoded columns (a separate `.bin` entry, not inlined).
    #[serde(default)]
    pub columns: Option<LodColumnSet>,
}

/// `lod-text/index.json` (only the validated subset).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LodTextIndex {
    /// Format version (1..=3), when the document repeats it.
    #[serde(default)]
    pub version: Option<u32>,
    /// `predictive` for version 3.
    #[serde(default, rename = "textEncoding")]
    pub text_encoding: Option<String>,
    /// Exact instance count; must equal the scene's text instance count.
    #[serde(default, rename = "exactInstanceCount")]
    pub exact_instance_count: u32,
    /// Coarse instance count.
    #[serde(default, rename = "coarseInstanceCount")]
    pub coarse_instance_count: u32,
    /// Exact + coarse.
    #[serde(default, rename = "combinedInstanceCount")]
    pub combined_instance_count: u32,
    /// Must equal the scene's glyph count.
    #[serde(default, rename = "solidGlyphIndex")]
    pub solid_glyph_index: u32,
    /// Run nodes.
    #[serde(default)]
    pub runs: Option<TextNodeColumns>,
    /// Cluster nodes.
    #[serde(default)]
    pub clusters: Option<TextNodeColumns>,
    /// Page nodes.
    #[serde(default)]
    pub pages: Option<TextNodeColumns>,
    /// Coarse instance `a` columns.
    #[serde(default, rename = "coarseInstanceA")]
    pub coarse_instance_a: Option<LodColumnSet>,
    /// Coarse instance `b` columns.
    #[serde(default, rename = "coarseInstanceB")]
    pub coarse_instance_b: Option<LodColumnSet>,
    /// Coarse instance `c` columns.
    #[serde(default, rename = "coarseInstanceC")]
    pub coarse_instance_c: Option<LodColumnSet>,
}

/// Validated LOD indexes of one document.
#[derive(Debug, Clone, Default)]
pub struct Lod {
    /// Vector LOD index, when present.
    pub vector: Option<LodVectorIndex>,
    /// Text LOD index, when present.
    pub text: Option<LodTextIndex>,
}

impl Lod {
    /// Parse and validate the LOD indexes referenced by `manifest`.
    pub fn load(
        file: &crate::container::HepFile<'_>,
        manifest: &crate::scene::Manifest,
    ) -> Result<Option<Self>, HepError> {
        let Some(lod) = &manifest.lod else {
            return Ok(None);
        };
        let mut out = Lod::default();
        if let Some(reference) = &lod.vector {
            let bytes = file.read(&reference.file)?;
            let index: LodVectorIndex = parse_json(&bytes, "lod-vector/index.json")?;
            validate_vector(&index, reference.version)?;
            out.vector = Some(index);
        }
        if let Some(reference) = &lod.text {
            let bytes = file.read(&reference.file)?;
            let index: LodTextIndex = parse_json(&bytes, "lod-text/index.json")?;
            validate_text(&index, manifest, reference.version)?;
            out.text = Some(index);
        }
        Ok(Some(out))
    }
}

fn invalid(section: &'static str, detail: impl Into<String>) -> HepError {
    HepError::InvalidValue {
        section,
        detail: detail.into(),
    }
}

fn parse_json<T: for<'de> Deserialize<'de>>(
    bytes: &[u8],
    what: &'static str,
) -> Result<T, HepError> {
    let text = std::str::from_utf8(bytes).map_err(|e| invalid(what, format!("not UTF-8: {e}")))?;
    serde_json::from_str(text).map_err(|e| invalid(what, e.to_string()))
}

fn validate_vector(index: &LodVectorIndex, declared_version: u32) -> Result<(), HepError> {
    let section = "lod-vector/index.json";
    let version = index.version.unwrap_or(declared_version);
    if !(1..=5).contains(&version) {
        return Err(invalid(section, format!("version {version} outside 1..=5")));
    }
    if let Some(file) = &index.file {
        if file != "lod-vector/index.json" {
            return Err(invalid(section, format!("file is {file:?}")));
        }
    }
    if version >= 3 && index.tile_indexes.as_deref() != Some("rebuild") {
        return Err(invalid(
            section,
            "version >= 3 requires tileIndexes == \"rebuild\"",
        ));
    }
    if version == 5 && index.point_recipes.is_none() {
        return Err(invalid(section, "version 5 requires pointRecipes"));
    }
    if version < 5 && index.point_recipes.is_some() {
        return Err(invalid(section, "pointRecipes before version 5"));
    }
    if let Some(literals) = &index.literals {
        if literals.segment_count > 0x3fff_ffff {
            return Err(invalid(section, "segmentCount exceeds 0x3fffffff"));
        }
    }
    Ok(())
}

fn validate_text(
    index: &LodTextIndex,
    manifest: &crate::scene::Manifest,
    declared_version: u32,
) -> Result<(), HepError> {
    let section = "lod-text/index.json";
    let version = index.version.unwrap_or(declared_version);
    if !(1..=3).contains(&version) {
        return Err(invalid(section, format!("version {version} outside 1..=3")));
    }
    if version == 3 && index.text_encoding.as_deref() != Some("predictive") {
        return Err(invalid(
            section,
            "version 3 requires textEncoding == \"predictive\"",
        ));
    }
    let declared = manifest.text_instances.as_ref().map_or(0, |t| t.count);
    if index.exact_instance_count != declared {
        return Err(invalid(
            section,
            format!(
                "exactInstanceCount {} != {} instances",
                index.exact_instance_count, declared
            ),
        ));
    }
    if index.coarse_instance_count > index.exact_instance_count {
        return Err(invalid(
            section,
            "coarseInstanceCount exceeds exactInstanceCount",
        ));
    }
    if index.combined_instance_count != index.exact_instance_count + index.coarse_instance_count {
        return Err(invalid(section, "combinedInstanceCount != exact + coarse"));
    }
    if index.solid_glyph_index != manifest.scene.text_glyph_count {
        return Err(invalid(
            section,
            format!(
                "solidGlyphIndex {} != {} glyphs",
                index.solid_glyph_index, manifest.scene.text_glyph_count
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_vector_version_rules() {
        let mut index = LodVectorIndex {
            version: Some(5),
            file: None,
            tile_indexes: Some("rebuild".into()),
            ..Default::default()
        };
        assert!(validate_vector(&index, 5).is_err(), "v5 without recipes");
        index.point_recipes = Some(serde_json::json!({}));
        assert!(validate_vector(&index, 5).is_ok());
        let mut four = LodVectorIndex {
            version: Some(4),
            ..Default::default()
        };
        assert!(
            validate_vector(&four, 4).is_err(),
            "v4 requires tileIndexes"
        );
        four.tile_indexes = Some("rebuild".into());
        assert!(validate_vector(&four, 4).is_ok());
        four.point_recipes = Some(serde_json::json!({}));
        assert!(validate_vector(&four, 4).is_err(), "recipes before v5");
    }

    #[test]
    fn rejects_text_count_mismatch() {
        let mut manifest = crate::scene::Manifest::default();
        manifest.scene.text_glyph_count = 76;
        manifest.text_instances = Some(crate::scene::manifest::TextInstancesDesc {
            positions_file: "p".into(),
            glyph_index_file: "g".into(),
            glyph_index_format: "u16".into(),
            count: 100,
            position_column_byte_lengths: [0, 0, 0],
        });
        let good = LodTextIndex {
            version: Some(3),
            text_encoding: Some("predictive".into()),
            exact_instance_count: 100,
            coarse_instance_count: 5,
            combined_instance_count: 105,
            solid_glyph_index: 76,
            ..Default::default()
        };
        assert!(validate_text(&good, &manifest, 3).is_ok());
        let bad = LodTextIndex {
            exact_instance_count: 99,
            ..good.clone()
        };
        assert!(validate_text(&bad, &manifest, 3).is_err());
        let bad = LodTextIndex {
            combined_instance_count: 100,
            ..good.clone()
        };
        assert!(validate_text(&bad, &manifest, 3).is_err());
        let bad = LodTextIndex {
            solid_glyph_index: 77,
            ..good
        };
        assert!(validate_text(&bad, &manifest, 3).is_err());
    }
}
