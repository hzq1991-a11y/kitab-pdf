//! The hayro `Device` implementation that records drawing operations into a [`PageScene`].

use crate::bitmap::{
    rgba_from_coverage, rgba_from_luma, rgba_from_luma_with_alpha, rgba_from_owned_bgra,
    rgba_from_rgb, rgba_from_rgb_with_alpha, shrink_mask,
};
use crate::jpeg;
use crate::{Color, FillRule, Item, PageScene, Paint, SceneError};
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    BlendMode, CacheKey, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, SoftMask,
};
use kurbo::{Affine, BezPath, Rect, Shape};
use std::{cell::Cell, rc::Rc, time::Instant};

/// Names the source stream's filter chain for the image census (E1).
///
/// The label is diagnosis only: it never changes how an image is decoded. It exists so a
/// probe can attribute decode time to DCT, JPX, JBIG2, CCITT or Flate instead of treating
/// every hayro image as one bucket.
fn filter_label(stream: &crate::hayro_syntax::object::stream::Stream<'_>) -> String {
    use crate::hayro_syntax::Filter;

    let mut label = String::new();
    for filter in stream.filters() {
        if !label.is_empty() {
            label.push('+');
        }
        label.push_str(match filter {
            Filter::AsciiHexDecode => "ASCIIHex",
            Filter::Ascii85Decode => "ASCII85",
            Filter::LzwDecode => "LZW",
            Filter::FlateDecode => "Flate",
            Filter::RunLengthDecode => "RunLength",
            Filter::CcittFaxDecode => "CCITTFax",
            Filter::Jbig2Decode => "JBIG2",
            Filter::DctDecode => "DCT",
            Filter::JpxDecode => "JPX",
            Filter::Crypt => "Crypt",
        });
    }
    label
}

/// One latch and sampling budget shared by every recorder in this compilation.
/// Keep expensive caller predicates (including single-flight bookkeeping) out
/// of the per-operator fast path. False is permanent, even if demand returns.
struct CompileCheck<'check> {
    wanted: &'check dyn Fn() -> bool,
    remaining: Cell<u8>,
    cancelled: Cell<bool>,
}

impl CompileCheck<'_> {
    fn force(&self) -> bool {
        if self.cancelled.get() {
            return false;
        }
        let live = (self.wanted)();
        self.cancelled.set(!live);
        self.remaining.set(64);
        live
    }

    fn poll(&self) -> bool {
        if self.cancelled.get() {
            return false;
        }
        let remaining = self.remaining.get();
        if remaining <= 1 {
            self.force()
        } else {
            self.remaining.set(remaining - 1);
            true
        }
    }
}

/// Force a sample at a scope boundary: false means the latch is cancelled or
/// demand has expired. Unchecked recorders always want to continue.
fn wanted(device: &SceneDevice<'_>) -> bool {
    device.check.as_ref().is_none_or(|check| check.force())
}

/// Records `hayro_interpret` callbacks as scene items.
///
/// Paths and glyph outlines are baked into page space as they arrive, so a renderer never
/// sees a PDF matrix. Clips arrive already in device space (the interpreter resets the
/// transform before pushing them).
pub struct SceneDevice<'check> {
    check: Option<Rc<CompileCheck<'check>>>,
    items: Vec<Item>,
    /// Number of operations that had to be dropped because they are not supported yet.
    skipped: usize,
    /// Real PDF groups, including identity non-isolated groups that emit no layer.
    groups: Vec<GroupScope>,
    /// Mask recorders keep their established group/color-space interpretation.
    allow_passthrough: bool,
    /// Logical text operations and direct glyph-run scopes. Matching inherited
    /// masks are already applied outside their constituent painting callbacks.
    text_masks: Vec<(Option<u128>, bool)>,
    /// One entry per open text scope: `Some(pushed)` when the scope opened a
    /// blend group for every fill/stroke callback, `None` for legacy scopes.
    text_blends: Vec<Option<bool>>,
    /// Inherited blend during Type3 replay; explicit changes cannot be folded
    /// into the enclosing text source without retaining the glyph backdrop.
    type3_blends: Vec<BlendMode>,
    /// Counts span every run in a logical show, including separate TJ chunks.
    text_glyph_counts: Vec<(usize, bool)>,
    /// Per open text scope: which of fill/stroke were painted and whether any of
    /// those paints was translucent. PDF text knockout composites a glyph's fill
    /// and stroke as one shape, so a translucent fill+stroke pair (Tr 2) cannot
    /// be reproduced by painting the two callbacks separately.
    text_paints: Vec<TextPaintScope>,
    /// Resolution the page is compiled for, relative to the page's own pixels.
    detail: f32,
    /// Images decoded below their encoded resolution, for the caller's quality tracking.
    scaled_images: usize,
    diagnostics: crate::diagnostics::SceneDiagnostics,
}

struct GroupScope {
    isolated: bool,
    layer: bool,
    masked: bool,
    // Inherit conservatively: the grayscale hook can disqualify a newly
    // opened group before any of its content is interpreted.
    rgb_backdrop: bool,
}

/// What one text scope painted, for the PDF text-knockout check.
#[derive(Default)]
struct TextPaintScope {
    fill: bool,
    stroke: bool,
    translucent: bool,
    /// A soft mask applies to this show. MuPDF replays uncolored (`d0`) Type3
    /// glyphs under it one glyph at a time, so overlapping glyphs accumulate.
    masked: bool,
    /// Page-space ink bounds of those uncolored Type3 glyphs so far.
    uncolored_type3: Vec<Rect>,
    uncolored_type3_overlap: bool,
}

impl SceneDevice<'_> {
    /// A recorder for a page whose user space maps into device space through `transform`.
    ///
    /// Images are decoded at twice the page's own resolution; [`Self::with_detail`] asks for
    /// more when the caller knows it will zoom in.
    pub fn new(_transform: Affine) -> Self {
        Self::with_detail(_transform, DEFAULT_DETAIL)
    }

    /// A recorder that keeps `detail` times the page's resolution for images it decodes.
    pub fn with_detail(_transform: Affine, detail: f32) -> Self {
        Self {
            check: None,
            items: Vec::new(),
            skipped: 0,
            groups: Vec::new(),
            allow_passthrough: true,
            text_masks: Vec::new(),
            text_blends: Vec::new(),
            type3_blends: Vec::new(),
            text_glyph_counts: Vec::new(),
            text_paints: Vec::new(),
            detail,
            scaled_images: 0,
            diagnostics: crate::diagnostics::SceneDiagnostics::default(),
        }
    }

    /// Consume the recorder and return the recorded items.
    pub fn finish(self) -> Vec<Item> {
        self.items
    }

    /// How many operations were dropped (patterns, soft masks, ...) during the build.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// How many images were decoded at less than their encoded resolution (D38).
    pub fn scaled_images(&self) -> usize {
        self.scaled_images
    }

    /// Drawing diagnostics, including glyphs interpreted inside soft masks.
    pub fn diagnostics(&self) -> crate::diagnostics::SceneDiagnostics {
        self.diagnostics
    }

    fn push(&mut self, item: Item) {
        self.items.push(item);
    }

    /// Record a mask before the drawing or group it modulates. These scopes are
    /// compositing layers, so a group's overlapping primitives are masked once.
    fn push_soft_mask(&mut self, mask: Option<&SoftMask<'_>>) -> bool {
        let Some(mask) = mask else {
            return false;
        };
        let key = mask.cache_key();
        if self
            .text_masks
            .iter()
            .any(|(active, _)| *active == Some(key))
        {
            return false;
        }
        let mut recorder = SceneDevice::with_detail(Affine::IDENTITY, self.detail);
        recorder.allow_passthrough = false;
        recorder.check = self.check.clone();
        mask.interpret(&mut recorder);
        if recorder
            .check
            .as_ref()
            .is_some_and(|check| check.cancelled.get())
        {
            return false;
        }
        self.scaled_images += recorder.scaled_images();
        self.skipped += recorder.skipped();
        self.diagnostics.merge(recorder.diagnostics());
        let kind = match mask.mask_type() {
            hayro::hayro_interpret::MaskType::Luminosity => crate::MaskKind::Luminosity,
            hayro::hayro_interpret::MaskType::Alpha => crate::MaskKind::Alpha,
        };
        let background = if kind == crate::MaskKind::Luminosity {
            let [r, g, b, a] = mask.background_color().to_rgba().to_rgba8();
            ([r, g, b, a] != [0, 0, 0, 255]).then(|| Color::from_rgba8(r, g, b, a))
        } else {
            None
        };
        let transfer = mask.transfer_function().map(|function| {
            let mut samples: Box<[u8; 256]> = Box::new(std::array::from_fn(|index| index as u8));
            function.apply_to(&mut samples[..]);
            samples
        });
        let mask = crate::MaskScene {
            kind,
            items: recorder.finish(),
            background,
            transfer,
        };
        if !mask.has_grayscale_luminosity() {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        self.push(Item::PushMask(Box::new(mask)));
        true
    }

    fn pop_soft_mask(&mut self, pushed: bool) {
        if pushed {
            self.push(Item::PopMask);
        }
    }

    fn note_blend_mode(&mut self, blend: BlendMode) {
        let nonisolated_backdrop = self
            .groups
            .iter()
            .rev()
            .find(|group| group.layer)
            .is_some_and(|group| !group.isolated);
        if blend != BlendMode::Normal
            && (nonisolated_backdrop || self.text_masks.iter().any(|(_, pushed)| *pushed))
        {
            // Retained non-isolated groups need backdrop removal, which Vello
            // layers cannot express. A text-show mask also hides that backdrop.
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
    }

    fn push_blend(&mut self, blend_mode: BlendMode) -> bool {
        self.note_blend_mode(blend_mode);
        let pushed = blend_mode != BlendMode::Normal;
        if pushed {
            self.push(Item::PushGroup {
                alpha: 1.0,
                blend_mode,
            });
        }
        pushed
    }

    fn pop_blend(&mut self, pushed: bool) {
        if pushed {
            self.push(Item::PopGroup);
        }
    }
}

/// How many stops a sampled gradient gets. PDF shadings are functions; 96 stops resolve
/// anything from a two-colour ramp to a multi-stop ramp without a visible band.
const GRADIENT_STOPS: usize = 96;

fn color_of(paint: &hayro::hayro_interpret::Paint<'_>) -> Option<Color> {
    match paint {
        hayro::hayro_interpret::Paint::Color(color) => {
            let [r, g, b, a] = color.to_rgba().to_rgba8();
            Some(Color::from_rgba8(r, g, b, a))
        }
        // Shadings become gradients (see `paint_of`); tiling patterns still need a
        // repetition pass and are counted as skips.
        hayro::hayro_interpret::Paint::Pattern(_) => None,
    }
}

/// Sample a shading pattern into an image paint.
///
/// PDF shadings are functions over space: the only faithful cheap representation is a
/// texture sampled over the shape's bounding box (the same thing `hayro`'s own renderer
/// does). The returned matrix maps image pixels onto the page.
fn shading_texture(
    pattern: &hayro::hayro_interpret::pattern::Pattern<'_>,
    bbox: kurbo::Rect,
    should_continue: &mut dyn FnMut() -> bool,
) -> Option<Paint> {
    use hayro::hayro_interpret::pattern::Pattern;

    const MAX_TEXTURE_SIDE: f64 = 2048.0;
    let Pattern::Shading(shading) = pattern else {
        return None;
    };
    // Keep the texture bounded: a whole-page mesh shading would otherwise allocate
    // hundreds of megabytes for a thumbnail-sized view.
    let scale = (MAX_TEXTURE_SIDE / bbox.width().max(1.0))
        .min(MAX_TEXTURE_SIDE / bbox.height().max(1.0))
        .min(1.0) as f32;
    let encoded = shading.encode_when(should_continue)?;
    let mut rgba = Vec::new();
    let (width, height, image_transform) = encoded.sample_texture_when(
        bbox,
        scale,
        |sample| {
            let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba.extend_from_slice(&[
                quantize(sample[0]),
                quantize(sample[1]),
                quantize(sample[2]),
                quantize(sample[3]),
            ]);
        },
        should_continue,
    )?;
    if width == 0 || height == 0 || rgba.is_empty() {
        return None;
    }
    // `sample_texture` returns a mapping from image pixels straight into page space.
    let coeffs = image_transform.as_coeffs();
    Some(Paint::Image {
        width,
        height,
        rgba,
        matrix: [
            coeffs[0] as f32,
            coeffs[1] as f32,
            coeffs[2] as f32,
            coeffs[3] as f32,
            coeffs[4] as f32,
            coeffs[5] as f32,
        ],
    })
}

/// Turn a paint into a scene paint.
///
/// Shading patterns become sampled gradients: axial shadings sample the shading function
/// along the axis, radial ones along the two circles, and the result is expressed in page
/// space so the renderer only has to apply its uniform scale.
fn paint_of(paint: &hayro::hayro_interpret::Paint<'_>, transform: Affine) -> Option<Paint> {
    use hayro::hayro_interpret::pattern::Pattern;
    use hayro::hayro_interpret::shading::ShadingType;

    match paint {
        hayro::hayro_interpret::Paint::Color(_) => color_of(paint).map(Paint::Solid),
        hayro::hayro_interpret::Paint::Pattern(pattern) => {
            let Pattern::Shading(pattern) = &**pattern else {
                return None;
            };
            let shading = &pattern.shading;
            let matrix = transform * pattern.matrix;
            let opacity = pattern.opacity;
            match &*shading.shading_type {
                ShadingType::RadialAxial {
                    coords,
                    domain,
                    function,
                    extend,
                    axial,
                } => {
                    let mut stops = Vec::with_capacity(GRADIENT_STOPS);
                    let (start, end) = (domain[0], domain[1]);
                    let mut components = vec![0.0f32; function.num_outputs()];
                    for index in 0..GRADIENT_STOPS {
                        let t = index as f32 / (GRADIENT_STOPS - 1) as f32;
                        let value = start + (end - start) * t;
                        if function.eval(&[value], &mut components).is_none() {
                            return None;
                        }
                        let rgba = shading.color_space.to_rgba(&components, opacity);
                        let [r, g, b, a] = rgba.to_rgba8();
                        stops.push(crate::GradientStop {
                            offset: t,
                            color: Color::from_rgba8(r, g, b, a),
                        });
                    }
                    let kind = if *axial {
                        crate::GradientKind::Linear {
                            start: apply(matrix, coords[0], coords[1]),
                            end: apply(matrix, coords[2], coords[3]),
                        }
                    } else {
                        crate::GradientKind::Radial {
                            start_center: apply(matrix, coords[0], coords[1]),
                            start_radius: coords[2],
                            end_center: apply(matrix, coords[2 + 1], coords[2 + 2]),
                            end_radius: coords[5],
                        }
                    };
                    Some(Paint::Gradient(crate::Gradient {
                        kind,
                        stops,
                        repeat: extend[0] || extend[1],
                    }))
                }
                // Function-based and mesh shadings need a per-pixel evaluation pass.
                _ => None,
            }
        }
    }
}

/// Resolve a paint for a shape whose bounding box is `bbox` (in the shape's own space).
fn paint_for(
    paint: &hayro::hayro_interpret::Paint<'_>,
    transform: Affine,
    page_bbox: kurbo::Rect,
    should_continue: &mut dyn FnMut() -> bool,
) -> Option<Paint> {
    if let hayro::hayro_interpret::Paint::Pattern(pattern) = paint
        && let Some(texture) = shading_texture(pattern, page_bbox, should_continue)
    {
        return Some(texture);
    }
    paint_of(paint, transform)
}

/// Map a point through `matrix`, returning page-space coordinates.
fn apply(matrix: Affine, x: f32, y: f32) -> [f32; 2] {
    let point = matrix * kurbo::Point::new(f64::from(x), f64::from(y));
    [point.x as f32, point.y as f32]
}

fn fill_rule_of(rule: hayro::hayro_interpret::FillRule) -> FillRule {
    match rule {
        hayro::hayro_interpret::FillRule::NonZero => FillRule::NonZero,
        hayro::hayro_interpret::FillRule::EvenOdd => FillRule::EvenOdd,
    }
}

fn stroke_of(stroke: &hayro::hayro_interpret::StrokeProps) -> kurbo::Stroke {
    kurbo::Stroke {
        width: f64::from(stroke.line_width),
        join: stroke.line_join,
        miter_limit: f64::from(stroke.miter_limit),
        start_cap: stroke.line_cap,
        end_cap: stroke.line_cap,
        dash_pattern: stroke
            .dash_array
            .iter()
            .map(|value| f64::from(*value))
            .collect(),
        dash_offset: f64::from(stroke.dash_offset),
    }
}

/// The most pixels a decoded image mask may take before it is shrunk.
///
/// Scanned books can have one stencil per page with a pixel count equal to the page's point
/// size (6084x8420 here): 51 Mpix, and four times that as RGBA. Eight megapixels is still
/// three times what a fit-width view of such a page needs, and keeps a page's scene at
/// ~32 MB. `KITAB_PDF_STENCIL_MPIX` overrides it.
fn stencil_max_pixels() -> u64 {
    std::env::var("KITAB_PDF_STENCIL_MPIX")
        .ok()
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|mpix| *mpix >= 1.0)
        .map_or(8 << 20, |mpix| (mpix * 1e6) as u64)
}

/// Keep enough source samples for the requested page-to-device scale. The preview
/// budget remains a floor, while deep zoom can reach the original mask resolution.
fn stencil_budget(width: u32, height: u32, transform: Affine, detail: f32) -> u64 {
    let [a, b, c, d, _, _] = transform.as_coeffs();
    let sample_scale = a.hypot(b).max(c.hypot(d)) * f64::from(detail.max(0.01));
    // shrink_mask uses integer box filters. Round the factor down so it cannot
    // throw away detail that the output pixels need.
    let factor = (1.0 / sample_scale.max(f64::MIN_POSITIVE)).floor().max(1.0);
    let pixels = u64::from(width) * u64::from(height);
    let required = (pixels as f64 / (factor * factor)).ceil() as u64;
    stencil_max_pixels().max(required).min(pixels)
}

/// How big to ask the decoder for, so a downscale can happen inside it (JBIG2/JPEG 2000).
fn stencil_hint(width: u32, height: u32, max: u64) -> Option<(u32, u32)> {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= max {
        return None;
    }
    let scale = (max as f64 / pixels as f64).sqrt();
    Some((
        (f64::from(width) * scale).max(1.0) as u32,
        (f64::from(height) * scale).max(1.0) as u32,
    ))
}

impl SceneDevice<'_> {
    /// Whether an enclosing text operation already opened a compositing group
    /// for its fill and stroke callbacks.
    fn text_blend_in_effect(&self) -> bool {
        self.text_blends.iter().any(|scope| *scope == Some(true))
    }
}

impl<'a> Device<'a> for SceneDevice<'_> {
    fn should_continue(&mut self) -> bool {
        self.check.as_ref().is_none_or(|check| check.poll())
    }

    fn begin_text_show(&mut self, mask: Option<SoftMask<'a>>) {
        let key = mask.as_ref().map(CacheKey::cache_key);
        let pushed = self.push_soft_mask(mask.as_ref());
        self.text_masks.push((key, pushed));
        self.text_glyph_counts.push((0, false));
        self.text_blends.push(None);
        self.text_paints.push(TextPaintScope::default());
    }

    fn begin_text_show_with_blend(&mut self, mask: Option<SoftMask<'a>>, blend: BlendMode) {
        // Blend the completed masked source against the page backdrop. The mask
        // is inside this group, so it modulates source alpha before blending.
        self.note_blend_mode(blend);
        let blended = if blend != BlendMode::Normal {
            self.push(Item::PushGroup {
                alpha: 1.0,
                blend_mode: blend,
            });
            true
        } else {
            false
        };
        let key = mask.as_ref().map(CacheKey::cache_key);
        let pushed = self.push_soft_mask(mask.as_ref());
        self.text_masks.push((key, pushed));
        self.text_glyph_counts.push((0, false));
        self.text_blends.push(Some(blended));
        self.text_paints.push(TextPaintScope::default());
    }

    fn end_text_show(&mut self) {
        let (glyphs, blended_type3) = self.text_glyph_counts.pop().expect("balanced text shows");
        if blended_type3 && glyphs > 1 {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        // A translucent fill and stroke are one knockout shape in PDF text; the
        // two callbacks would otherwise composite the stroke over the fill.
        let paint = self.text_paints.pop().expect("balanced text-show scopes");
        if paint.fill && paint.stroke && paint.translucent {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        // Uncolored Type3 glyphs are replayed inline under the show mask, so a
        // masked show masks them once; MuPDF masks each glyph. Non-overlapping
        // glyphs render the same either way, overlapping ones do not.
        if paint.masked && paint.uncolored_type3_overlap {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        let (_, pushed) = self.text_masks.pop().expect("balanced text-show scopes");
        let blended = self.text_blends.pop().flatten().unwrap_or(false);
        self.pop_soft_mask(pushed);
        self.pop_blend(blended);
    }

    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        if matches!(draw_mode, DrawMode::Invisible) {
            return;
        }
        let mut local_bbox = path.bounding_box();
        if let DrawMode::Stroke(stroke) | DrawMode::FillAndStroke(_, stroke) = draw_mode {
            let radius = f64::from(stroke.line_width.abs())
                * 0.5
                * f64::from(stroke.miter_limit.max(std::f32::consts::SQRT_2));
            local_bbox = local_bbox.inflate(radius, radius);
        }
        let page_bbox = props.transform.transform_rect_bbox(local_bbox);
        let keep = self.check.clone();
        let mut paint_may_continue = move || keep.as_ref().is_none_or(|check| check.force());
        let Some(paint) = paint_for(
            &props.paint,
            props.transform,
            page_bbox,
            &mut paint_may_continue,
        ) else {
            self.skipped += 1;
            return;
        };
        // Folding a Type3 callback into its text source is only valid for the
        // inherited blend. An explicit CharProc override needs its own backdrop.
        if self
            .type3_blends
            .last()
            .is_some_and(|blend| *blend != BlendMode::Normal && *blend != props.blend_mode)
        {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        // A text-show group already composites fill and stroke once.
        let blended = if self.text_blend_in_effect() {
            false
        } else {
            self.push_blend(props.blend_mode)
        };
        let masked = self.push_soft_mask(props.soft_mask.as_ref());
        match draw_mode {
            DrawMode::Fill(rule) => self.push(Item::Fill {
                path: props.transform * path.clone(),
                paint,
                rule: fill_rule_of(*rule),
            }),
            DrawMode::Stroke(stroke) => self.push(Item::Stroke {
                path: path.clone(),
                paint,
                stroke: stroke_of(stroke),
                transform: props.transform,
            }),
            DrawMode::FillAndStroke(rule, stroke) => {
                self.push(Item::Fill {
                    path: props.transform * path.clone(),
                    paint: paint.clone(),
                    rule: fill_rule_of(*rule),
                });
                self.push(Item::Stroke {
                    path: path.clone(),
                    paint,
                    stroke: stroke_of(stroke),
                    transform: props.transform,
                });
            }
            DrawMode::Invisible => {}
        }
        self.pop_soft_mask(masked);
        self.pop_blend(blended);
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.push(Item::PushClip {
            path: clip_path.path.clone(),
            rule: fill_rule_of(clip_path.fill),
        });
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
    ) {
        self.push_transparency_group_with_isolation(opacity, mask, blend_mode, true);
    }

    fn push_transparency_group_with_isolation(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
        isolated: bool,
    ) {
        self.note_blend_mode(blend_mode);
        let rgb_backdrop = self.groups.last().is_none_or(|group| group.rgb_backdrop);
        // With Normal, unit opacity and no mask, removing the initial backdrop
        // and immediately compositing it back is an identity. Keeping the parent
        // layer lets non-Normal children see the actual non-isolated backdrop.
        let layer = !self.allow_passthrough
            || isolated
            || opacity != 1.0
            || blend_mode != BlendMode::Normal
            || mask.is_some()
            || !rgb_backdrop;
        if layer {
            self.push(Item::PushGroup {
                alpha: opacity,
                blend_mode,
            });
        }
        let masked = self.push_soft_mask(mask.as_ref());
        self.groups.push(GroupScope {
            isolated,
            layer,
            masked,
            rgb_backdrop,
        });
    }

    fn require_grayscale_group(&mut self) {
        let Some(group) = self.groups.last_mut() else {
            return;
        };
        group.rgb_backdrop = false;
        if !group.layer {
            // This hook follows group entry and precedes content. DeviceGray
            // cannot pass through a DeviceRGB parent without converting it.
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        if matches!(draw_mode, DrawMode::Invisible) {
            // Tr 3 paints nothing, but Tr 7 builds the page clip from these same
            // outlines before the interpreter reports the run as invisible. A
            // wrong glyph would silently clip every later operation.
            for glyph in glyph_run.glyphs() {
                if !self.should_continue() {
                    break;
                }
                if let Glyph::Outline(outline) = &**glyph {
                    if glyph_run.clips_text() {
                        let _ = crate::glyph_cache::glyph_outline_observed(
                            outline,
                            &mut self.diagnostics,
                        );
                    } else {
                        self.diagnostics.observe_invisible_outline(outline);
                    }
                }
            }
            return;
        }
        // Record what this run paints for the text-knockout gate in
        // `end_text_show`. Tr 2 delivers fill and stroke as two callbacks in one
        // show; with translucent paint they must composite as a single shape.
        let (fills, strokes) = match draw_mode {
            DrawMode::Fill(_) => (true, false),
            DrawMode::Stroke(_) => (false, true),
            DrawMode::FillAndStroke(..) => (true, true),
            DrawMode::Invisible => (false, false),
        };
        let translucent = !matches!(color_of(&props.paint), Some(color) if color.rgba[3] >= 1.0);
        // Translucent glyph overlaps require PDF text knockout semantics;
        // flattening them into one source accumulates alpha incorrectly.
        if props.blend_mode != BlendMode::Normal
            && !matches!(color_of(&props.paint), Some(color) if color.rgba[3] == 1.0)
        {
            self.skipped += 1;
            self.diagnostics.unsupported_compositing += 1;
        }
        // The interpreter supplies a wider scope across Tr2's two callbacks.
        // This nested scope also makes direct Device clients mask an entire run.
        // Open the run's blend group first so the mask stays inside it, exactly
        // as the logical text scope does.
        let ancestor_blended = self.text_blends.iter().any(|scope| *scope == Some(true));
        let run_blend = if ancestor_blended {
            false
        } else {
            self.push_blend(props.blend_mode)
        };
        self.begin_text_show(props.soft_mask.clone());
        if let Some(scope) = self.text_blends.last_mut() {
            *scope = Some(run_blend);
        }
        for scope in &mut self.text_paints {
            scope.fill |= fills;
            scope.stroke |= strokes;
            scope.translucent |= translucent;
        }
        for glyph in glyph_run.glyphs() {
            if !self.should_continue() {
                break;
            }
            let blended_type3 =
                props.blend_mode != BlendMode::Normal && matches!(&**glyph, Glyph::Type3(_));
            for (count, has_blended_type3) in &mut self.text_glyph_counts {
                *count += 1;
                *has_blended_type3 |= blended_type3;
            }
            match &**glyph {
                Glyph::Outline(outline) => {
                    // Repeated glyphs on a page (and across pages of a book)
                    // share one decoded outline. The cache only stores
                    // successful decodes, so diagnostics and drawing see the
                    // same result as an uncached `try_outline`.
                    let path =
                        crate::glyph_cache::glyph_outline_observed(outline, &mut self.diagnostics);
                    let Ok(Some(outline)) = path else {
                        continue;
                    };
                    if outline.elements().is_empty() {
                        continue;
                    }
                    if matches!(draw_mode, DrawMode::Fill(_)) {
                        let transform = props.transform * glyph.transform();
                        let bbox = transform.transform_rect_bbox(outline.bounding_box());
                        let keep = self.check.clone();
                        let mut paint_may_continue =
                            move || keep.as_ref().is_none_or(|check| check.force());
                        let Some(paint) =
                            paint_for(&props.paint, props.transform, bbox, &mut paint_may_continue)
                        else {
                            self.skipped += 1;
                            continue;
                        };
                        let masked = self.push_soft_mask(props.soft_mask.as_ref());
                        self.push(Item::Glyph {
                            outline,
                            transform,
                            paint,
                        });
                        self.pop_soft_mask(masked);
                    } else {
                        // PDF stroke widths live in text/user space, rather than
                        // normalized font units. Apply the glyph placement first,
                        // then let the full CTM transform both path and stroke.
                        let path = glyph.transform() * &*outline;
                        self.draw_path(&path, props.clone(), draw_mode);
                    }
                }
                Glyph::Type3(type3) => {
                    let first_item = self.items.len();
                    self.type3_blends.push(props.blend_mode);
                    // Under Normal, a colored d0 CharProc owns its paint and
                    // can ignore an unused outer pattern. Non-Normal runs use
                    // the conservative opaque-solid outer-paint gate above.
                    self.diagnostics.type3_glyphs += 1;
                    // CharProc callbacks inherit the text mask. The active
                    // scope suppresses that same mask while allowing a different
                    // mask explicitly installed inside the glyph to compose.
                    if !type3.interpret_checked(
                        self,
                        props.transform,
                        glyph.transform(),
                        &props.paint,
                    ) {
                        self.diagnostics.failed_type3_glyphs += 1;
                        self.skipped += 1;
                    }
                    self.type3_blends.pop();
                    if props.soft_mask.is_some()
                        && type3.declared_bounds().is_none()
                        && let Some(bounds) = self.items[first_item..]
                            .iter()
                            .filter_map(crate::item_bounds)
                            .reduce(|a, b| a.union(b))
                    {
                        for scope in &mut self.text_paints {
                            scope.masked = true;
                            if scope
                                .uncolored_type3
                                .iter()
                                .any(|previous| !previous.intersect(bounds).is_zero_area())
                            {
                                scope.uncolored_type3_overlap = true;
                            }
                            scope.uncolored_type3.push(bounds);
                        }
                    }
                    if props.blend_mode != BlendMode::Normal {
                        // A single opaque path has no internal backdrop. Keep
                        // images, groups, clips, masks, translucent paints and
                        // multiple primitives on the independent fallback until
                        // their CharProc compositing has an explicit model.
                        let simple = matches!(
                            &self.items[first_item..],
                            [Item::Fill { paint: Paint::Solid(color), .. }]
                                | [Item::Stroke { paint: Paint::Solid(color), .. }]
                                if color.rgba[3] == 1.0
                        );
                        if !simple {
                            self.skipped += 1;
                            self.diagnostics.unsupported_compositing += 1;
                        }
                    }
                }
            }
        }
        self.end_text_show();
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let blended = self.push_blend(props.blend_mode);
        let masked = self.push_soft_mask(props.soft_mask.as_ref());
        self.record_image(image, props);
        self.pop_soft_mask(masked);
        self.pop_blend(blended);
    }

    fn pop_clip(&mut self) {
        self.push(Item::PopClip);
    }

    fn pop_transparency_group(&mut self) {
        let group = self
            .groups
            .pop()
            .expect("balanced transparency-group scopes");
        self.pop_soft_mask(group.masked);
        if group.layer {
            self.push(Item::PopGroup);
        }
    }
}

impl SceneDevice<'_> {
    fn record_image<'a>(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        if !wanted(self) {
            return;
        }
        let matrix = props.transform.as_coeffs();
        let matrix = [
            matrix[0] as f32,
            matrix[1] as f32,
            matrix[2] as f32,
            matrix[3] as f32,
            matrix[4] as f32,
            matrix[5] as f32,
        ];
        let decode_timer = crate::census::start(image.cache_key());
        match image {
            Image::Raster(raster) => {
                let width = raster.width();
                let height = raster.height();
                // Scanned books draw one huge JPEG per page. Decode it at the page's own
                // resolution instead of the sensor's; anything else falls through to hayro.
                let decoded = jpeg::decode_scaled(
                    raster.stream(),
                    width,
                    height,
                    &matrix,
                    self.detail.max(jpeg::detail_floor()),
                );
                if !wanted(self) {
                    return;
                }
                if let Some(decoded) = decoded {
                    self.scaled_images += 1;
                    let decoded_at = decode_timer
                        .as_ref()
                        .map(crate::census::DecodeTimer::elapsed);
                    let rgba = if decoded.format == jpeg::PixelFormat::Rgba {
                        // TurboJPEG already wrote straight RGBA8, including opaque alpha.
                        decoded.pixels
                    } else {
                        rgba_from_owned_bgra(decoded.pixels, decoded.width, decoded.height)
                    };
                    let converted_at = decode_timer
                        .as_ref()
                        .map(crate::census::DecodeTimer::elapsed);
                    if !wanted(self) {
                        return;
                    }
                    let scale_x = width as f32 / decoded.width as f32;
                    let scale_y = height as f32 / decoded.height as f32;
                    let (decoded_width, decoded_height) = (decoded.width, decoded.height);
                    self.push(Item::Image {
                        width: decoded_width,
                        height: decoded_height,
                        rgba,
                        matrix: [
                            matrix[0] * scale_x,
                            matrix[1] * scale_x,
                            matrix[2] * scale_y,
                            matrix[3] * scale_y,
                            matrix[4],
                            matrix[5],
                        ],
                    });
                    if let Some(timer) = decode_timer {
                        timer.finish_jpeg(
                            decoded_width,
                            decoded_height,
                            decoded_at.unwrap(),
                            converted_at.unwrap(),
                        );
                    }
                    return;
                }
                let mut recorded = false;
                let mut census_details: Option<(u32, u32, &'static str, std::time::Duration)> =
                    None;
                // Only read the stream dictionary when the census is on: the label is
                // diagnosis, not part of the decode decision.
                let census_filters = decode_timer
                    .as_ref()
                    .map(|_| filter_label(raster.stream()))
                    .unwrap_or_default();
                // The decoder samples this between coarse decode batches. It owns
                // the latch rather than borrowing `self`, because the recording
                // callback below needs `&mut self` at the same time.
                let keep = self.check.clone();
                let mut decode_may_continue =
                    move || keep.as_ref().is_none_or(|check| check.force());
                raster.with_rgba_when(
                    |data, alpha| {
                        if !wanted(self) {
                            return;
                        }
                        let (color_width, color_height) = (data.width(), data.height());
                        let (scale_x, scale_y) = data.scale_factors();
                        let format = match (&data, alpha.as_ref()) {
                            (hayro::hayro_interpret::ImageData::Rgb(_), Some(_)) => "rgb+alpha",
                            (hayro::hayro_interpret::ImageData::Rgb(_), None) => "rgb",
                            (hayro::hayro_interpret::ImageData::Luma(_), Some(_)) => "luma+alpha",
                            (hayro::hayro_interpret::ImageData::Luma(_), None) => "luma",
                        };
                        let conversion_started = decode_timer.as_ref().map(|_| Instant::now());
                        let Some((rgba, width, height)) = (match data {
                            hayro::hayro_interpret::ImageData::Rgb(rgb) => match alpha.as_ref() {
                                Some(mask) => rgba_from_rgb_with_alpha(
                                    &rgb.data,
                                    color_width,
                                    color_height,
                                    &mask.data,
                                    mask.width,
                                    mask.height,
                                ),
                                None => Some((
                                    rgba_from_rgb(&rgb.data, color_width, color_height),
                                    color_width,
                                    color_height,
                                )),
                            },
                            hayro::hayro_interpret::ImageData::Luma(luma) => match alpha.as_ref() {
                                Some(mask) => rgba_from_luma_with_alpha(
                                    &luma.data,
                                    color_width,
                                    color_height,
                                    &mask.data,
                                    mask.width,
                                    mask.height,
                                ),
                                None => Some((
                                    rgba_from_luma(&luma.data, color_width, color_height),
                                    color_width,
                                    color_height,
                                )),
                            },
                        }) else {
                            return;
                        };
                        let convert = conversion_started
                            .map_or(std::time::Duration::ZERO, |started| started.elapsed());
                        if !wanted(self) {
                            return;
                        }
                        // Preserve both the decoder's metadata correction and the
                        // image rectangle when fine MRC coverage enlarges the RGBA grid.
                        // This scales the affine columns, retaining rotation/shear and
                        // translation. No mask samples are thrown away at compile time.
                        let m = (props.transform
                            * Affine::scale_non_uniform(
                                f64::from(scale_x) * f64::from(color_width) / f64::from(width),
                                f64::from(scale_y) * f64::from(color_height) / f64::from(height),
                            ))
                        .as_coeffs();
                        self.push(Item::Image {
                            width,
                            height,
                            rgba,
                            matrix: [
                                m[0] as f32,
                                m[1] as f32,
                                m[2] as f32,
                                m[3] as f32,
                                m[4] as f32,
                                m[5] as f32,
                            ],
                        });
                        recorded = true;
                        census_details = Some((width, height, format, convert));
                    },
                    None,
                    &mut decode_may_continue,
                );
                if let Some((width, height, format, convert)) = census_details {
                    crate::census::finish(
                        decode_timer,
                        width,
                        height,
                        format,
                        census_filters,
                        convert,
                    );
                }
                if !wanted(self) {
                    return;
                }
                if !recorded {
                    self.diagnostics.failed_images += 1;
                    self.skipped += 1;
                }
            }
            // Stencil (image mask) paints: the mask is 1-bit coverage and the paint is a
            // solid colour, so the page draws it as a solid image with the coverage as alpha.
            // Whole scanned books are one big stencil per page (文小刚.pdf: 6084x8420 pt page,
            // one 6084x8420 mask), and skipping it left the page blank.
            Image::Stencil(stencil) => {
                let (source_width, source_height) = (stencil.width(), stencil.height());
                let budget =
                    stencil_budget(source_width, source_height, props.transform, self.detail);
                let hint = stencil_hint(source_width, source_height, budget);
                let census_filters = decode_timer
                    .as_ref()
                    .map(|_| filter_label(stencil.stream()))
                    .unwrap_or_default();
                let keep = self.check.clone();
                let mut decode_may_continue =
                    move || keep.as_ref().is_none_or(|check| check.force());
                let mut census_details: Option<(u32, u32, std::time::Duration)> = None;
                stencil.with_stencil_when(
                    |mask, paint| {
                        if !wanted(self) {
                            return;
                        }
                        let hayro::hayro_interpret::Paint::Color(paint_color) = paint else {
                            // A pattern painted through a mask needs a repetition pass.
                            self.skipped += 1;
                            return;
                        };
                        let [red, green, blue, paint_alpha] = paint_color.to_rgba().to_rgba8();
                        let conversion_started = decode_timer.as_ref().map(|_| Instant::now());
                        let (coverage, width, height, factor_x, factor_y) =
                            shrink_mask(mask.data, mask.width, mask.height, budget);
                        if !wanted(self) {
                            return;
                        }
                        if width < source_width || height < source_height {
                            self.scaled_images += 1;
                        }
                        // The decoder already inverted stencil masks: 255 means paint.
                        let rgba = rgba_from_coverage(
                            &coverage,
                            width,
                            height,
                            [red, green, blue],
                            paint_alpha,
                        );
                        let convert = conversion_started
                            .map_or(std::time::Duration::ZERO, |started| started.elapsed());
                        if !wanted(self) {
                            return;
                        }
                        let local = Affine::scale_non_uniform(
                            f64::from(mask.scale_factors.0) * factor_x,
                            f64::from(mask.scale_factors.1) * factor_y,
                        );
                        let m = (props.transform * local).as_coeffs();
                        self.push(Item::Image {
                            width,
                            height,
                            rgba,
                            matrix: [
                                m[0] as f32,
                                m[1] as f32,
                                m[2] as f32,
                                m[3] as f32,
                                m[4] as f32,
                                m[5] as f32,
                            ],
                        });
                        census_details = Some((width, height, convert));
                    },
                    hint,
                    &mut decode_may_continue,
                );
                if let Some((width, height, convert)) = census_details {
                    crate::census::finish(
                        decode_timer,
                        width,
                        height,
                        "stencil",
                        census_filters,
                        convert,
                    );
                }
            }
        }
    }
}

/// Resolution used when the caller does not say how far it will zoom: twice the page's own
/// pixels, so images stay native up to 200% zoom (D38).
pub const DEFAULT_DETAIL: f32 = 2.0;

/// What a compiled page cost, so the engine can decide when to recompile for a deeper zoom.
#[derive(Clone, Copy, Debug, Default)]
pub struct SceneInfo {
    /// Resolution the page was compiled for (see [`DEFAULT_DETAIL`]).
    pub detail: f32,
    /// Raster images or stencil masks decoded below their encoded resolution.
    pub scaled_images: usize,
    /// Bytes of image pixels in the scene, the part of the cache budget images occupy.
    pub image_bytes: usize,
    /// Actual drawing callbacks that resolved missing or unusable glyphs.
    pub diagnostics: crate::diagnostics::SceneDiagnostics,
}

fn paint_image_bytes(paint: &Paint) -> usize {
    match paint {
        Paint::Image { rgba, .. } => rgba.len(),
        Paint::Solid(_) | Paint::Gradient(_) => 0,
    }
}

fn scene_image_bytes(items: &[Item]) -> usize {
    items
        .iter()
        .map(|item| match item {
            Item::Fill { paint, .. } | Item::Stroke { paint, .. } | Item::Glyph { paint, .. } => {
                paint_image_bytes(paint)
            }
            Item::Image { rgba, .. } => rgba.len(),
            Item::PushMask(mask) => scene_image_bytes(&mask.items),
            Item::PopClip
            | Item::PushClip { .. }
            | Item::PushGroup { .. }
            | Item::PopGroup
            | Item::PopMask => 0,
        })
        .sum()
}

/// Compile one page, reporting the items and how many operations were skipped.
pub fn compile_page(
    pdf: &hayro::hayro_syntax::Pdf,
    page_index: usize,
) -> Result<(PageScene, usize), SceneError> {
    compile_page_at(pdf, page_index, DEFAULT_DETAIL).map(|(scene, skipped, _info)| (scene, skipped))
}

/// Compile one page for a caller that will render it at `detail` times its own resolution.
///
/// `detail` only changes how images are decoded: text and vector items are resolution-free.
/// See [`SceneInfo`] for what the returned metadata means.
pub fn compile_page_at(
    pdf: &hayro::hayro_syntax::Pdf,
    page_index: usize,
    detail: f32,
) -> Result<(PageScene, usize, SceneInfo), SceneError> {
    compile_page_at_inner(pdf, page_index, detail, None)
        .map(|result| result.expect("unconditional scene compilation cannot be cancelled"))
}

/// Compile cooperatively, returning no scene or metadata when demand expires.
///
/// The predicate is sampled at most every 64 operation/glyph boundaries, and
/// before/after interpretation and finalization. It must be cheap and must not
/// acquire renderer/cache locks. Nested Form, Type3 and mask recorders share
/// one irreversible latch. A single stream decode or drawing callback already
/// executing cannot be interrupted here.
pub fn compile_page_at_when(
    pdf: &hayro::hayro_syntax::Pdf,
    page_index: usize,
    detail: f32,
    check: &dyn Fn() -> bool,
) -> Result<Option<(PageScene, usize, SceneInfo)>, SceneError> {
    compile_page_at_inner(pdf, page_index, detail, Some(check))
}

fn compile_page_at_inner<'check>(
    pdf: &hayro::hayro_syntax::Pdf,
    page_index: usize,
    detail: f32,
    check: Option<&'check dyn Fn() -> bool>,
) -> Result<Option<(PageScene, usize, SceneInfo)>, SceneError> {
    let pages = pdf.pages();
    let page = pages.get(page_index).ok_or(SceneError::PageOutOfRange {
        page: page_index,
        count: pages.len(),
    })?;
    let (width, height) = page.render_dimensions();
    let crop_box = page.intersected_crop_box();
    let transform = page.initial_transform(true).to_kurbo();

    let mut device = SceneDevice::with_detail(transform, detail);
    device.check = check.map(|wanted| {
        Rc::new(CompileCheck {
            wanted,
            remaining: Cell::new(64),
            cancelled: Cell::new(false),
        })
    });
    // An already-abandoned request must not decode or record anything.
    if !wanted(&device) {
        return Ok(None);
    }
    let warnings = std::sync::Arc::new(std::sync::Mutex::new(
        crate::diagnostics::SceneDiagnostics::default(),
    ));
    let mut settings = crate::fonts::interpreter_settings();
    settings.warning_sink = {
        let warnings = warnings.clone();
        std::sync::Arc::new(move |warning| {
            warnings
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .observe_warning(warning);
        })
    };
    let cache = hayro::hayro_interpret::InterpreterCache::new_for_document(pdf.instance_id());
    let mut context = hayro::hayro_interpret::Context::new(
        transform,
        crop_box.to_kurbo(),
        &cache,
        page.xref(),
        settings,
    );
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut device);
    // Never turn a cancelled partial recording into a scene, not even metadata.
    if !wanted(&device) {
        return Ok(None);
    }
    let skipped = device.skipped();
    let scaled_images = device.scaled_images();
    let mut diagnostics = device.diagnostics();
    diagnostics.merge(*warnings.lock().unwrap_or_else(|error| error.into_inner()));
    if let Some(group) = page
        .raw()
        .get::<crate::hayro_syntax::object::Dict<'_>>(b"Group")
    {
        if group
            .get::<crate::hayro_syntax::object::Object<'_>>(b"CS")
            .is_some_and(|object| {
                !object
                    .into_name()
                    .is_some_and(|name| &*name == b"DeviceRGB")
            })
        {
            diagnostics.unsupported_compositing += 1;
        }
    }
    let latch = device.check.clone();
    let items = device.finish();
    let image_bytes = scene_image_bytes(&items);
    let before = items.len();
    // `KITAB_SCENE_UNMERGED` keeps the raw clip scopes so a probe can measure
    // what coalescing costs and changes on a real page.
    let items = if std::env::var_os("KITAB_SCENE_UNMERGED").is_some() {
        items
    } else {
        coalesce_clips(items)
    };
    if std::env::var_os("KITAB_SCENE_DEBUG").is_some() {
        eprintln!(
            "scene: {before} items -> {} after clip coalescing",
            items.len()
        );
    }
    // Post-processing can be long on pathological pages; a request that expired
    // while it ran must not publish a scene either.
    if latch.as_ref().is_some_and(|check| !check.force()) {
        return Ok(None);
    }
    Ok(Some((
        PageScene {
            width,
            height,
            items,
        },
        skipped,
        SceneInfo {
            detail,
            scaled_images,
            image_bytes,
            diagnostics,
        },
    )))
}

/// Normalize adjacent equal clipping scopes at every nesting level without
/// cloning paths or image buffers. The winding rule is part of clip identity.
fn coalesce_clips(items: Vec<Item>) -> Vec<Item> {
    crate::clips::coalesce(items)
}
