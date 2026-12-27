//! Read-only identification of empty glyph programs on a real page.
use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::{RectExt, TransformExt};
use hayro::hayro_interpret::{
    ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache,
    InterpreterSettings,
};
use kitab_pdf_scene::hayro_syntax::Pdf;
use kitab_pdf_scene::kurbo::{BezPath, Point};
use std::path::PathBuf;
struct Capture {
    out: PathBuf,
    count: usize,
    empty: usize,
}
impl<'a> Device<'a> for Capture {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<hayro::hayro_interpret::SoftMask<'a>>,
        _: hayro::hayro_interpret::BlendMode,
    ) {
    }
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        if !run.is_text_extraction_pass() {
            return;
        }
        for glyph in run.glyphs() {
            let Glyph::Outline(outline) = &**glyph else {
                continue;
            };
            self.count += 1;
            if !outline.outline().elements().is_empty() {
                continue;
            }
            self.empty += 1;
            let origin = (props.transform * glyph.transform()) * Point::ORIGIN;
            let data = outline.font_data();
            println!(
                "empty code={} gid={} unicode={:?} pos=({:.3},{:.3}) font={:?}",
                outline.char_code(),
                outline.glyph_id().to_u32(),
                outline.as_unicode(),
                origin.x,
                origin.y,
                data.as_ref().and_then(|d| d.postscript_name.as_deref())
            );
            if let Some(data) = data {
                let name = format!("font-{:032x}.bin", data.cache_key);
                std::fs::write(self.out.join(name), data.data.as_ref().as_ref()).unwrap();
            }
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() != 4 {
        return Err("usage: empty_glyph_probe book.pdf zero-page output-dir".into());
    }
    println!(
        "Empty glyph probe: {} page={} output={}",
        args[1], args[2], args[3]
    );
    let pdf = Pdf::new(std::fs::read(&args[1])?).map_err(|e| format!("{e:?}"))?;
    let page = &pdf.pages()[args[2].parse::<usize>()?];
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        page.intersected_crop_box().to_kurbo(),
        &cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    let mut capture = Capture {
        out: PathBuf::from(&args[3]),
        count: 0,
        empty: 0,
    };
    std::fs::create_dir_all(&capture.out)?;
    hayro::hayro_interpret::interpret_page(page, &mut context, &mut capture);
    println!("outline={} empty={}", capture.count, capture.empty);
    Ok(())
}
