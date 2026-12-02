//! `PageScene` → `vello::Scene`.
//!
//! The mapping is the one `kitab-render-cpu/src/native.rs` applies to
//! `vello_cpu`, item for item, so the two renderers can be compared pixel for
//! pixel (the gate in G2). Anything it cannot express is reported as
//! [`Unsupported`] rather than drawn wrong: the caller then renders that page
//! with the CPU renderer (G4 turns soft masks into layers).

use kitab_pdf_scene::{FillRule, Gradient, GradientKind, Item, PageScene, Paint};
use vello::Scene;
use vello::kurbo::{Affine, BezPath, Rect, Shape, Stroke};
use vello::peniko::color::{AlphaColor, DynamicColor};
use vello::peniko::{
    BlendMode, Blob, ColorStop, ColorStops, Extend, Fill, Gradient as VelloGradient,
    ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality, ImageSampler,
};

/// A page the GPU cannot draw yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsupported {
    /// A soft mask: its coverage is a nested drawing, which would need a
    /// luminance-mask layer built from a sub-scene (G4).
    SoftMask,
    /// A page with more drawings than vello encodes reliably: it comes out
    /// black instead of reporting anything (M02632: page 9 of ZZZ4 has 233,491
    /// items, 131,522 of them clip pushes and pops, and vello draws nothing).
    /// The page is drawn on the CPU instead, which handles it in a few hundred
    /// milliseconds.
    TooComplex,
}

/// More drawings than this and vello's encoding is not trusted (see
/// [`Unsupported::TooComplex`]). Well above a text page (~4k) and below the
/// pathological ones (233k).
pub const MAX_ITEMS: usize = 50_000;

/// The ceiling a *tile* may reach. A tile has had its clips hoisted and its
/// contents culled, so more drawings fit while the encoder still copes: 233k
/// items of ZZZ4 page 9 come out black, and 102k of the same page — the figure
/// tiles with every clip hoisted — come out *wrong* (probed with `tile_probe`),
/// so a tile is only trusted well below both. Per-item culling, not a higher
/// ceiling, is what will bring the figure tiles onto the GPU.
pub const MAX_TILE_ITEMS: usize = 30_000;

/// The same, for clip layers: vello keeps every clip path it is given.
pub const MAX_CLIPS: usize = 12_000;

/// The gate above, overridable for probes: `KITAB_GPU_MAX_ITEMS=<n>` and
/// `KITAB_GPU_MAX_CLIPS=<n>` (raising it is how a page is bisected while
/// hunting the count at which vello stops drawing).
fn max_items() -> usize {
    limit("KITAB_GPU_MAX_ITEMS", MAX_ITEMS)
}

fn max_clips() -> usize {
    limit("KITAB_GPU_MAX_CLIPS", MAX_CLIPS)
}

fn max_tile_items() -> usize {
    limit("KITAB_GPU_MAX_TILE_ITEMS", MAX_TILE_ITEMS)
}

fn limit(name: &str, fallback: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(fallback)
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SoftMask => f.write_str("soft masks are not on the GPU yet"),
            Self::TooComplex => f.write_str("too many drawings for the GPU encoder"),
        }
    }
}

impl std::error::Error for Unsupported {}

/// Build the vello scene for `page`, whose page units become device pixels
/// after `scale`.
pub fn to_vello(page: &PageScene, scale: f64) -> Result<Scene, Unsupported> {
    to_vello_with(page, Affine::scale(scale))
}

/// How the translation treats a soft mask.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MaskMode {
    /// Report it: the engine draws the page on the CPU instead.
    Refuse,
    /// Approximate it with vello's luminance-mask layer. Probe only — see
    /// [`to_vello_with_luminance_masks`].
    LuminanceLayer,
}

/// Build a scene for `page` with soft masks approximated by vello's
/// luminance-mask layer, so a probe can measure how far that mapping is.
///
/// It is **not** the PDF imaging model: vello multiplies what is already in the
/// layer (`rgba = bg * luminance`, `vello_shaders/shader/fine.wgsl`), while a
/// PDF soft mask multiplies the group drawn *after* the `PushMask`. Only used by
/// `examples/mask_probe.rs`; the engine refuses such pages instead (D21).
pub fn to_vello_with_luminance_masks(page: &PageScene, root: Affine) -> Result<Scene, Unsupported> {
    build(page, root, MaskMode::LuminanceLayer, None, None)
}

/// Build the vello scene for `page` under `root`: page units go through `root`
/// to reach the render target's pixels.
///
/// A whole page uses `Affine::scale(scale)`; a tile of a zoomed page uses
/// `Affine::translate(-tile.origin) * Affine::scale(scale)`, so the tile comes
/// out at the same pixels it would have in the full page (the "tiles on the same
/// path" requirement of G3).
pub fn to_vello_with(page: &PageScene, root: Affine) -> Result<Scene, Unsupported> {
    build(page, root, MaskMode::Refuse, None, None)
}

/// Build the vello scene for the part of `page` that a tile covers: `tile` is
/// the tile's rectangle in page units.
///
/// Everything inside a clip that misses the tile is dropped before encoding.
/// That is what makes a page with a clip around every drawing (ZZZ4 page 9:
/// 233k items, 66k clips) drawable at all: a 512-pixel tile covers a thousandth
/// of the page, so only the drawings near it survive and the encoder sees a
/// scene it can handle (M02632).
pub fn to_vello_tile(page: &PageScene, root: Affine, tile: Rect) -> Result<Scene, Unsupported> {
    build(page, root, MaskMode::Refuse, Some(tile), None)
}

/// [`to_vello_tile`], with `bounds` (from [`PageScene::item_bounds`]) culling
/// the drawings that cannot reach the tile.
///
/// A clip edge is not a drawing: only fills, strokes, glyphs and images are
/// dropped, and only when their own bounds miss the tile. This is what makes a
/// tile deep inside a scatter plot cheap: the plot's clip covers the whole tile
/// (so it is hoisted away), and the dots outside the tile go with it.
pub fn to_vello_tile_culled(
    page: &PageScene,
    root: Affine,
    tile: Rect,
    bounds: &[Option<Rect>],
) -> Result<Scene, Unsupported> {
    build(page, root, MaskMode::Refuse, Some(tile), Some(bounds))
}

/// Whether an item paints something (and so may be culled by its own bounds).
fn draws(item: &Item) -> bool {
    matches!(
        item,
        Item::Fill { .. } | Item::Stroke { .. } | Item::Glyph { .. } | Item::Image { .. }
    )
}

/// Drop clip pairs whose body has no surviving drawing.
///
/// `items` must be balanced (every `PushClip` has its `PopClip` later), which is
/// what [`keep_mask`] leaves behind. A pair is dropped whole, so the result is
/// balanced too.
fn drop_empty_clips(items: Vec<&Item>) -> Vec<&Item> {
    let mut drop = vec![false; items.len()];
    // (index of the push, whether any drawing inside it survived so far)
    let mut open: Vec<(usize, bool)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        match item {
            Item::PushClip(_) => open.push((index, false)),
            Item::PopClip => {
                let Some((push, has_content)) = open.pop() else {
                    continue;
                };
                if has_content {
                    if let Some((_, parent)) = open.last_mut() {
                        *parent = true;
                    }
                } else {
                    drop[push] = true;
                    drop[index] = true;
                }
            }
            _ if draws(item) => {
                for (_, has_content) in &mut open {
                    *has_content = true;
                }
            }
            _ => {}
        }
    }
    items
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !drop[*index])
        .map(|(_, item)| item)
        .collect()
}

/// Which items of `items` a tile with `area` (page units) can see.
///
/// Two things go, and both are pixel-exact *for this tile*:
///
/// - a clip that misses the tile entirely takes everything inside it with it,
/// - a clip that contains the tile clips nothing here, so its layer is dropped
///   (this is what makes the figure pages drawable: 66k clips that all cover
///   the whole figure, one per dot, become no layer at all).
fn keep_mask(items: &[Item], area: Rect) -> Vec<bool> {
    #[derive(Clone, Copy)]
    enum Effect {
        /// The clip narrows the visible area to this rectangle.
        Narrow(Rect),
        /// The clip covers the whole tile: it clips nothing here.
        NoOp,
        /// The clip misses the tile: everything inside is dropped.
        Skip,
    }

    let mut keep = vec![true; items.len()];
    // What each open clip did, so a pop can undo it.
    let mut effects: Vec<Effect> = Vec::new();
    let mut current = area;
    let mut skip = 0usize;
    for (index, item) in items.iter().enumerate() {
        match item {
            Item::PushClip(path) => {
                if skip > 0 {
                    skip += 1;
                    keep[index] = false;
                    effects.push(Effect::Skip);
                    continue;
                }
                let boxed = path.bounding_box();
                if boxed.contains_rect(area) {
                    // Every pixel of this tile is inside the clip: no layer.
                    keep[index] = false;
                    effects.push(Effect::NoOp);
                    continue;
                }
                let next = current.intersect(boxed);
                if next.width() <= 0.0 || next.height() <= 0.0 {
                    skip = 1;
                    keep[index] = false;
                    effects.push(Effect::Skip);
                } else {
                    current = next;
                    keep[index] = true;
                    effects.push(Effect::Narrow(current));
                }
            }
            Item::PopClip => match effects.pop() {
                Some(Effect::Skip) => {
                    skip = skip.saturating_sub(1);
                    keep[index] = false;
                }
                Some(Effect::NoOp) => keep[index] = false,
                Some(Effect::Narrow(_)) | None => {
                    keep[index] = true;
                    current = area;
                    for effect in effects.iter().rev() {
                        if let Effect::Narrow(rect) = effect {
                            current = current.intersect(*rect);
                        }
                    }
                }
            },
            _ => keep[index] = skip == 0,
        }
    }
    keep
}

/// How many items a tile keeps, and how many clips it keeps: the numbers that
/// decide whether a page too big for the whole-page path can still be drawn as
/// tiles (probe and tests).
pub fn kept_items(page: &PageScene, tile: Rect) -> (usize, usize) {
    kept_items_inner(page, tile, None)
}

/// [`kept_items`] after culling by per-item bounds.
pub fn kept_items_culled(page: &PageScene, tile: Rect, bounds: &[Option<Rect>]) -> (usize, usize) {
    kept_items_inner(page, tile, Some(bounds))
}

fn kept_items_inner(
    page: &PageScene,
    tile: Rect,
    bounds: Option<&[Option<Rect>]>,
) -> (usize, usize) {
    let kept = keep_mask(&page.items, tile);
    let alive = |index: usize, item: &Item| -> bool {
        if !kept[index] {
            return false;
        }
        if !draws(item) {
            return true;
        }
        match bounds.and_then(|bounds| bounds.get(index).copied().flatten()) {
            Some(bbox) => !bbox.intersect(tile).is_zero_area(),
            None => true,
        }
    };
    let mut items = 0;
    let mut clips = 0;
    for (index, item) in page.items.iter().enumerate() {
        if !alive(index, item) {
            continue;
        }
        items += 1;
        if matches!(item, Item::PushClip(_)) {
            clips += 1;
        }
    }
    (items, clips)
}

fn build(
    page: &PageScene,
    root: Affine,
    mode: MaskMode,
    tile: Option<Rect>,
    bounds: Option<&[Option<Rect>]>,
) -> Result<Scene, Unsupported> {
    let kept = tile.map(|area| keep_mask(&page.items, area));
    let tile_area =
        tile.unwrap_or_else(|| Rect::new(0.0, 0.0, f64::from(page.width), f64::from(page.height)));
    let mut items: Vec<&Item> = match &kept {
        Some(kept) => page
            .items
            .iter()
            .zip(kept)
            .enumerate()
            .filter(|(index, (item, keep))| {
                if !**keep {
                    return false;
                }
                // Only a drawing can be culled by its own bounds: a clip edge
                // taken out alone would unbalance the layer stack.
                if !draws(item) {
                    return true;
                }
                match bounds.and_then(|bounds| bounds.get(*index).copied().flatten()) {
                    Some(bbox) => !bbox.intersect(tile_area).is_zero_area(),
                    None => true,
                }
            })
            .map(|(_, (item, _))| item)
            .collect(),
        None => page.items.iter().collect(),
    };
    // A clip whose whole body was culled draws nothing: drop the pair, or every
    // dot of a scatter plot still leaves a clip layer behind (ZZZ4 page 9 keeps
    // 66k of them otherwise, and the encoder gives up).
    if bounds.is_some() {
        items = drop_empty_clips(items);
    }
    // Count before encoding: vello does not report "this is too much", it just
    // draws nothing, and a black page is worse than a slow one. A tile has been
    // culled already, so it is allowed the higher ceiling.
    let limit = if kept.is_some() {
        max_tile_items()
    } else {
        max_items()
    };
    if items.len() > limit {
        return Err(Unsupported::TooComplex);
    }
    let clips = items
        .iter()
        .filter(|item| matches!(item, Item::PushClip(_)))
        .count();
    if clips > max_clips() {
        return Err(Unsupported::TooComplex);
    }
    let mut scene = Scene::new();
    let page_rect = Rect::new(0.0, 0.0, f64::from(page.width), f64::from(page.height));
    // Clips and groups both push a vello layer; a group at alpha 1 pushes none,
    // so remember which pushes were groups to pop the right one.
    let mut groups: Vec<bool> = Vec::new();
    draw_items(&mut scene, &items, page_rect, root, mode, &mut groups)?;
    Ok(scene)
}

fn draw_items(
    scene: &mut Scene,
    items: &[&Item],
    page_rect: Rect,
    root: Affine,
    mode: MaskMode,
    groups: &mut Vec<bool>,
) -> Result<(), Unsupported> {
    for item in items {
        match *item {
            Item::Fill { path, paint, rule } => {
                let brush = Brush::new(paint);
                draw_fill(
                    scene,
                    fill_rule(*rule),
                    root,
                    &brush,
                    item_brush_transform(paint),
                    path,
                );
            }
            Item::Stroke { path, paint, width } => {
                let brush = Brush::new(paint);
                let stroke = Stroke::new(*width);
                brush.stroke(scene, &stroke, root, item_brush_transform(paint), path);
            }
            Item::Glyph {
                outline,
                transform,
                paint,
            } => {
                let brush = Brush::new(paint);
                draw_fill(
                    scene,
                    Fill::NonZero,
                    root * *transform,
                    &brush,
                    item_brush_transform(paint),
                    outline,
                );
            }
            Item::Image {
                width,
                height,
                rgba,
                matrix,
            } => {
                let brush = Brush::Image(image_brush(*width, *height, rgba));
                if let Brush::Image(image) = &brush {
                    // The matrix maps image pixels onto the page; vello draws the
                    // image's pixel rect through the transform we give it.
                    scene.draw_image(image, root * affine(*matrix));
                }
            }
            Item::PushClip(path) => scene.push_clip_layer(Fill::NonZero, root, path),
            Item::PopClip => scene.pop_layer(),
            Item::PushGroup { alpha } => {
                let pushed = *alpha < 1.0;
                if pushed {
                    scene.push_layer(
                        Fill::NonZero,
                        BlendMode::default(),
                        *alpha,
                        root,
                        &page_rect,
                    );
                }
                groups.push(pushed);
            }
            Item::PopGroup => {
                if groups.pop().unwrap_or(false) {
                    scene.pop_layer();
                }
            }
            Item::PushMask(mask) => match mode {
                MaskMode::Refuse => return Err(Unsupported::SoftMask),
                MaskMode::LuminanceLayer => {
                    // vello's layer masks what is already drawn, so the mask is
                    // applied here and now; the masked group keeps drawing as
                    // usual. That is why this mode is a probe, not the real thing.
                    scene.push_luminance_mask_layer(Fill::NonZero, 1.0, root, &page_rect);
                    let mask_items: Vec<&Item> = mask.items.iter().collect();
                    draw_items(scene, &mask_items, page_rect, root, mode, groups)?;
                    scene.pop_layer();
                }
            },
            // In luminance-mask mode the mask was applied at `PushMask` and the
            // group itself is ordinary drawing, so there is nothing to pop.
            Item::PopMask => {}
        }
    }
    Ok(())
}

/// One paint, ready for a vello brush.
enum Brush {
    Solid(DynamicColor),
    Gradient(VelloGradient),
    /// An image brush and, when the paint is not a standalone [`Item::Image`],
    /// the transform that maps image pixels onto the page.
    Image(ImageBrush),
}

impl Brush {
    fn new(paint: &Paint) -> Self {
        match paint {
            Paint::Solid(color) => Self::Solid(solid(color.rgba)),
            Paint::Gradient(gradient) => Self::Gradient(gradient_brush(gradient)),
            Paint::Image {
                width,
                height,
                rgba,
                ..
            } => Self::Image(image_brush(*width, *height, rgba)),
        }
    }

    fn stroke(
        &self,
        scene: &mut Scene,
        stroke: &Stroke,
        transform: Affine,
        brush_transform: Option<Affine>,
        path: &BezPath,
    ) {
        match self {
            Self::Solid(color) => scene.stroke(stroke, transform, color, brush_transform, path),
            Self::Gradient(gradient) => {
                scene.stroke(stroke, transform, gradient, brush_transform, path)
            }
            Self::Image(image) => scene.stroke(stroke, transform, image, brush_transform, path),
        }
    }
}

/// The transform an image paint needs (`Paint::Image` maps pixels to the page);
/// `None` for solid and gradient paints, which are in page space.
fn item_brush_transform(paint: &Paint) -> Option<Affine> {
    match paint {
        Paint::Image { matrix, .. } => Some(affine(*matrix)),
        _ => None,
    }
}

fn draw_fill(
    scene: &mut Scene,
    style: Fill,
    transform: Affine,
    brush: &Brush,
    brush_transform: Option<Affine>,
    path: &BezPath,
) {
    match brush {
        Brush::Solid(color) => scene.fill(style, transform, color, brush_transform, path),
        Brush::Gradient(gradient) => scene.fill(style, transform, gradient, brush_transform, path),
        Brush::Image(image) => scene.fill(style, transform, image, brush_transform, path),
    }
}

fn fill_rule(rule: FillRule) -> Fill {
    match rule {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

/// A straight-alpha colour, quantised to 8 bits exactly as the CPU renderer
/// does, so the two agree on the palette.
fn solid(rgba: [f32; 4]) -> DynamicColor {
    let [r, g, b, a] = rgba;
    let to8 = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    DynamicColor::from_alpha_color(AlphaColor::from_rgba8(to8(r), to8(g), to8(b), to8(a)))
}

fn gradient_brush(gradient: &Gradient) -> VelloGradient {
    let stops: Vec<ColorStop> = gradient
        .stops
        .iter()
        .map(|stop| ColorStop {
            offset: stop.offset,
            color: solid(stop.color.rgba),
        })
        .collect();
    let mut brush = match gradient.kind {
        GradientKind::Linear { start, end } => VelloGradient::new_linear(
            (f64::from(start[0]), f64::from(start[1])),
            (f64::from(end[0]), f64::from(end[1])),
        ),
        GradientKind::Radial {
            start_center,
            start_radius,
            end_center,
            end_radius,
        } => VelloGradient::new_two_point_radial(
            (f64::from(start_center[0]), f64::from(start_center[1])),
            start_radius,
            (f64::from(end_center[0]), f64::from(end_center[1])),
            end_radius,
        ),
    };
    brush.stops = ColorStops::from(stops.as_slice());
    brush.extend = if gradient.repeat {
        Extend::Repeat
    } else {
        Extend::Pad
    };
    brush
}

fn image_brush(width: u32, height: u32, rgba: &[u8]) -> ImageBrush {
    let image = ImageData {
        data: Blob::from(rgba.to_vec()),
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: width.max(1),
        height: height.max(1),
    };
    ImageBrush {
        image,
        sampler: ImageSampler::default()
            .with_extend(Extend::Pad)
            .with_quality(ImageQuality::Medium),
    }
}

fn affine(matrix: [f32; 6]) -> Affine {
    Affine::new([
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    ])
}
