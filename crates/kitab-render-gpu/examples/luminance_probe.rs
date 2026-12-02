//! What does `Scene::push_luminance_mask_layer` actually do on this machine?
//!
//! ```text
//! cargo run --release -p kitab-render-gpu --example luminance_probe
//! ```
//!
//! Three scenes, each rendered into a 200x100 texture and sampled at two points
//! (left of the mask shape, inside it):
//!
//! 1. white page, then a luminance-mask layer holding a red rectangle on the
//!    right half. If the shader semantics hold (`rgba = bg * luminance`,
//!    `vello_shaders/shader/fine.wgsl`), the right half becomes
//!    `white * 0.2126` ≈ 54 grey while the left stays white.
//! 2. the same rectangle pushed as an ordinary layer, as a control.
//! 3. white page, then a *normal* layer with alpha 0.5, another control.
//!
//! The PDF answer we would need is different from all three: the group drawn
//! *after* the mask multiplied by the mask's coverage (D21).

use kitab_render_gpu::GpuRenderer;
use vello::Scene;
use vello::kurbo::Affine;
use vello::kurbo::Rect;
use vello::peniko::{Color, Fill};

const WIDTH: u32 = 200;
const HEIGHT: u32 = 100;

fn page(scene: &mut Scene) {
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::WHITE,
        None,
        &Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
    );
}

fn right_half() -> Rect {
    Rect::new(
        f64::from(WIDTH) / 2.0,
        0.0,
        f64::from(WIDTH),
        f64::from(HEIGHT),
    )
}

fn report(name: &str, pixels: &[u8]) {
    let at = |x: u32, y: u32| {
        let index = ((y * WIDTH + x) * 4) as usize;
        [
            pixels[index],
            pixels[index + 1],
            pixels[index + 2],
            pixels[index + 3],
        ]
    };
    println!(
        "{name:<22} left {:?}  right {:?}",
        at(20, HEIGHT / 2),
        at(WIDTH - 20, HEIGHT / 2)
    );
}

fn main() -> anyhow::Result<()> {
    let mut renderer = GpuRenderer::new()?;
    println!("gpu: {}", renderer.adapter().name);

    // 1. The mask layer under test.
    let mut masked = Scene::new();
    page(&mut masked);
    masked.push_luminance_mask_layer(
        Fill::NonZero,
        1.0,
        Affine::IDENTITY,
        &Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
    );
    masked.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgba8(255, 0, 0, 255),
        None,
        &right_half(),
    );
    masked.pop_layer();
    let (_, _, pixels) = renderer.render_scene_pixels(&masked, WIDTH, HEIGHT)?;
    report("luminance mask", &pixels);

    // 2. The same rectangle as an ordinary layer (control).
    let mut layered = Scene::new();
    page(&mut layered);
    layered.push_layer(
        Fill::NonZero,
        vello::peniko::BlendMode::default(),
        1.0,
        Affine::IDENTITY,
        &Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
    );
    layered.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgba8(255, 0, 0, 255),
        None,
        &right_half(),
    );
    layered.pop_layer();
    let (_, _, pixels) = renderer.render_scene_pixels(&layered, WIDTH, HEIGHT)?;
    report("ordinary layer", &pixels);

    // 3. A half-transparent ordinary layer (control).
    let mut translucent = Scene::new();
    page(&mut translucent);
    translucent.push_layer(
        Fill::NonZero,
        vello::peniko::BlendMode::default(),
        0.5,
        Affine::IDENTITY,
        &Rect::new(0.0, 0.0, f64::from(WIDTH), f64::from(HEIGHT)),
    );
    translucent.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        Color::from_rgba8(255, 0, 0, 255),
        None,
        &right_half(),
    );
    translucent.pop_layer();
    let (_, _, pixels) = renderer.render_scene_pixels(&translucent, WIDTH, HEIGHT)?;
    report("50% layer", &pixels);
    Ok(())
}
