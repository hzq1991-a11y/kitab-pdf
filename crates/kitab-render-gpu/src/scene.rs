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
    /// The mask has a transfer function the GPU cannot express safely yet.
    SoftMask,
    /// A page with more drawings than vello encodes reliably: it comes out
    /// black instead of reporting anything (M02632: page 9 of ZZZ4 has 233,491
    /// items, 131,522 of them clip pushes and pops, and vello draws nothing).
    /// The page is drawn on the CPU instead, which handles it in a few hundred
    /// milliseconds.
    TooComplex,
    /// A source image (or its visible crop) cannot fit Vello's image atlas.
    /// Vello otherwise silently omits it while reporting a successful render.
    ImageAtlas,
    /// Vello 0.12 cannot preserve the backdrop of blend layers inside clips (#1198).
    BlendClip,
}

/// The image-atlas side limit in vello_encoding 0.12. Larger resources must
/// fail before encoding so the caller can draw them on the CPU instead.
const MAX_IMAGE_SIDE: u32 = 8192;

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

/// Shared image payloads for one encode.
///
/// Several encodings of the same scene (a zoom step inside one detail tier, or
/// the chunks of a page too big for one vello scene) can hand the same image
/// bytes back instead of copying them again. An implementation must return a
/// blob holding exactly `rgba`; the renderer only reads it.
pub trait ImagePayloads: Sync {
    /// The pixels of this image, copied at most once per implementation.
    fn blob(&self, width: u32, height: u32, rgba: &[u8]) -> Blob<u8>;

    /// Return an existing whole-image payload without copying on a miss.
    /// Tiles can reuse an image already encoded for the page picture; a cold
    /// tile must retain its small crop instead of creating a whole-page copy.
    fn cached_blob(&self, _width: u32, _height: u32, _rgba: &[u8]) -> Option<Blob<u8>> {
        None
    }
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SoftMask => f.write_str(
                "colored luminosity masks or transfer functions need fallback rendering",
            ),
            Self::TooComplex => f.write_str("too many drawings for the GPU encoder"),
            Self::ImageAtlas => f.write_str("image exceeds the GPU image atlas"),
            Self::BlendClip => f.write_str("GPU blend layers inside clips need CPU rendering"),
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
    /// Isolate the source, then apply the completed mask at its closing edge.
    Native,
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
    build(page, root, MaskMode::LuminanceLayer, None, None, None)
}

/// Build the vello scene for `page` under `root`: page units go through `root`
/// to reach the render target's pixels.
///
/// A whole page uses `Affine::scale(scale)`; a tile of a zoomed page uses
/// `Affine::translate(-tile.origin) * Affine::scale(scale)`, so the tile comes
/// out at the same pixels it would have in the full page (the "tiles on the same
/// path" requirement of G3).
pub fn to_vello_with(page: &PageScene, root: Affine) -> Result<Scene, Unsupported> {
    to_vello_with_payloads(page, root, None)
}

/// [`to_vello_with`], reusing image bytes the caller already copied.
pub fn to_vello_with_payloads(
    page: &PageScene,
    root: Affine,
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<Scene, Unsupported> {
    build(page, root, MaskMode::Native, None, None, payloads)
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
    build(page, root, MaskMode::Native, Some(tile), None, None)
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
    to_vello_tile_culled_payloads(page, root, tile, bounds, None)
}

/// [`to_vello_tile_culled`], reusing image bytes across tiles and encodes.
pub fn to_vello_tile_culled_payloads(
    page: &PageScene,
    root: Affine,
    tile: Rect,
    bounds: &[Option<Rect>],
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<Scene, Unsupported> {
    build(
        page,
        root,
        MaskMode::Native,
        Some(tile),
        Some(bounds),
        payloads,
    )
}

/// Whether an item paints something (and so may be culled by its own bounds).
fn draws(item: &Item) -> bool {
    matches!(
        item,
        Item::Fill { .. } | Item::Stroke { .. } | Item::Glyph { .. } | Item::Image { .. }
    )
}

pub use kitab_pdf_scene::SceneIndex;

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
            Item::PushClip { .. } => open.push((index, false)),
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

/// Recognize a single closed axis-aligned rectangle without approximating curves,
/// accepting either an implicit closing edge or an explicit line back to the start.
fn axis_aligned_rect(path: &BezPath) -> Option<Rect> {
    use vello::kurbo::PathEl;

    let [
        PathEl::MoveTo(p0),
        PathEl::LineTo(p1),
        PathEl::LineTo(p2),
        PathEl::LineTo(p3),
        tail @ ..,
    ] = path.elements()
    else {
        return None;
    };
    match tail {
        [PathEl::ClosePath] => {}
        [PathEl::LineTo(end), PathEl::ClosePath] if end == p0 => {}
        _ => return None,
    }
    let corners = [*p0, *p1, *p2, *p3];
    if corners.iter().any(|p| !p.x.is_finite() || !p.y.is_finite())
        || corners
            .iter()
            .enumerate()
            .any(|(index, point)| corners[..index].contains(point))
    {
        return None;
    }
    for index in 0..4 {
        let (a, b) = (corners[index], corners[(index + 1) % 4]);
        if (a.x == b.x) == (a.y == b.y) {
            return None;
        }
    }
    Some(path.bounding_box())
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
            Item::PushClip { path, .. } => {
                if skip > 0 {
                    skip += 1;
                    keep[index] = false;
                    effects.push(Effect::Skip);
                    continue;
                }
                let boxed = path.bounding_box();
                if axis_aligned_rect(path).is_some_and(|rect| rect.contains_rect(area)) {
                    // A bounding box cannot prove this for a curved, concave or
                    // multi-contour path. Only an actual rectangle is hoisted.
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
        if matches!(item, Item::PushClip { .. }) {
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
    payloads: Option<&(dyn ImagePayloads + Sync)>,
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
    build_filtered(page, root, mode, tile, items, payloads)
}

/// Compatibility entry for [`SceneIndex`] tiles. Keeping this separate from
/// the legacy bounds slice lets existing callers retain their exact path while
/// the engine opts into the logarithmically queried index.
pub fn to_vello_tile_indexed_payloads(
    page: &PageScene,
    root: Affine,
    tile: Rect,
    index: &SceneIndex,
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<Scene, Unsupported> {
    let Some(items) = index.plan(page, tile) else {
        let bounds = page.item_bounds();
        return build(
            page,
            root,
            MaskMode::Native,
            Some(tile),
            Some(&bounds),
            payloads,
        );
    };
    build_filtered(page, root, MaskMode::Native, Some(tile), items, payloads)
}

fn build_filtered(
    page: &PageScene,
    root: Affine,
    mode: MaskMode,
    tile: Option<Rect>,
    items: Vec<&Item>,
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<Scene, Unsupported> {
    // Masks become additional drawings when their scopes close. Include their
    // nested content and generated layers in the same encoder safety budget.
    let (item_count, layers) = requirements(&items, mode, 0, 0)?;
    let limit = if tile.is_some() {
        max_tile_items()
    } else {
        max_items()
    };
    if item_count > limit || layers > max_clips() {
        return Err(Unsupported::TooComplex);
    }
    let mut scene = Scene::new();
    let page_rect = Rect::new(0.0, 0.0, f64::from(page.width), f64::from(page.height));
    // Clips and groups both push Vello layers; track group nesting separately
    // so malformed group pops cannot consume a clip layer.
    let mut groups: Vec<bool> = Vec::new();
    draw_items(
        &mut scene,
        &items,
        page_rect,
        root,
        mode,
        &mut groups,
        tile,
        payloads,
    )?;
    Ok(scene)
}

/// Count nested mask content before encoding. Vello's silent-overflow limits
/// apply to the completed encoding, not only the page's outer item vector.
fn requirements(
    items: &[&Item],
    mode: MaskMode,
    depth: usize,
    inherited_clips: usize,
) -> Result<(usize, usize), Unsupported> {
    if depth > 64 || items.len() > max_items() {
        return Err(Unsupported::TooComplex);
    }
    let mut count = items.len();
    let mut layers = 0;
    // #1198 concerns a blend opened while a clip is active, not unrelated
    // sibling scopes or a clip opened inside an already established blend.
    // Mask drawings are encoded under their caller's still-active clips.
    let mut clips = inherited_clips;
    for item in items {
        match item {
            Item::PushClip { .. } => {
                layers += 1;
                clips += 1;
            }
            Item::PopClip => clips = clips.saturating_sub(1).max(inherited_clips),
            Item::PushGroup { blend_mode, .. } => {
                layers += 1;
                if clips != 0 && *blend_mode != kitab_pdf_scene::BlendMode::Normal {
                    return Err(Unsupported::BlendClip);
                }
            }
            Item::PushMask(mask) => {
                if mode == MaskMode::Native
                    && (!mask.has_grayscale_luminosity()
                        || mask.transfer.as_ref().is_some_and(|transfer| {
                            transfer
                                .iter()
                                .enumerate()
                                .any(|(index, value)| usize::from(*value) != index)
                        }))
                {
                    return Err(Unsupported::SoftMask);
                }
                let nested: Vec<_> = mask.items.iter().collect();
                let (nested_count, nested_layers) = requirements(&nested, mode, depth + 1, clips)?;
                // Source isolation + the mask-composition layer, their closes,
                // and a possible backdrop isolation are generated here too.
                count += nested_count + 6;
                layers += nested_layers + 2 + usize::from(mask.background.is_some());
            }
            _ => {}
        }
    }
    Ok((count, layers))
}

fn draw_items(
    scene: &mut Scene,
    items: &[&Item],
    page_rect: Rect,
    root: Affine,
    mode: MaskMode,
    groups: &mut Vec<bool>,
    tile: Option<Rect>,
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<(), Unsupported> {
    let mut masks = Vec::new();
    // These layers establish compositing, not clipping. Their edges must lie
    // beyond the target's pixel centers, otherwise a fractional page edge
    // multiplies coverage again at each pop (including the mask's own pop).
    let canvas = root
        .transform_rect_bbox(tile.map_or(page_rect, |tile| page_rect.union(tile)))
        .expand()
        .inflate(1.0, 1.0);
    for item in items {
        match *item {
            Item::Fill { path, paint, rule } => {
                let brush = Brush::new(paint, payloads)?;
                draw_fill(
                    scene,
                    fill_rule(*rule),
                    root,
                    &brush,
                    item_brush_transform(paint, Affine::IDENTITY),
                    path,
                );
            }
            Item::Stroke {
                path,
                paint,
                stroke,
                transform,
            } => {
                let brush = Brush::new(paint, payloads)?;
                if stroke.width == 0.0 {
                    let (path, stroke) = device_hairline(path, stroke, root * *transform);
                    brush.stroke(
                        scene,
                        &stroke,
                        Affine::IDENTITY,
                        item_brush_transform(paint, root),
                        &path,
                    );
                } else {
                    brush.stroke(
                        scene,
                        stroke,
                        root * *transform,
                        item_brush_transform(paint, transform.inverse()),
                        path,
                    );
                }
            }
            Item::Glyph {
                outline,
                transform,
                paint,
            } => {
                let brush = Brush::new(paint, payloads)?;
                draw_fill(
                    scene,
                    Fill::NonZero,
                    root * *transform,
                    &brush,
                    item_brush_transform(paint, transform.inverse()),
                    outline,
                );
            }
            Item::Image {
                width,
                height,
                rgba,
                matrix,
            } => {
                if let Some((image, image_transform)) =
                    standalone_image(*width, *height, rgba, affine(*matrix), tile, payloads)?
                {
                    scene.draw_image(&image, root * image_transform);
                }
            }
            Item::PushClip { path, rule } => scene.push_clip_layer(fill_rule(*rule), root, path),
            Item::PopClip => scene.pop_layer(),
            Item::PushGroup { alpha, blend_mode } => {
                scene.push_layer(
                    Fill::NonZero,
                    pdf_blend(*blend_mode),
                    *alpha,
                    Affine::IDENTITY,
                    &canvas,
                );
                groups.push(true);
            }
            Item::PopGroup => {
                if groups.pop().unwrap_or(false) {
                    scene.pop_layer();
                }
            }
            Item::PushMask(mask) => match mode {
                MaskMode::Native => {
                    // A PDF mask applies once to the complete source. Keep the
                    // page backdrop outside this layer, including overlapping
                    // glyphs and any masks nested within the source.
                    scene.push_layer(
                        Fill::NonZero,
                        BlendMode::default(),
                        1.0,
                        Affine::IDENTITY,
                        &canvas,
                    );
                    masks.push(mask.as_ref());
                }
                MaskMode::LuminanceLayer => {
                    scene.push_luminance_mask_layer(Fill::NonZero, 1.0, root, &page_rect);
                    let mask_items: Vec<&Item> = mask.items.iter().collect();
                    draw_items(
                        scene,
                        &mask_items,
                        page_rect,
                        root,
                        mode,
                        groups,
                        tile,
                        payloads,
                    )?;
                    scene.pop_layer();
                }
            },
            Item::PopMask => {
                if let Some(mask) = masks.pop() {
                    match mask.kind {
                        kitab_pdf_scene::MaskKind::Luminosity => {
                            scene.push_luminance_mask_layer(
                                Fill::NonZero,
                                1.0,
                                Affine::IDENTITY,
                                &canvas,
                            );
                        }
                        kitab_pdf_scene::MaskKind::Alpha => {
                            scene.push_layer(
                                Fill::NonZero,
                                vello::peniko::Compose::DestIn,
                                1.0,
                                Affine::IDENTITY,
                                &canvas,
                            );
                        }
                    }
                    let background = (mask.kind == kitab_pdf_scene::MaskKind::Luminosity)
                        .then_some(mask.background)
                        .flatten();
                    if let Some(background) = background {
                        let brush = Brush::new(&Paint::Solid(background), payloads)?;
                        draw_fill(
                            scene,
                            Fill::NonZero,
                            Affine::IDENTITY,
                            &brush,
                            None,
                            &canvas.to_path(0.1),
                        );
                        scene.push_layer(
                            Fill::NonZero,
                            BlendMode::default(),
                            1.0,
                            Affine::IDENTITY,
                            &canvas,
                        );
                    }
                    let mask_items: Vec<&Item> = mask.items.iter().collect();
                    draw_items(
                        scene,
                        &mask_items,
                        page_rect,
                        root,
                        mode,
                        groups,
                        tile,
                        payloads,
                    )?;
                    if background.is_some() {
                        scene.pop_layer();
                    }
                    scene.pop_layer(); // Mask the completed source, not the page backdrop.
                    scene.pop_layer(); // Composite the masked source onto the page.
                }
            }
        }
    }
    Ok(())
}

/// Hairlines keep a one-pixel device-space width even under a non-uniform CTM.
/// Dash the user-space centerline first so its pattern still follows PDF distances.
fn device_hairline(path: &BezPath, stroke: &Stroke, transform: Affine) -> (BezPath, Stroke) {
    let mut path = if stroke.dash_pattern.is_empty() {
        path.clone()
    } else {
        BezPath::from_vec(
            vello::kurbo::dash(
                path.elements().iter().copied(),
                stroke.dash_offset,
                &stroke.dash_pattern,
            )
            .collect(),
        )
    };
    path.apply_affine(transform);
    let mut stroke = stroke.clone();
    stroke.width = 1.0;
    stroke.dash_pattern.clear();
    stroke.dash_offset = 0.0;
    (path, stroke)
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
    fn new(
        paint: &Paint,
        payloads: Option<&(dyn ImagePayloads + Sync)>,
    ) -> Result<Self, Unsupported> {
        Ok(match paint {
            Paint::Solid(color) => Self::Solid(solid(color.rgba)),
            Paint::Gradient(gradient) => Self::Gradient(gradient_brush(gradient)),
            Paint::Image {
                width,
                height,
                rgba,
                ..
            } => Self::Image(image_brush(*width, *height, rgba, payloads)?),
        })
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

/// Convert page-space paints to the geometry's local coordinates. Vello then
/// composes this with the geometry transform, applying the page transform once.
fn item_brush_transform(paint: &Paint, page_to_local: Affine) -> Option<Affine> {
    match paint {
        Paint::Solid(_) => None,
        Paint::Gradient(_) => Some(page_to_local),
        Paint::Image { matrix, .. } => Some(page_to_local * affine(*matrix)),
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

fn pdf_blend(mode: kitab_pdf_scene::BlendMode) -> BlendMode {
    use kitab_pdf_scene::BlendMode as Pdf;
    use vello::peniko::Mix;
    match mode {
        Pdf::Normal => Mix::Normal,
        Pdf::Multiply => Mix::Multiply,
        Pdf::Screen => Mix::Screen,
        Pdf::Overlay => Mix::Overlay,
        Pdf::Darken => Mix::Darken,
        Pdf::Lighten => Mix::Lighten,
        Pdf::ColorDodge => Mix::ColorDodge,
        Pdf::ColorBurn => Mix::ColorBurn,
        Pdf::HardLight => Mix::HardLight,
        Pdf::SoftLight => Mix::SoftLight,
        Pdf::Difference => Mix::Difference,
        Pdf::Exclusion => Mix::Exclusion,
        Pdf::Hue => Mix::Hue,
        Pdf::Saturation => Mix::Saturation,
        Pdf::Color => Mix::Color,
        Pdf::Luminosity => Mix::Luminosity,
    }
    .into()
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

/// A standalone image can be cropped because its pixel rectangle is also its
/// drawing geometry. Image paints keep their full resource and Extend::Pad semantics.
fn standalone_image(
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: Affine,
    tile: Option<Rect>,
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<Option<(ImageBrush, Affine)>, Unsupported> {
    let Some(tile) = tile else {
        return Ok(Some((image_brush(width, height, rgba, payloads)?, matrix)));
    };
    let inverse = matrix.inverse();
    if !inverse.is_finite() {
        // A degenerate transform has no reliable source crop. Keep the existing
        // geometry and let the normal atlas-size check decide whether it is usable.
        return Ok(Some((image_brush(width, height, rgba, payloads)?, matrix)));
    }
    let source = inverse.transform_rect_bbox(tile);
    if ![source.x0, source.y0, source.x1, source.y1]
        .iter()
        .all(|value| value.is_finite())
    {
        return Err(Unsupported::ImageAtlas);
    }
    // The inverse of a rotated/sheared tile is a parallelogram. Its bounding
    // rectangle conservatively contains every sample. One source pixel beyond
    // each rounded edge keeps Medium-quality bilinear sampling unchanged.
    let x0 = (source.x0.floor() - 1.0).clamp(0.0, f64::from(width)) as u32;
    let y0 = (source.y0.floor() - 1.0).clamp(0.0, f64::from(height)) as u32;
    let x1 = (source.x1.ceil() + 1.0).clamp(0.0, f64::from(width)) as u32;
    let y1 = (source.y1.ceil() + 1.0).clamp(0.0, f64::from(height)) as u32;
    if x0 >= x1 || y0 >= y1 {
        return Ok(None);
    }
    let (crop_width, crop_height) = (x1 - x0, y1 - y0);
    check_image_size(crop_width, crop_height)?;
    let stride = (width as usize)
        .checked_mul(4)
        .ok_or(Unsupported::ImageAtlas)?;
    let expected = stride
        .checked_mul(height as usize)
        .ok_or(Unsupported::ImageAtlas)?;
    if rgba.len() < expected {
        return Err(Unsupported::ImageAtlas);
    }
    // A page picture may already have copied and uploaded this exact image.
    // Query only: a cold tile must not allocate a whole source to warm the cache.
    // Keep oversized sources on the crop path, where their visible part fits.
    if width <= MAX_IMAGE_SIDE
        && height <= MAX_IMAGE_SIDE
        && let Some(blob) = payloads.and_then(|source| source.cached_blob(width, height, rgba))
    {
        return Ok(Some((image_brush_from_blob(width, height, blob), matrix)));
    }
    let row_bytes = crop_width as usize * 4;
    #[cfg(feature = "copy-metrics")]
    let copy_started = crate::copy_metrics::start();
    let mut pixels = Vec::with_capacity(row_bytes * crop_height as usize);
    for y in y0..y1 {
        let start = y as usize * stride + x0 as usize * 4;
        pixels.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    #[cfg(feature = "copy-metrics")]
    crate::copy_metrics::copied(
        copy_started,
        pixels.len(),
        true,
        crop_width == width && crop_height == height,
    );
    let image = image_brush_from_pixels(crop_width, crop_height, pixels);
    // Cropped pixel (0,0) was source (x0,y0); retain the original affine,
    // including its rotation/shear, rather than rebuilding an axis-aligned one.
    let transform = matrix * Affine::translate((f64::from(x0), f64::from(y0)));
    Ok(Some((image, transform)))
}

fn check_image_size(width: u32, height: u32) -> Result<(), Unsupported> {
    if width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
        #[cfg(feature = "copy-metrics")]
        crate::copy_metrics::rejected();
        return Err(Unsupported::ImageAtlas);
    }
    Ok(())
}

fn image_brush(
    width: u32,
    height: u32,
    rgba: &[u8],
    payloads: Option<&(dyn ImagePayloads + Sync)>,
) -> Result<ImageBrush, Unsupported> {
    check_image_size(width, height)?;
    let data = match payloads {
        // The provider copies on a miss and counts that copy itself; a hit
        // moves no bytes.
        Some(payloads) => payloads.blob(width, height, rgba),
        None => {
            #[cfg(feature = "copy-metrics")]
            let copy_started = crate::copy_metrics::start();
            let pixels = rgba.to_vec();
            #[cfg(feature = "copy-metrics")]
            crate::copy_metrics::copied(copy_started, pixels.len(), false, true);
            Blob::from(pixels)
        }
    };
    Ok(image_brush_from_blob(width, height, data))
}

fn image_brush_from_pixels(width: u32, height: u32, pixels: Vec<u8>) -> ImageBrush {
    image_brush_from_blob(width, height, Blob::from(pixels))
}

fn image_brush_from_blob(width: u32, height: u32, data: Blob<u8>) -> ImageBrush {
    let image = ImageData {
        data,
        format: ImageFormat::Rgba8,
        alpha_type: ImageAlphaType::Alpha,
        width: width.max(1),
        height: height.max(1),
    };
    ImageBrush {
        image,
        sampler: ImageSampler::default()
            .with_extend(Extend::Pad)
            .with_quality(if kitab_pdf_scene::sampling::nearest() {
                ImageQuality::Low
            } else {
                ImageQuality::Medium
            }),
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

#[cfg(test)]
mod index_tests {
    use super::*;
    use kitab_pdf_scene::{Color, MaskKind, MaskScene, Paint};

    fn path(rect: Rect) -> BezPath {
        BezPath::from_vec(rect.path_elements(0.1).collect())
    }

    fn fill(rect: Rect) -> Item {
        Item::Fill {
            path: path(rect),
            paint: Paint::Solid(Color::BLACK),
            rule: FillRule::NonZero,
        }
    }

    fn clip(rect: Rect) -> Item {
        Item::PushClip {
            path: path(rect),
            rule: FillRule::NonZero,
        }
    }

    fn page(items: Vec<Item>) -> PageScene {
        PageScene {
            width: 400.0,
            height: 400.0,
            items,
        }
    }

    fn legacy<'a>(page: &'a PageScene, tile: Rect, bounds: &[Option<Rect>]) -> Vec<&'a Item> {
        let kept = keep_mask(&page.items, tile);
        let items = page
            .items
            .iter()
            .zip(kept)
            .enumerate()
            .filter(|(index, (item, keep))| {
                *keep
                    && (!draws(item)
                        || bounds[*index].is_none_or(|bbox| !bbox.intersect(tile).is_zero_area()))
            })
            .map(|(_, (item, _))| item)
            .collect();
        drop_empty_clips(items)
    }

    fn draws_only<'a>(items: Vec<&'a Item>) -> Vec<&'a Item> {
        items.into_iter().filter(|item| draws(item)).collect()
    }

    #[test]
    fn indexed_plan_matches_bounds_path_on_mixed_scopes() {
        let bounds = [
            Rect::new(0.0, 0.0, 400.0, 400.0),
            Rect::new(0.0, 0.0, 400.0, 400.0),
            Rect::new(95.0, 95.0, 130.0, 130.0),
            Rect::new(99.0, 99.0, 125.0, 125.0),
            Rect::new(100.0, 100.0, 120.0, 120.0),
            Rect::new(110.0, 110.0, 115.0, 115.0),
            Rect::new(10.0, 10.0, 20.0, 20.0),
            Rect::new(10.0, 10.0, 20.0, 20.0),
            Rect::new(292.0, 292.0, 312.0, 312.0),
            Rect::new(300.0, 300.0, 310.0, 310.0),
            Rect::new(350.0, 350.0, 360.0, 360.0),
        ];
        let b = |i| Some(bounds[i]);
        let expected_bounds = [
            b(0),
            b(1),
            None,
            b(2),
            None,
            b(3),
            b(4),
            None,
            b(5),
            None,
            None,
            b(6),
            b(7),
            None,
            b(8),
            b(9),
            None,
            b(10),
        ];
        let items = vec![
            clip(Rect::new(0.0, 0.0, 400.0, 400.0)),
            fill(Rect::new(0.0, 0.0, 400.0, 400.0)),
            Item::PopClip,
            clip(Rect::new(95.0, 95.0, 130.0, 130.0)),
            Item::PushGroup {
                alpha: 0.5,
                blend_mode: kitab_pdf_scene::BlendMode::Normal,
            },
            clip(Rect::new(99.0, 99.0, 125.0, 125.0)),
            fill(Rect::new(100.0, 100.0, 120.0, 120.0)),
            Item::PopClip,
            fill(Rect::new(110.0, 110.0, 115.0, 115.0)),
            Item::PopGroup,
            Item::PopClip,
            clip(Rect::new(10.0, 10.0, 20.0, 20.0)),
            fill(Rect::new(10.0, 10.0, 20.0, 20.0)),
            Item::PopClip,
            clip(Rect::new(292.0, 292.0, 312.0, 312.0)),
            fill(Rect::new(300.0, 300.0, 310.0, 310.0)),
            Item::PopClip,
            fill(Rect::new(350.0, 350.0, 360.0, 360.0)),
        ];
        let page = page(items);
        assert_eq!(
            page.items
                .iter()
                .map(kitab_pdf_scene::item_bounds)
                .collect::<Vec<_>>(),
            expected_bounds
        );
        let index = SceneIndex::new(&page);
        assert!(index.is_valid());
        for tile in [
            Rect::new(0.0, 0.0, 400.0, 400.0),
            Rect::new(98.0, 98.0, 121.0, 121.0),
            Rect::new(5.0, 5.0, 25.0, 25.0),
            Rect::new(295.0, 295.0, 315.0, 315.0),
            Rect::new(345.0, 345.0, 365.0, 365.0),
            Rect::new(180.0, 180.0, 220.0, 220.0),
        ] {
            let got = index.plan(&page, tile).expect("valid index has a plan");
            let expected = legacy(&page, tile, &expected_bounds);
            assert_eq!(
                draws_only(got.clone()),
                draws_only(expected.clone()),
                "drawing order at {tile:?}"
            );
            // Our plan can omit wholly empty scopes, so it can never ask for
            // more encoder items than the compatibility path.
            assert!(got.len() <= expected.len(), "scope budget at {tile:?}");
        }
    }

    #[test]
    fn sparse_plan_keeps_unbounded_and_masks_with_content() {
        let hairline = Item::Stroke {
            path: BezPath::new(),
            paint: Paint::Solid(Color::BLACK),
            stroke: Stroke::new(0.0),
            transform: Affine::IDENTITY,
        };
        let mask = MaskScene {
            kind: MaskKind::Alpha,
            items: vec![fill(Rect::new(0.0, 0.0, 10.0, 10.0))],
            background: None,
            transfer: None,
        };
        let items = vec![
            fill(Rect::new(1.0, 1.0, 2.0, 2.0)),
            fill(Rect::new(300.0, 300.0, 301.0, 301.0)),
            hairline,
            Item::PushMask(Box::new(mask)),
            fill(Rect::new(150.0, 150.0, 160.0, 160.0)),
            Item::PopMask,
        ];
        let page = page(items);
        let index = SceneIndex::new(&page);
        let tile = Rect::new(140.0, 140.0, 170.0, 170.0);
        let got = index.plan(&page, tile).unwrap();
        let expected = legacy(&page, tile, &page.item_bounds());
        assert_eq!(draws_only(got), draws_only(expected));
        assert_eq!(draws_only(index.plan(&page, tile).unwrap()).len(), 2);
    }

    #[test]
    fn dense_random_points_match_bounds_path_and_cut_scan_items() {
        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut items = vec![fill(Rect::new(0.0, 0.0, 400.0, 400.0))];
        for i in 0..1800 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let x = ((seed >> 20) % 390) as f64;
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let y = ((seed >> 20) % 390) as f64;
            let rect = Rect::new(x, y, x + 3.0, y + 3.0);
            if i % 3 == 0 {
                items.push(clip(rect));
                items.push(fill(rect));
                items.push(Item::PopClip);
            } else {
                items.push(fill(rect));
            }
        }
        let page = page(items);
        let bounds = page.item_bounds();
        let index = SceneIndex::new(&page);
        assert_eq!(bounds.len(), page.items.len());
        for tile in [
            Rect::new(0.0, 0.0, 100.0, 100.0),
            Rect::new(56.0, 78.0, 180.0, 120.0),
            Rect::new(140.0, 150.0, 175.0, 222.0),
            Rect::new(320.0, 30.0, 395.0, 370.0),
        ] {
            let got = index.plan(&page, tile).unwrap();
            let expected = legacy(&page, tile, &bounds);
            assert_eq!(draws_only(got.clone()), draws_only(expected.clone()));
            assert!(
                got.len() < page.items.len() / 2,
                "indexed tile still keeps whole page: {tile:?}"
            );
        }
    }

    #[test]
    fn malformed_scope_uses_compatibility_path() {
        let page = page(vec![
            clip(Rect::new(1.0, 1.0, 2.0, 2.0)),
            fill(Rect::new(1.0, 1.0, 2.0, 2.0)),
        ]);
        let index = SceneIndex::new(&page);
        assert!(!index.is_valid());
        assert!(
            index
                .plan(&page, Rect::new(0.0, 0.0, 400.0, 400.0))
                .is_none()
        );
    }
}
