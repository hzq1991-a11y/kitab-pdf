//! Rasterize a native-PDF [`PageScene`] with `vello_cpu`.
//!
//! This is the P2 counterpart of the `.hep` renderer: same backend, but the scene comes
//! from `hayro`'s `Device` callbacks instead of a pre-baked archive. Items are already in
//! page pixels with y down, so the only transform needed is the uniform zoom.

use kitab_pdf_scene::{FillRule, Item, PageScene, Paint};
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

/// Rasterize `page`.
pub fn render_scene(page: &PageScene, options: &SceneOptions) -> Pixmap {
    let width = (page.width * options.scale as f32).round().max(1.0) as u16;
    let height = (page.height * options.scale as f32).round().max(1.0) as u16;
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
    ctx.set_transform(Affine::scale(options.scale));

    let mut exit_alpha = vec![];
    for item in &page.items {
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
                ctx.set_transform(Affine::scale(options.scale) * *transform);
                ctx.fill_path(outline);
                ctx.set_transform(Affine::scale(options.scale));
            }
            Item::Image {
                width: image_width,
                height: image_height,
                rgba,
                matrix,
            } => {
                draw_image(&mut ctx, *image_width, *image_height, rgba, *matrix);
            }
            Item::PushClip(path) => {
                // Clip paths arrive in page space; the clip transform follows the CTM.
                ctx.set_transform(Affine::IDENTITY);
                ctx.push_clip_path(path);
                ctx.set_transform(Affine::scale(options.scale));
            }
            Item::PopClip => ctx.pop_clip(),
            Item::PushGroup { alpha } => exit_alpha.push(*alpha),
            Item::PopGroup => {
                exit_alpha.pop();
            }
        }
    }
    ctx.flush();
    let mut pixmap = Pixmap::new(width.max(1), height.max(1));
    ctx.render(pixmap.as_mut(), &mut resources);
    pixmap
}

fn set_fill_rule(ctx: &mut RenderContext, rule: FillRule) {
    ctx.set_fill_rule(match rule {
        FillRule::NonZero => vello_cpu::peniko::Fill::NonZero,
        FillRule::EvenOdd => vello_cpu::peniko::Fill::EvenOdd,
    });
}

fn apply_paint(ctx: &mut RenderContext, paint: &Paint) {
    if let Paint::Solid(color) = paint {
        let [r, g, b, a] = color.rgba;
        // Group opacity is not composed into individual paints yet; see module docs.
        ctx.set_paint(Color::from_rgba8(
            (r.clamp(0.0, 1.0) * 255.0).round() as u8,
            (g.clamp(0.0, 1.0) * 255.0).round() as u8,
            (b.clamp(0.0, 1.0) * 255.0).round() as u8,
            (a.clamp(0.0, 1.0) * 255.0).round() as u8,
        ));
    }
}

fn draw_image(ctx: &mut RenderContext, width: u32, height: u32, rgba: &[u8], matrix: [f32; 6]) {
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
    // transform the sampler wants.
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

    let mut quad = BezPath::new();
    let (w, h) = (f64::from(width), f64::from(height));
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
