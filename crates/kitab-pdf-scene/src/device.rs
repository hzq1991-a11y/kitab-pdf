//! The hayro `Device` implementation that records drawing operations into a [`PageScene`].

use crate::{Color, FillRule, Item, PageScene, Paint, SceneError};
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, SoftMask,
};
use kurbo::{Affine, BezPath, Shape};

/// Records `hayro_interpret` callbacks as scene items.
///
/// Paths and glyph outlines are baked into page space as they arrive, so a renderer never
/// sees a PDF matrix. Clips arrive already in device space (the interpreter resets the
/// transform before pushing them).
pub struct SceneDevice {
    items: Vec<Item>,
    /// Number of operations that had to be dropped because they are not supported yet.
    skipped: usize,
    /// One flag per open transparency group: whether a soft mask was pushed with it.
    masks: Vec<bool>,
}

impl SceneDevice {
    /// A recorder for a page whose user space maps into device space through `transform`.
    pub fn new(_transform: Affine) -> Self {
        Self {
            items: Vec::new(),
            skipped: 0,
            masks: Vec::new(),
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

    fn push(&mut self, item: Item) {
        self.items.push(item);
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
    let encoded = shading.encode();
    let mut rgba = Vec::new();
    let (width, height, image_transform) = encoded.sample_texture(bbox, scale, |sample| {
        let quantize = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        rgba.extend_from_slice(&[
            quantize(sample[0]),
            quantize(sample[1]),
            quantize(sample[2]),
            quantize(sample[3]),
        ]);
    });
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
) -> Option<Paint> {
    if let hayro::hayro_interpret::Paint::Pattern(pattern) = paint
        && let Some(texture) = shading_texture(pattern, page_bbox)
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

/// How big to ask the decoder for, so a downscale can happen inside it (JBIG2/JPEG 2000).
fn stencil_hint(width: u32, height: u32) -> Option<(u32, u32)> {
    let max = stencil_max_pixels();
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

/// Box-filter a decoded mask down to at most `max_pixels`, returning the factors used.
///
/// The factors are `decoded size / shrunk size`, which the caller multiplies into the image
/// matrix so the mask still covers the page exactly.
fn shrink_mask(
    data: Vec<u8>,
    width: u32,
    height: u32,
    max_pixels: u64,
) -> (Vec<u8>, u32, u32, f64, f64) {
    let pixels = u64::from(width) * u64::from(height);
    if pixels <= max_pixels || width < 2 || height < 2 {
        return (data, width, height, 1.0, 1.0);
    }
    let factor = ((pixels as f64 / max_pixels as f64).sqrt().ceil() as u32).max(2);
    let out_width = (width / factor).max(1);
    let out_height = (height / factor).max(1);
    let mut out = vec![0u8; (out_width * out_height) as usize];
    let area = u32::from(factor) * u32::from(factor);
    for y in 0..out_height {
        for x in 0..out_width {
            let mut sum = 0u32;
            for dy in 0..factor {
                let row = (y * factor + dy).min(height - 1) as usize * width as usize;
                for dx in 0..factor {
                    let px = (x * factor + dx).min(width - 1) as usize;
                    sum += u32::from(data[row + px]);
                }
            }
            out[(y * out_width + x) as usize] = (sum / area) as u8;
        }
    }
    (
        out,
        out_width,
        out_height,
        f64::from(width) / f64::from(out_width),
        f64::from(height) / f64::from(out_height),
    )
}

impl<'a> Device<'a> for SceneDevice {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        // Shadings are sampled over the shape bbox in page space, like hayro does.
        let page_bbox = props.transform.transform_rect_bbox(path.bounding_box());
        let Some(paint) = paint_for(&props.paint, props.transform, page_bbox) else {
            self.skipped += 1;
            return;
        };
        let path = props.transform * path.clone();
        match draw_mode {
            DrawMode::Fill(rule) => {
                self.push(Item::Fill {
                    path,
                    paint,
                    rule: fill_rule_of(*rule),
                });
            }
            DrawMode::Stroke(stroke) => {
                self.push(Item::Stroke {
                    path,
                    paint,
                    width: f64::from(stroke.line_width),
                });
            }
            DrawMode::FillAndStroke(rule, stroke) => {
                self.push(Item::Fill {
                    path: path.clone(),
                    paint: paint.clone(),
                    rule: fill_rule_of(*rule),
                });
                self.push(Item::Stroke {
                    path,
                    paint,
                    width: f64::from(stroke.line_width),
                });
            }
            // Invisible glyphs still occupy the content stream but paint nothing.
            DrawMode::Invisible => {}
        }
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        self.push(Item::PushClip(clip_path.path.clone()));
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        _blend_mode: BlendMode,
    ) {
        let masked = if let Some(mask) = mask {
            // Record the mask as a nested drawing; the renderer turns it into coverage.
            let mut recorder = SceneDevice::new(Affine::IDENTITY);
            mask.interpret(&mut recorder);
            let kind = match mask.mask_type() {
                hayro::hayro_interpret::MaskType::Luminosity => crate::MaskKind::Luminosity,
                hayro::hayro_interpret::MaskType::Alpha => crate::MaskKind::Alpha,
            };
            self.push(Item::PushMask(Box::new(crate::MaskScene {
                kind,
                items: recorder.finish(),
            })));
            true
        } else {
            false
        };
        self.masks.push(masked);
        self.push(Item::PushGroup { alpha: opacity });
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let Some(paint) = paint_of(&props.paint, props.transform) else {
            self.skipped += 1;
            return;
        };
        let fill_only = matches!(draw_mode, DrawMode::Fill(_) | DrawMode::FillAndStroke(..));
        let invisible = matches!(draw_mode, DrawMode::Invisible);
        if invisible {
            return;
        }
        for glyph in glyph_run.glyphs() {
            match &**glyph {
                Glyph::Outline(outline) => {
                    if fill_only {
                        self.push(Item::Glyph {
                            outline: outline.outline(),
                            transform: props.transform * glyph.transform(),
                            paint: paint.clone(),
                        });
                    }
                }
                // Type 3 glyphs paint through their own content stream; the interpreter
                // replays it into this device when asked, which is out of scope for now.
                Glyph::Type3(_) => self.skipped += 1,
            }
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let matrix = props.transform.as_coeffs();
        let matrix = [
            matrix[0] as f32,
            matrix[1] as f32,
            matrix[2] as f32,
            matrix[3] as f32,
            matrix[4] as f32,
            matrix[5] as f32,
        ];
        match image {
            Image::Raster(raster) => {
                raster.with_rgba(
                    |data, _soft_mask| {
                        let (width, height) = (data.width(), data.height());
                        let rgba = match data {
                            hayro::hayro_interpret::ImageData::Rgb(rgb) => {
                                let mut rgba = Vec::with_capacity(rgb.data.len() / 3 * 4);
                                for pixel in rgb.data.chunks_exact(3) {
                                    rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                                }
                                rgba
                            }
                            hayro::hayro_interpret::ImageData::Luma(luma) => {
                                let mut rgba = Vec::with_capacity(luma.data.len() * 4);
                                for value in &luma.data {
                                    rgba.extend_from_slice(&[*value, *value, *value, 255]);
                                }
                                rgba
                            }
                        };
                        // `props.transform` maps image *pixels* onto the page (a 1240 px-wide
                        // scan becomes 595 pt through a scale of 595/1240).
                        self.push(Item::Image {
                            width,
                            height,
                            rgba,
                            matrix,
                        });
                    },
                    None,
                );
            }
            // Stencil (image mask) paints: the mask is 1-bit coverage and the paint is a
            // solid colour, so the page draws it as a solid image with the coverage as alpha.
            // Whole scanned books are one big stencil per page (文小刚.pdf: 6084x8420 pt page,
            // one 6084x8420 mask), and skipping it left the page blank.
            Image::Stencil(stencil) => {
                let hint = stencil_hint(stencil.width(), stencil.height());
                stencil.with_stencil(
                    |mask, paint| {
                        let hayro::hayro_interpret::Paint::Color(paint_color) = paint else {
                            // A pattern painted through a mask needs a repetition pass.
                            self.skipped += 1;
                            return;
                        };
                        let [red, green, blue, paint_alpha] = paint_color.to_rgba().to_rgba8();
                        let (data, width, height, factor_x, factor_y) =
                            shrink_mask(mask.data, mask.width, mask.height, stencil_max_pixels());
                        let mut rgba = Vec::with_capacity(data.len() * 4);
                        for value in &data {
                            // The decoder already inverted stencil masks: 255 means paint.
                            let alpha = u16::from(*value) * u16::from(paint_alpha) / 255;
                            rgba.extend_from_slice(&[red, green, blue, alpha as u8]);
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
                                m[0] as f32, m[1] as f32, m[2] as f32, m[3] as f32, m[4] as f32,
                                m[5] as f32,
                            ],
                        });
                    },
                    hint,
                );
            }
        }
    }

    fn pop_clip(&mut self) {
        self.push(Item::PopClip);
    }

    fn pop_transparency_group(&mut self) {
        self.push(Item::PopGroup);
        if self.masks.pop().unwrap_or(false) {
            self.push(Item::PopMask);
        }
    }
}

/// Compile one page, reporting the items and how many operations were skipped.
pub fn compile_page(
    pdf: &hayro::hayro_syntax::Pdf,
    page_index: usize,
) -> Result<(PageScene, usize), SceneError> {
    let pages = pdf.pages();
    let page = pages.get(page_index).ok_or(SceneError::PageOutOfRange {
        page: page_index,
        count: pages.len(),
    })?;
    let (width, height) = page.render_dimensions();
    let crop_box = page.intersected_crop_box();
    let transform = page.initial_transform(true).to_kurbo();

    let mut device = SceneDevice::new(transform);
    let cache = hayro::hayro_interpret::InterpreterCache::new();
    let mut context = hayro::hayro_interpret::Context::new(
        transform,
        crop_box.to_kurbo(),
        &cache,
        page.xref(),
        hayro::hayro_interpret::InterpreterSettings::default(),
    );
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut device);
    let skipped = device.skipped();
    let items = device.finish();
    let before = items.len();
    let items = coalesce_clips(items);
    if std::env::var_os("KITAB_SCENE_DEBUG").is_some() {
        eprintln!("scene: {before} items -> {} after clip coalescing", items.len());
    }
    Ok((
        PageScene {
            width,
            height,
            items,
        },
        skipped,
    ))
}

/// Merge adjacent `PushClip(P) … PopClip` runs that clip to the *same* path.
///
/// Plotting libraries clip once per element: page 9 of ZZZ4 pushes 65,761 clip
/// layers in runs of a few items, using only three distinct paths. That is
/// correct PDF, but vello's encoder stops drawing when a scene carries tens of
/// thousands of clips, and every renderer pays for the pushes. Merging turns
/// `push P; a; pop; push P; b; pop` into `push P; a; b; pop`, which draws the
/// same pixels: nothing between two merged runs draws with the clip off.
fn coalesce_clips(items: Vec<Item>) -> Vec<Item> {
    let mut out = Vec::with_capacity(items.len());
    let mut index = 0;
    while index < items.len() {
        let Item::PushClip(path) = &items[index] else {
            out.push(items[index].clone());
            index += 1;
            continue;
        };
        let path = path.clone();
        let end = matching_pop(&items, index);
        if end <= index {
            out.push(items[index].clone());
            index += 1;
            continue;
        }
        // The content of this run, then of every following run that clips to
        // the same path.
        let mut bodies = vec![(index + 1, end)];
        let mut last = end;
        loop {
            let next = last + 1;
            let Some(Item::PushClip(next_path)) = items.get(next) else {
                break;
            };
            if *next_path != path {
                break;
            }
            let next_end = matching_pop(&items, next);
            if next_end <= next {
                break;
            }
            bodies.push((next + 1, next_end));
            last = next_end;
        }
        if bodies.len() == 1 {
            out.extend(items[index..=last].iter().cloned());
        } else {
            out.push(Item::PushClip(path));
            for (from, to) in bodies {
                out.extend(items[from..to].iter().cloned());
            }
            out.push(Item::PopClip);
        }
        index = last + 1;
    }
    out
}

/// Index of the `PopClip` that closes the `PushClip` at `start`.
fn matching_pop(items: &[Item], start: usize) -> usize {
    let mut depth = 0i32;
    for (offset, item) in items.iter().enumerate().skip(start) {
        match item {
            Item::PushClip(_) => depth += 1,
            Item::PopClip => {
                depth -= 1;
                if depth == 0 {
                    return offset;
                }
            }
            _ => {}
        }
    }
    items.len()
}