use crate::font::GlyphRun;
use crate::x_object::soft_mask::SoftMask;
use crate::{BlendMode, ClipPath, FillRule, Image};
use crate::{DrawMode, DrawProps, ImageDrawProps};
use hayro_syntax::object::Dict;
use kurbo::{BezPath, Rect, Shape};

/// A trait for a device that can be used to process PDF drawing instructions.
pub trait Device<'a> {
    /// Whether interpretation should continue at an operation or glyph boundary.
    ///
    /// Returning false stops reading further instructions while existing clip,
    /// text and group scopes are unwound normally. The caller must keep a
    /// cancellation irreversible and discard any partially recorded output.
    /// This cannot interrupt a single decoder or other operation already running.
    fn should_continue(&mut self) -> bool {
        true
    }

    /// Draw a path.
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode);
    /// Push a new clip path to the clip stack.
    fn push_clip_path(&mut self, clip_path: &ClipPath);
    /// Push a rectangular clip to the clip stack.
    fn push_clip_rect(&mut self, rect: &Rect) {
        self.push_clip_path(&ClipPath {
            path: rect.to_path(0.1),
            fill: FillRule::NonZero,
        });
    }
    /// Push a new transparency group to the blend stack.
    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
    );
    /// Push a Form transparency group, preserving its PDF isolation flag.
    /// Existing devices retain their original isolated-group implementation.
    fn push_transparency_group_with_isolation(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
        _isolated: bool,
    ) {
        self.push_transparency_group(opacity, mask, blend_mode);
    }
    /// The current group blends in DeviceGray. RGB-only devices must validate
    /// that its content has an exact gray representation or request fallback.
    fn require_grayscale_group(&mut self) {}
    /// Begin one text-showing operation, before any of its fill/stroke callbacks.
    ///
    /// The soft mask applies to the complete operation. A device that uses this hook
    /// must avoid applying the same inherited mask again to its constituent glyphs.
    fn begin_text_show(&mut self, _mask: Option<SoftMask<'a>>) {}
    /// Begin a text show that also carries the blend mode shared by every
    /// fill/stroke callback. The default keeps the older per-callback behaviour.
    fn begin_text_show_with_blend(&mut self, mask: Option<SoftMask<'a>>, _blend: BlendMode) {
        self.begin_text_show(mask);
    }
    /// End the matching text-showing operation.
    fn end_text_show(&mut self) {}
    /// Draw a run of positioned glyphs.
    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    );
    /// Draw an image.
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>);
    /// Pop the last clip path or clip rectangle from the clip stack.
    fn pop_clip(&mut self);
    /// Pop the last transparency group from the blend stack.
    fn pop_transparency_group(&mut self);
    /// Draw a rectangle directly, without going through the general path pipeline.
    fn draw_rect(&mut self, rect: &Rect, props: DrawProps<'a>, draw_mode: &DrawMode) {
        self.draw_path(&rect.to_path(0.1), props, draw_mode);
    }
    /// Called at the beginning of a marked content sequence (BMC/BDC).
    ///
    /// The tag is the marked content tag (e.g. b"P", b"Span"). The properties are the property list
    /// dictionary.
    fn begin_marked_content(&mut self, _tag: &[u8], _properties: Option<&Dict<'_>>) {}
    /// Called at the end of a marked content sequence (EMC).
    fn end_marked_content(&mut self) {}
}

/// A device that discards all drawing operations.
pub struct DummyDevice;

impl Device<'_> for DummyDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'_>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'_>>, _: BlendMode) {}
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, '_>, _: DrawProps<'_>, _: &DrawMode) {}
    fn draw_image(&mut self, _: Image<'_, '_>, _: ImageDrawProps<'_>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}
