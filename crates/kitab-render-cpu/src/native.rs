//! Rasterize a native-PDF [`PageScene`] with `vello_cpu`.
//!
//! This is the P2 counterpart of the `.hep` renderer: same backend, but the scene comes
//! from `hayro`'s `Device` callbacks instead of a pre-baked archive. Items are already in
//! page pixels with y down, so the only transform needed is a scale (plus a translation
//! when rendering a tile).

use kitab_pdf_scene::{FillRule, GradientKind, Item, PageScene, Paint};
use vello_cpu::kurbo::{Affine, BezPath, Stroke};
use vello_cpu::peniko::Color;
use vello_cpu::{Pixmap, RenderContext};

/// Zoom and background for a rasterized page.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneOptions {
    /// Device pixels per page pixel.
    pub scale: f64,
    /// Whether to fill the page with white before drawing.
    pub white_background: bool,
}

impl Default for SceneOptions {
    fn default() -> Self {
        Self {
            scale: 1.0,
            white_background: true,
        }
    }
}

/// A page-space rectangle: `(x0, y0, x1, y1)`.
pub type Region = (f64, f64, f64, f64);

/// Rasterize `page`.
pub fn render_scene(page: &PageScene, options: &SceneOptions) -> Pixmap {
    let width = (f64::from(page.width) * options.scale).round().max(1.0) as u16;
    let height = (f64::from(page.height) * options.scale).round().max(1.0) as u16;
    render_with_transform(page, options, width, height, Affine::scale(options.scale))
}

/// Rasterize one page-space `region` of `page`.
///
/// The result is `region` multiplied by the scale, which is what a tile cache wants: a
/// viewer renders fixed-size tiles and only the ones that are visible.
pub fn render_scene_region(page: &PageScene, options: &SceneOptions, region: Region) -> Pixmap {
    let (x0, y0, x1, y1) = region;
    let width = ((x1 - x0) * options.scale).round().max(1.0) as u16;
    let height = ((y1 - y0) * options.scale).round().max(1.0) as u16;
    let transform = Affine::scale(options.scale) * Affine::translate((-x0, -y0));
    render_with_transform(page, options, width, height, transform)
}

fn render_with_transform(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
) -> Pixmap {
    let mut ctx = RenderContext::new(width, height);
    let mut resources = vello_cpu::Resources::new();
    paint_scene(&mut ctx, page, options, width, height, base, &mut resources);
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut resources);
    pixmap
}

/// Draw every item of `page` into `ctx`; shared by the pixmap and buffer entry points.
fn paint_scene(
    ctx: &mut RenderContext,
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    resources: &mut vello_cpu::Resources,
) {
    let _ = &resources;

    if options.white_background {
        ctx.set_paint(Color::WHITE);
        ctx.fill_rect(&vello_cpu::kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
    }
    ctx.set_transform(base);

    let mut group_layers: Vec<bool> = Vec::new();
    for item in &page.items {
        match item {
            Item::Fill { path, paint, rule } => {
                apply_paint(ctx, paint);
                set_fill_rule(ctx, *rule);
                ctx.fill_path(path);
            }
            Item::Stroke { path, paint, width } => {
                apply_paint(ctx, paint);
                ctx.set_stroke(Stroke::new(*width));
                ctx.stroke_path(path);
            }
            Item::Glyph {
                outline,
                transform,
                paint,
            } => {
                apply_paint(ctx, paint);
                ctx.set_transform(base * *transform);
                ctx.fill_path(outline);
                ctx.set_transform(base);
            }
            Item::Image {
                width: image_width,
                height: image_height,
                rgba,
                matrix,
            } => {
                draw_image(ctx, *image_width, *image_height, rgba, *matrix);
            }
            Item::PushClip(path) => {
                // Clips arrive in page space, so they go through the same base transform.
                ctx.set_transform(base);
                ctx.push_clip_path(path);
                ctx.set_transform(base);
            }
            Item::PopClip => ctx.pop_clip(),
            Item::PushGroup { alpha } => {
                // A group with opacity becomes a real layer so its contents composite once:
                // two overlapping shapes at 50% must not double-darken.
                let pushed = *alpha < 1.0;
                if pushed {
                    ctx.push_layer(None, None, Some(*alpha), None, None);
                }
                group_layers.push(pushed);
            }
            Item::PopGroup => {
                if group_layers.pop().unwrap_or(false) {
                    ctx.pop_layer();
                }
            }
            Item::PushMask(mask) => {
                let coverage = render_mask(mask, width, height, base);
                ctx.set_mask(coverage);
            }
            Item::PopMask => ctx.reset_mask(),
        }
    }
    ctx.flush();
}

/// Render a whole page straight into a caller-owned BGRA-sized buffer.
///
/// Skipping the `Pixmap` return lets the engine move the same allocation into kitab's
/// `Bitmap`, which saves a full copy of a page 鈥?96 MB at the pixel budget.
pub fn render_into(page: &PageScene, options: &SceneOptions, buffer: &mut [u8]) -> (u16, u16) {
    let width = (f64::from(page.width) * options.scale).round().clamp(1.0, 65_535.0) as u16;
    let height = (f64::from(page.height) * options.scale).round().clamp(1.0, 65_535.0) as u16;
    draw_into(page, options, width, height, Affine::scale(options.scale), buffer);
    (width, height)
}

/// Render a region (a tile) into a caller-owned buffer of the region's size.
pub fn render_region_into(page: &PageScene, options: &SceneOptions, region: Region, buffer: &mut [u8]) -> (u16, u16) {
    let (x0, y0, x1, y1) = region;
    let width = ((x1 - x0) * options.scale).round().max(1.0) as u16;
    let height = ((y1 - y0) * options.scale).round().max(1.0) as u16;
    let transform = Affine::scale(options.scale) * Affine::translate((-x0, -y0));
    draw_into(page, options, width, height, transform, buffer);
    (width, height)
}

/// Shared drawing loop for the pixmap and caller-owned-buffer entry points.
fn draw_into(
    page: &PageScene,
    options: &SceneOptions,
    width: u16,
    height: u16,
    base: Affine,
    buffer: &mut [u8],
) {
    let mut ctx = RenderContext::new(width, height);
    let mut resources = vello_cpu::Resources::new();
    if options.white_background {
        ctx.set_paint(Color::WHITE);
        ctx.fill_rect(&vello_cpu::kurbo::Rect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
    }
    paint_scene(&mut ctx, page, options, width, height, base, &mut resources);
    ctx.flush();
    let needed = usize::from(width) * usize::from(height) * 4;
    let Some(pixmap) = vello_cpu::PixmapMut::new(width, height, &mut buffer[..needed]) else {
        return;
    };
    ctx.render(pixmap, &mut resources);
}

/// Rasterize a soft mask into device-space coverage.
///
/// The mask drawing is in page space, so it goes through the same `base` transform as the
/// page; only opaque geometry participates (masks do not use images).
fn render_mask(
    mask: &kitab_pdf_scene::MaskScene,
    width: u16,
    height: u16,
    base: Affine,
) -> vello_cpu::Mask {
    let mut ctx = RenderContext::new(width, height);
    ctx.set_transform(base);
    for item in &mask.items {
        match item {
            Item::Fill { path, paint, rule } => {
                apply_paint(&mut ctx, paint);
                set_fill_rule(&mut ctx, *rule);
                ctx.fill_path(path);
            }
            Item::Stroke { path, paint, width } => {
                apply_paint(&mut ctx, paint);
                ctx.set_stroke(Stroke::new(*width));
                ctx.stroke_path(path);
            }
            Item::Glyph {
                outline,
                transform,
                paint,
            } => {
                apply_paint(&mut ctx, paint);
                ctx.set_transform(base * *transform);
                ctx.fill_path(outline);
                ctx.set_transform(base);
            }
            _ => {}
        }
    }
    ctx.flush();
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut vello_cpu::Resources::new());
    match mask.kind {
        kitab_pdf_scene::MaskKind::Luminosity => vello_cpu::Mask::new_luminance(&pixmap),
        kitab_pdf_scene::MaskKind::Alpha => vello_cpu::Mask::new_alpha(&pixmap),
    }
}

fn set_fill_rule(ctx: &mut RenderContext, rule: FillRule) {
    ctx.set_fill_rule(match rule {
        FillRule::NonZero => vello_cpu::peniko::Fill::NonZero,
        FillRule::EvenOdd => vello_cpu::peniko::Fill::EvenOdd,
    });
}

fn apply_paint(ctx: &mut RenderContext, paint: &Paint) {
    match paint {
        Paint::Solid(color) => {
            let [r, g, b, a] = color.rgba;
            ctx.set_paint(Color::from_rgba8(
                (r.clamp(0.0, 1.0) * 255.0).round() as u8,
                (g.clamp(0.0, 1.0) * 255.0).round() as u8,
                (b.clamp(0.0, 1.0) * 255.0).round() as u8,
                (a.clamp(0.0, 1.0) * 255.0).round() as u8,
            ));
        }
        Paint::Gradient(gradient) => {
            use vello_cpu::peniko::color::{AlphaColor, DynamicColor};
            use vello_cpu::peniko::{ColorStop, ColorStops, Extend, Gradient};

            let stops: Vec<ColorStop> = gradient
                .stops
                .iter()
                .map(|stop| {
                    let [r, g, b, a] = stop.color.rgba;
                    let color = AlphaColor::from_rgba8(
                        (r.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (g.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (b.clamp(0.0, 1.0) * 255.0).round() as u8,
                        (a.clamp(0.0, 1.0) * 255.0).round() as u8,
                    );
                    ColorStop {
                        offset: stop.offset,
                        color: DynamicColor::from_alpha_color(color),
                    }
                })
                .collect();
            let mut scene_gradient = match gradient.kind {
                GradientKind::Linear { start, end } => {
                    Gradient::new_linear((start[0], start[1]), (end[0], end[1]))
                }
                GradientKind::Radial {
                    start_center,
                    start_radius,
                    end_center,
                    end_radius,
                } => Gradient::new_two_point_radial(
                    (start_center[0], start_center[1]),
                    start_radius,
                    (end_center[0], end_center[1]),
                    end_radius,
                ),
            };
            scene_gradient.stops = ColorStops::from(stops.as_slice());
            scene_gradient.extend = if gradient.repeat {
                Extend::Repeat
            } else {
                Extend::Pad
            };
            ctx.set_paint(scene_gradient);
        }
        Paint::Image {
            width,
            height,
            rgba,
            matrix,
        } => set_image_paint(ctx, *width, *height, rgba, *matrix),
    }
}

/// Point the context at an image paint whose pixels map onto the page through `matrix`.
fn set_image_paint(
    ctx: &mut RenderContext,
    width: u32,
    height: u32,
    rgba: &[u8],
    matrix: [f32; 6],
) {
    let (width, height) = (width.max(1), height.max(1));
    let mut pixmap = Pixmap::new(width as u16, height as u16);
    pixmap.data_as_u8_slice_mut().copy_from_slice(rgba);
    premultiply(pixmap.data_as_u8_slice_mut());

    let brush = vello_cpu::peniko::ImageBrush {
        image: vello_cpu::ImageSource::Pixmap(std::sync::Arc::new(pixmap)),
        sampler: vello_cpu::peniko::ImageSampler::default()
            .with_extend(vello_cpu::peniko::Extend::Pad)
            .with_quality(vello_cpu::peniko::ImageQuality::Medium),
    };
    // The scene matrix maps image pixels onto the page, which is exactly the paint
    // transform the sampler wants; vello composes it with the current CTM itself.
    let paint_transform = Affine::new([
        f64::from(matrix[0]),
        f64::from(matrix[1]),
        f64::from(matrix[2]),
        f64::from(matrix[3]),
        f64::from(matrix[4]),
        f64::from(matrix[5]),
    ]);
    ctx.set_paint_transform(paint_transform);
    ctx.set_paint(brush);
}

fn draw_image(ctx: &mut RenderContext, width: u32, height: u32, rgba: &[u8], matrix: [f32; 6]) {
    let (width, height) = (width.max(1), height.max(1));
    set_image_paint(ctx, width, height, rgba, matrix);
    let (w, h) = (f64::from(width), f64::from(height));
    let mut quad = BezPath::new();
    for (corner, (x, y)) in [(0.0, 0.0), (w, 0.0), (w, h), (0.0, h)].iter().enumerate() {
        let px = f64::from(matrix[0]) * x + f64::from(matrix[2]) * y + f64::from(matrix[4]);
        let py = f64::from(matrix[1]) * x + f64::from(matrix[3]) * y + f64::from(matrix[5]);
        if corner == 0 {
            quad.move_to((px, py));
        } else {
            quad.line_to((px, py));
        }
    }
    quad.close_path();
    ctx.fill_path(&quad);
    ctx.reset_paint_transform();
}

fn premultiply(rgba: &mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha = u32::from(pixel[3]);
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * alpha + 127) / 255) as u8;
        }
    }
}
