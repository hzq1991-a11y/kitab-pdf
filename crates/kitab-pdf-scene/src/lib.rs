//! A neutral drawing scene compiled from a PDF page, and the hayro `Device` that builds it.
//!
//! The point of this crate is to drop the "pre-convert with the HEPR CLI" requirement: open a
//! PDF with [`hayro_syntax`], hand the page to [`SceneDevice`] through
//! `hayro_interpret`, and hand the resulting [`PageScene`] to a renderer. Nothing here
//! depends on the `.hep` container.
//!
//! Coordinates are **page pixels at scale 1, y down, origin at the top-left of the crop
//! box**: the interpreter is given `page.initial_transform(true)`, so device callbacks
//! already carry that mapping. A renderer only has to apply a uniform scale.

use kurbo::{Affine, BezPath, Rect, Shape};
use std::sync::Arc;

mod area;
mod bitmap;
pub mod census;
mod clips;
pub mod device;
pub mod diagnostics;
mod fonts;
mod glyph_cache;
mod jpeg;
#[cfg(windows)]
mod jpeg_turbo;
mod tile_index;
pub use tile_index::SceneIndex;
pub mod sampling;
pub mod text;

pub use hayro::hayro_syntax;
pub use kurbo;

pub use glyph_cache::{GlyphCacheStats, clear_glyph_cache, glyph_cache_stats};

pub use hayro::hayro_interpret::font::{
    ParsedFontCacheStats, clear_parsed_font_cache, parsed_font_cache_stats, release_document_fonts,
};

pub use device::SceneDevice;
/// The sixteen PDF blend functions. Renderers apply these with source-over composition.
pub use hayro::hayro_interpret::BlendMode;

/// Straight sRGB colour with alpha in `0..=1`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    /// Red, green, blue and alpha components.
    pub rgba: [f32; 4],
}

impl Color {
    /// Black, the PDF default.
    pub const BLACK: Self = Self {
        rgba: [0.0, 0.0, 0.0, 1.0],
    };

    /// Build a colour from 8-bit components.
    pub fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            rgba: [
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                f32::from(a) / 255.0,
            ],
        }
    }
}

/// One colour stop of a gradient.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GradientStop {
    /// Position along the gradient axis, in `0..=1`.
    pub offset: f32,
    /// Colour at that position.
    pub color: Color,
}

/// The geometry of a gradient, in page space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GradientKind {
    /// A linear gradient from `start` to `end`.
    Linear {
        /// Axis start.
        start: [f32; 2],
        /// Axis end.
        end: [f32; 2],
    },
    /// A radial gradient between two circles; equal centres give the concentric case.
    Radial {
        /// Start circle centre.
        start_center: [f32; 2],
        /// Start circle radius.
        start_radius: f32,
        /// End circle centre.
        end_center: [f32; 2],
        /// End circle radius.
        end_radius: f32,
    },
}

/// A sampled gradient: PDF shadings are functions, so the stops are sampled from them.
#[derive(Debug, Clone, PartialEq)]
pub struct Gradient {
    /// Geometry of the gradient, already in page space.
    pub kind: GradientKind,
    /// Colour stops in ascending offset order.
    pub stops: Vec<GradientStop>,
    /// Whether colours repeat or clamp outside the axis (PDF `Extend`).
    pub repeat: bool,
}

/// How a path or glyph is painted.
#[derive(Debug, Clone, PartialEq)]
pub enum Paint {
    /// A solid colour.
    Solid(Color),
    /// A sampled gradient.
    Gradient(Gradient),
    /// A raster image: straight RGBA8 rows plus the matrix that maps image **pixels**
    /// onto the page.
    Image {
        /// Pixel width.
        width: u32,
        /// Pixel height.
        height: u32,
        /// Straight, non-premultiplied RGBA8 rows.
        rgba: Vec<u8>,
        /// Matrix mapping `(0,0)..(width,height)` pixel coordinates onto the page.
        matrix: [f32; 6],
    },
}

/// Which rule decides whether a point is inside a filled path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillRule {
    /// Non-zero winding.
    NonZero,
    /// Even-odd.
    EvenOdd,
}

/// How a soft mask turns its drawing into coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskKind {
    /// Coverage is the luminance of the drawn mask.
    Luminosity,
    /// Coverage is the alpha of the drawn mask.
    Alpha,
}

/// A soft mask: a nested drawing whose result modulates the group it applies to.
#[derive(Debug, Clone, PartialEq)]
pub struct MaskScene {
    /// How the drawing becomes coverage.
    pub kind: MaskKind,
    /// Items of the mask, in paint order, in page space.
    pub items: Vec<Item>,
    /// Optional luminosity-mask backdrop, already converted to straight sRGB.
    /// A missing backdrop is transparent black, whose luminance is zero.
    pub background: Option<Color>,
    /// Optional PDF transfer function, sampled at every 8-bit coverage value.
    pub transfer: Option<Box<[u8; 256]>>,
}

impl MaskScene {
    /// Whether PDF luminosity needs no color-space conversion after recording.
    /// Colored luminosity must use the PDF fallback: SVG luminance weights do
    /// not implement PDF's conversion from the mask blending space to gray.
    /// This checks this mask only; nested masks have their own diagnostics and
    /// renderer budgets. Alpha masks may contain arbitrary colors.
    pub fn has_grayscale_luminosity(&self) -> bool {
        if self.kind == MaskKind::Alpha {
            return true;
        }
        fn gray(color: Color) -> bool {
            let [r, g, b, _] = color.rgba;
            r == g && g == b
        }
        fn gray_pixels(rgba: &[u8]) -> bool {
            rgba.chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2])
        }
        self.background.is_none_or(gray)
            && self.items.iter().all(|item| {
                let paint = match item {
                    Item::Fill { paint, .. }
                    | Item::Stroke { paint, .. }
                    | Item::Glyph { paint, .. } => paint,
                    Item::Image { rgba, .. } => return gray_pixels(rgba),
                    _ => return true,
                };
                match paint {
                    Paint::Solid(color) => gray(*color),
                    Paint::Gradient(gradient) => gradient.stops.iter().all(|stop| gray(stop.color)),
                    Paint::Image { rgba, .. } => gray_pixels(rgba),
                }
            })
    }
}

/// One drawing operation, in paint order.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// Fill a path.
    Fill {
        /// Path in page space.
        path: BezPath,
        /// Fill paint.
        paint: Paint,
        /// Winding rule.
        rule: FillRule,
    },
    /// Stroke a path in its original user space, then map it onto the page.
    Stroke {
        /// Untransformed path: nonuniform CTMs must also transform the stroke.
        path: BezPath,
        /// Paint expressed in page space.
        paint: Paint,
        /// Width, caps, joins, miter limit, dash pattern and phase in user units.
        stroke: kurbo::Stroke,
        /// User-space to page-space transform.
        transform: Affine,
    },
    /// Fill a glyph outline; `transform` maps the outline's font units onto the page.
    Glyph {
        /// Shared outline in font units (1000 per em); repeated uses of a glyph
        /// point at one immutable allocation.
        outline: Arc<BezPath>,
        /// Font-unit to page-space matrix.
        transform: Affine,
        /// Fill paint.
        paint: Paint,
    },
    /// Draw a raster image.
    Image {
        /// Pixel width.
        width: u32,
        /// Pixel height.
        height: u32,
        /// Straight RGBA8 rows.
        rgba: Vec<u8>,
        /// Matrix mapping image pixel coordinates onto the page.
        matrix: [f32; 6],
    },
    /// Intersect the clip with a page-space path using its PDF winding rule.
    PushClip {
        /// Path already transformed into page coordinates.
        path: BezPath,
        /// Winding rule used by the clipping operation.
        rule: FillRule,
    },
    /// Undo the most recent [`Item::PushClip`].
    PopClip,
    /// Begin an isolated source layer, composited once against its parent backdrop.
    PushGroup {
        /// Group opacity in `0..=1`.
        alpha: f32,
        /// PDF blending function used when the completed source layer is composited.
        blend_mode: BlendMode,
    },
    /// End the most recent [`Item::PushGroup`].
    PopGroup,
    /// Start a soft mask; it modulates everything until the matching [`Item::PopMask`].
    PushMask(Box<MaskScene>),
    /// Stop the current soft mask.
    PopMask,
}

/// Everything needed to rasterize one page.
#[derive(Debug, Clone, PartialEq)]
pub struct PageScene {
    /// Page width in pixels at scale 1.
    pub width: f32,
    /// Page height in pixels at scale 1.
    pub height: f32,
    /// Drawing operations in paint order.
    pub items: Vec<Item>,
}

impl PageScene {
    /// Compile one page of `pdf` into a scene.
    ///
    /// `page_index` is zero-based. The interpreter is fed `page.initial_transform(true)` so
    /// every callback arrives in page pixels with y pointing down.
    pub fn compile(pdf: &hayro_syntax::Pdf, page_index: usize) -> Result<Self, SceneError> {
        device::compile_page(pdf, page_index).map(|(scene, _skipped)| scene)
    }

    /// Compile every page.
    pub fn compile_all(pdf: &hayro_syntax::Pdf) -> Result<Vec<Self>, SceneError> {
        (0..pdf.pages().len())
            .map(|index| Self::compile(pdf, index))
            .collect()
    }

    /// The ink colour when the page is ink on paper, `None` when it needs
    /// colour.
    ///
    /// "Ink on paper" means every paint is a solid grey (no image, no gradient,
    /// no coloured text) and the page is drawn over white. Such a page is
    /// exactly `paper × (1 - coverage) + ink × coverage`, so one byte of
    /// coverage plus these two colours reproduces it bit for bit — a quarter of
    /// the memory of the RGBA page (D23). `mask8_probe` measures that on real
    /// fixtures.
    pub fn monochrome_ink(&self) -> Option<f32> {
        fn walk(items: &[Item], darkest: &mut f32, any: &mut bool) -> bool {
            for item in items {
                let paint = match item {
                    Item::Fill { paint, .. }
                    | Item::Stroke { paint, .. }
                    | Item::Glyph { paint, .. } => paint,
                    Item::Image { .. } => return false,
                    Item::PushGroup { blend_mode, .. } if *blend_mode != BlendMode::Normal => {
                        // Difference, Screen and nonseparable modes need the actual backdrop.
                        return false;
                    }
                    Item::PushMask(mask) => {
                        if !walk(&mask.items, darkest, any) {
                            return false;
                        }
                        continue;
                    }
                    _ => continue,
                };
                match paint {
                    Paint::Solid(color) => {
                        let [r, g, b, _] = color.rgba;
                        let spread = r.max(g).max(b) - r.min(g).min(b);
                        if spread > 0.02 {
                            return false;
                        }
                        let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                        *darkest = darkest.min(luma);
                        *any = true;
                    }
                    _ => return false,
                }
            }
            true
        }

        let (mut darkest, mut any) = (1.0f32, false);
        walk(&self.items, &mut darkest, &mut any).then_some(darkest)
    }
}

/// Failures while compiling a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneError {
    /// The requested page does not exist.
    PageOutOfRange {
        /// Requested index.
        page: usize,
        /// Number of pages in the document.
        count: usize,
    },
}

impl std::fmt::Display for SceneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PageOutOfRange { page, count } => {
                write!(f, "page {page} is out of range ({count} pages)")
            }
        }
    }
}

impl std::error::Error for SceneError {}

impl PageScene {
    /// Conservative page-space bounds of every item (`None` where they cannot be
    /// had cheaply, which callers treat as "may be visible").
    ///
    /// A tile only needs the drawings whose bounds reach it: ZZZ4 page 9 has
    /// 233k items, most of them dots of a scatter plot, and culling by these
    /// bounds is what brings a tile of it under the encoder's limits (M02632).
    pub fn item_bounds(&self) -> Vec<Option<Rect>> {
        self.items.iter().map(item_bounds).collect()
    }
}

/// Conservative page-space bounds of one item.
///
/// Strokes are inflated by half their width so a thick line whose path misses a
/// tile is still kept when its stroke reaches it; glyph outlines go through
/// their font-to-page matrix.
pub fn item_bounds(item: &Item) -> Option<Rect> {
    match item {
        Item::Fill { path, .. } => Some(path.bounding_box()),
        Item::Stroke {
            path,
            stroke,
            transform,
            ..
        } => {
            // A miter or square cap can extend beyond half a width. Bound in
            // user space, then apply the full CTM, including nonuniform scaling.
            // Hairlines are device-sized; keep them conservatively on all tiles.
            if stroke.width == 0.0 {
                return None;
            }
            let radius =
                stroke.width.abs() * 0.5 * stroke.miter_limit.max(std::f64::consts::SQRT_2);
            Some(transform.transform_rect_bbox(path.bounding_box().inflate(radius, radius)))
        }
        Item::Glyph {
            outline, transform, ..
        } => Some(transform.transform_rect_bbox(outline.bounding_box())),
        Item::Image {
            width,
            height,
            matrix,
            ..
        } => {
            let (w, h) = (f64::from(*width), f64::from(*height));
            let map = |x: f64, y: f64| {
                (
                    f64::from(matrix[0]) * x + f64::from(matrix[2]) * y + f64::from(matrix[4]),
                    f64::from(matrix[1]) * x + f64::from(matrix[3]) * y + f64::from(matrix[5]),
                )
            };
            let corners = [map(0.0, 0.0), map(w, 0.0), map(0.0, h), map(w, h)];
            let mut min = corners[0];
            let mut max = corners[0];
            for (x, y) in corners {
                min = (min.0.min(x), min.1.min(y));
                max = (max.0.max(x), max.1.max(y));
            }
            Some(Rect::new(min.0, min.1, max.0, max.1))
        }
        Item::PushClip { path, .. } => Some(path.bounding_box()),
        Item::PopClip
        | Item::PushGroup { .. }
        | Item::PopGroup
        | Item::PushMask(_)
        | Item::PopMask => None,
    }
}
