//! The hayro `Device` implementation that records drawing operations into a [`PageScene`].

use crate::{Color, FillRule, Item, PageScene, Paint, SceneError};
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Device, DrawMode, DrawProps, Image, ImageDrawProps, SoftMask,
};
use kurbo::{Affine, BezPath};

/// Records `hayro_interpret` callbacks as scene items.
///
/// Paths and glyph outlines are baked into page space as they arrive, so a renderer never
/// sees a PDF matrix. Clips arrive already in device space (the interpreter resets the
/// transform before pushing them).
pub struct SceneDevice {
    items: Vec<Item>,
    /// Number of operations that had to be dropped because they are not supported yet.
    skipped: usize,
}

impl SceneDevice {
    /// A recorder for a page whose user space maps into device space through `transform`.
    pub fn new(_transform: Affine) -> Self {
        Self {
            items: Vec::new(),
            skipped: 0,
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

fn color_of(paint: &hayro::hayro_interpret::Paint<'_>) -> Option<Color> {
    match paint {
        hayro::hayro_interpret::Paint::Color(color) => {
            let [r, g, b, a] = color.to_rgba().to_rgba8();
            Some(Color::from_rgba8(r, g, b, a))
        }
        // Tiling and shading patterns are not compiled yet; the caller counts a skip.
        hayro::hayro_interpret::Paint::Pattern(_) => None,
    }
}

fn fill_rule_of(rule: hayro::hayro_interpret::FillRule) -> FillRule {
    match rule {
        hayro::hayro_interpret::FillRule::NonZero => FillRule::NonZero,
        hayro::hayro_interpret::FillRule::EvenOdd => FillRule::EvenOdd,
    }
}

impl<'a> Device<'a> for SceneDevice {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        let Some(color) = color_of(&props.paint) else {
            self.skipped += 1;
            return;
        };
        let path = props.transform * path.clone();
        match draw_mode {
            DrawMode::Fill(rule) => {
                self.push(Item::Fill {
                    path,
                    paint: Paint::Solid(color),
                    rule: fill_rule_of(*rule),
                });
            }
            DrawMode::Stroke(stroke) => {
                self.push(Item::Stroke {
                    path,
                    paint: Paint::Solid(color),
                    width: f64::from(stroke.line_width),
                });
            }
            DrawMode::FillAndStroke(rule, stroke) => {
                self.push(Item::Fill {
                    path: path.clone(),
                    paint: Paint::Solid(color),
                    rule: fill_rule_of(*rule),
                });
                self.push(Item::Stroke {
                    path,
                    paint: Paint::Solid(color),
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
        if mask.is_some() {
            // Soft masks need an offscreen layer and a luminosity pass; count it and keep
            // drawing so the page still shows something.
            self.skipped += 1;
        }
        self.push(Item::PushGroup { alpha: opacity });
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let Some(color) = color_of(&props.paint) else {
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
                            paint: Paint::Solid(color),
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
            // Stencil (image mask) paints need their paint colour; approximate by skipping.
            Image::Stencil(_) => self.skipped += 1,
        }
    }

    fn pop_clip(&mut self) {
        self.push(Item::PopClip);
    }

    fn pop_transparency_group(&mut self) {
        self.push(Item::PopGroup);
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
    Ok((
        PageScene {
            width,
            height,
            items: device.finish(),
        },
        skipped,
    ))
}
