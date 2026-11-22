//! Render plan: what a backend has to draw, independent of the backend.
//!
//! A plan is the page's draw runs filtered to the page's primitive window, in the order
//! the scene declares. Backends consume [`DrawItem`]s; the plan itself performs no I/O.

use crate::PageRect;
use kitab_hep::scene::{DecodedScene, RunKind};

/// One run to draw: `count` primitives of `kind` starting at `first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawItem {
    /// Primitive kind.
    pub kind: RunKind,
    /// First primitive index of this kind.
    pub first: u32,
    /// Number of primitives.
    pub count: u32,
    /// Clip path index, when the run is clipped.
    pub clip: Option<u32>,
}

/// Ordered draw items of one page, plus the page rectangle they live in.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderPlan {
    /// Page rectangle in HEPR page space.
    pub rect: PageRect,
    /// Items in drawing order.
    pub items: Vec<DrawItem>,
}

impl RenderPlan {
    /// Empty plan for one page.
    pub fn new(rect: PageRect) -> Self {
        Self {
            rect,
            items: Vec::new(),
        }
    }

    /// Append one run.
    pub fn push(&mut self, kind: RunKind, first: u32, count: u32, clip: Option<u32>) {
        self.items.push(DrawItem {
            kind,
            first,
            count,
            clip,
        });
    }

    /// Total number of primitives across all items.
    pub fn primitive_count(&self) -> u32 {
        self.items.iter().map(|item| item.count).sum()
    }
}

/// Convenience wrapper around [`crate::plan_page`].
pub fn for_page(scene: &DecodedScene, page: u32) -> Result<RenderPlan, crate::RenderError> {
    crate::plan_page(scene, page)
}
