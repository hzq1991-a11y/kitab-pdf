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

use kurbo::{Affine, BezPath};

pub mod device;
pub mod text;

pub use hayro::hayro_syntax;

pub use device::SceneDevice;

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
    /// Stroke a path.
    Stroke {
        /// Path in page space.
        path: BezPath,
        /// Stroke paint.
        paint: Paint,
        /// Stroke width in page units.
        width: f64,
    },
    /// Fill a glyph outline; `transform` maps the outline's font units onto the page.
    Glyph {
        /// Outline in font units (1000 per em).
        outline: BezPath,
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
        /// Matrix mapping the unit square onto the page.
        matrix: [f32; 6],
    },
    /// Intersect the clip with `path`.
    PushClip(BezPath),
    /// Undo the most recent [`Item::PushClip`].
    PopClip,
    /// Begin a transparency group (only the constant alpha is honoured for now).
    PushGroup {
        /// Group opacity in `0..=1`.
        alpha: f32,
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
