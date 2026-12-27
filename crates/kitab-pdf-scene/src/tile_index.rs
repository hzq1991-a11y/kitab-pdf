//! Immutable spatial sidecar shared by GPU tiles and CPU fallback tiles.
//! Built from one compiled PageScene; see SceneIndex::plan for paint-order emission.
use crate::{Item, PageScene, item_bounds};
use kurbo::{BezPath, Rect, Shape};

fn draws(item: &Item) -> bool {
    matches!(
        item,
        Item::Fill { .. } | Item::Stroke { .. } | Item::Glyph { .. } | Item::Image { .. }
    )
}

/// Immutable spatial sidecar for repeated tiles of one compiled page.
///
/// A tile still needs the page's state operations in paint order, but it should
/// not scan every dot of a large scatter plot for every viewport rectangle.
/// Scope nodes keep the original flat item indices; draws live in a uniform
/// page grid. A query marks only intersecting leaves and their ancestors, then
/// emits their indices in original order. Unbounded draws (including hairlines)
/// stay in an always-check list. Malformed scopes disable the index so the
/// compatibility path remains authoritative for them.
pub struct SceneIndex {
    items: usize,
    nodes: Vec<IndexNode>,
    cells: Vec<Vec<u32>>,
    always: Vec<u32>,
    page: Rect,
    valid: bool,
}

#[derive(Clone, Copy)]
enum Coverage {
    Empty,
    Bounded(Rect),
    Unbounded,
}

fn coverage_union(a: Coverage, b: Coverage) -> Coverage {
    match (a, b) {
        (Coverage::Empty, other) | (other, Coverage::Empty) => other,
        (Coverage::Unbounded, _) | (_, Coverage::Unbounded) => Coverage::Unbounded,
        (Coverage::Bounded(a), Coverage::Bounded(b)) => Coverage::Bounded(a.union(b)),
    }
}

fn finite_bounds(bounds: Option<Rect>) -> Coverage {
    match bounds {
        Some(rect)
            if rect.x0.is_finite()
                && rect.y0.is_finite()
                && rect.x1.is_finite()
                && rect.y1.is_finite() =>
        {
            Coverage::Bounded(rect)
        }
        _ => Coverage::Unbounded,
    }
}

fn covers_tile(coverage: Coverage, tile: Rect) -> bool {
    match coverage {
        Coverage::Empty => false,
        Coverage::Unbounded => true,
        Coverage::Bounded(rect) => !rect.intersect(tile).is_zero_area(),
    }
}

#[derive(Clone, Copy)]
enum Scope {
    Clip,
    Group,
    Mask,
}

struct IndexNode {
    parent: Option<usize>,
    open: Option<usize>,
    close: Option<usize>,
    draw: Option<usize>,
    coverage: Coverage,
    clip: Option<ScopeCoverage>,
}

struct ScopeCoverage {
    bounds: Option<Rect>,
    rectangle: Option<Rect>,
}

impl SceneIndex {
    const GRID: u32 = 32;

    pub fn new(page: &PageScene) -> Self {
        let page_rect = Rect::new(0.0, 0.0, f64::from(page.width), f64::from(page.height));
        let mut nodes = vec![IndexNode {
            parent: None,
            open: None,
            close: None,
            draw: None,
            coverage: Coverage::Empty,
            clip: None,
        }];
        let mut stack = vec![0usize];
        let mut valid = page_rect.width() > 0.0
            && page_rect.height() > 0.0
            && page_rect.x1.is_finite()
            && page_rect.y1.is_finite();
        for (index, item) in page.items.iter().enumerate() {
            let scope = match item {
                Item::PushClip { .. } => Some(Scope::Clip),
                Item::PushGroup { .. } => Some(Scope::Group),
                Item::PushMask(_) => Some(Scope::Mask),
                _ => None,
            };
            if let Some(scope) = scope {
                let clip = match (scope, item) {
                    (Scope::Clip, Item::PushClip { path, .. }) => {
                        let bounds = path.bounding_box();
                        Some(ScopeCoverage {
                            bounds: (bounds.x0.is_finite()
                                && bounds.y0.is_finite()
                                && bounds.x1.is_finite()
                                && bounds.y1.is_finite())
                            .then_some(bounds),
                            rectangle: axis_aligned_rect(path),
                        })
                    }
                    _ => None,
                };
                let id = nodes.len();
                nodes.push(IndexNode {
                    parent: stack.last().copied(),
                    open: Some(index),
                    close: None,
                    draw: None,
                    coverage: Coverage::Empty,
                    clip,
                });
                stack.push(id);
                continue;
            }
            match item {
                Item::PopClip | Item::PopGroup | Item::PopMask => {
                    let expected = match item {
                        Item::PopClip => Scope::Clip,
                        Item::PopGroup => Scope::Group,
                        _ => Scope::Mask,
                    };
                    let Some(&id) = stack.last() else {
                        valid = false;
                        break;
                    };
                    let matches = id > 0
                        && nodes[id].close.is_none()
                        && stack.len() > 1
                        && matches!(
                            (nodes[id].open.map(|open| &page.items[open]), expected),
                            (Some(Item::PushClip { .. }), Scope::Clip)
                                | (Some(Item::PushGroup { .. }), Scope::Group)
                                | (Some(Item::PushMask(_)), Scope::Mask)
                        );
                    if !matches {
                        valid = false;
                        break;
                    }
                    nodes[id].close = Some(index);
                    stack.pop();
                }
                item if draws(item) => {
                    nodes.push(IndexNode {
                        parent: stack.last().copied(),
                        open: None,
                        close: None,
                        draw: Some(index),
                        coverage: finite_bounds(item_bounds(item)),
                        clip: None,
                    });
                }
                _ => {
                    // Every non-drawing item is a scope edge. If a future Item
                    // variant is added, fall back rather than silently omit it.
                    valid = false;
                    break;
                }
            }
        }
        if stack.len() != 1 {
            valid = false;
        }
        if !valid {
            return Self {
                items: page.items.len(),
                nodes: Vec::new(),
                cells: Vec::new(),
                always: Vec::new(),
                page: page_rect,
                valid: false,
            };
        }
        // Parent scopes inherit the conservative union of their descendants.
        for id in (1..nodes.len()).rev() {
            if let Some(parent) = nodes[id].parent {
                nodes[parent].coverage = coverage_union(nodes[parent].coverage, nodes[id].coverage);
            }
        }
        let mut cells = vec![Vec::new(); (Self::GRID * Self::GRID) as usize];
        let mut always = Vec::new();
        let grid = Self::GRID;
        for (id, node) in nodes.iter().enumerate() {
            if node.draw.is_none() {
                continue;
            }
            let Coverage::Bounded(bounds) = node.coverage else {
                always.push(id as u32);
                continue;
            };
            let clipped = bounds.intersect(page_rect);
            if clipped.is_zero_area() {
                always.push(id as u32);
                continue;
            }
            let cell = |v: f64, start: bool, extent: f64| -> u32 {
                let scaled = v / extent * f64::from(grid);
                let coordinate = if start {
                    scaled.floor() as i64
                } else {
                    scaled.ceil() as i64 - 1
                };
                coordinate.clamp(0, i64::from(grid) - 1) as u32
            };
            let (cx0, cx1) = (
                cell(clipped.x0, true, page_rect.width()),
                cell(clipped.x1, false, page_rect.width()),
            );
            let (cy0, cy1) = (
                cell(clipped.y0, true, page_rect.height()),
                cell(clipped.y1, false, page_rect.height()),
            );
            let span = u64::from(cx1 - cx0 + 1) * u64::from(cy1 - cy0 + 1);
            if span > 256 {
                always.push(id as u32);
            } else {
                for y in cy0..=cy1 {
                    for x in cx0..=cx1 {
                        cells[(y * grid + x) as usize].push(id as u32);
                    }
                }
            }
        }
        Self {
            items: page.items.len(),
            nodes,
            cells,
            always,
            page: page_rect,
            valid: true,
        }
    }

    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Items needed by `tile`, in paint order. `None` asks the caller to use
    /// the compatibility path (different scene, malformed stack, or bad page).
    pub fn plan<'a>(&self, page: &'a PageScene, tile: Rect) -> Option<Vec<&'a Item>> {
        if !self.valid || self.items != page.items.len() {
            return None;
        }
        let mut seen = vec![0u8; self.nodes.len()];
        let mut chosen = Vec::<u32>::new();
        let mut consider = |id: u32, chosen: &mut Vec<u32>| {
            if seen[id as usize] != 0 {
                return;
            }
            seen[id as usize] = 1;
            if !covers_tile(self.nodes[id as usize].coverage, tile) {
                return;
            }
            // A draw inside a clip that misses the tile (or inside a parent
            // clip that now intersects it nowhere) cannot contribute pixels.
            let mut ancestors = Vec::new();
            let mut current = self.nodes[id as usize].parent;
            while let Some(parent) = current {
                ancestors.push(parent);
                current = self.nodes[parent].parent;
            }
            let mut visible = tile;
            for &parent in ancestors.iter().rev() {
                if let Some(clip) = &self.nodes[parent].clip {
                    let Some(bounds) = clip.bounds else {
                        continue;
                    };
                    visible = visible.intersect(bounds);
                    if visible.is_zero_area() {
                        return;
                    }
                }
            }
            seen[id as usize] = 2;
            chosen.push(id);
            for parent in ancestors {
                if seen[parent] == 2 {
                    break;
                }
                seen[parent] = 2;
                chosen.push(parent as u32);
            }
        };
        let clipped = tile.intersect(self.page);
        if !clipped.is_zero_area() {
            let grid = Self::GRID;
            let cell = |v: f64, start: bool, extent: f64| -> u32 {
                let scaled = v / extent * f64::from(grid);
                let coordinate = if start {
                    scaled.floor() as i64
                } else {
                    scaled.ceil() as i64 - 1
                };
                coordinate.clamp(0, i64::from(grid) - 1) as u32
            };
            let (cx0, cx1) = (
                cell(clipped.x0, true, self.page.width()),
                cell(clipped.x1, false, self.page.width()),
            );
            let (cy0, cy1) = (
                cell(clipped.y0, true, self.page.height()),
                cell(clipped.y1, false, self.page.height()),
            );
            for y in cy0..=cy1 {
                for x in cx0..=cx1 {
                    for &id in &self.cells[(y * grid + x) as usize] {
                        consider(id, &mut chosen);
                    }
                }
            }
        }
        for &id in &self.always {
            consider(id, &mut chosen);
        }
        let mut indices = Vec::with_capacity(chosen.len() * 2);
        for id in chosen {
            let node = &self.nodes[id as usize];
            let hoisted = node
                .clip
                .as_ref()
                .and_then(|clip| clip.rectangle)
                .is_some_and(|rect| rect.contains_rect(tile));
            if hoisted {
                continue;
            }
            if let Some(index) = node.open {
                indices.push(index);
            }
            if let Some(index) = node.draw {
                indices.push(index);
            }
            if let Some(index) = node.close {
                indices.push(index);
            }
        }
        indices.sort_unstable();
        Some(
            indices
                .into_iter()
                .map(|index| &page.items[index])
                .collect(),
        )
    }
}

/// Recognize a single closed axis-aligned rectangle without approximating curves.
fn axis_aligned_rect(path: &BezPath) -> Option<Rect> {
    use kurbo::PathEl;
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
            .any(|(i, p)| corners[..i].contains(p))
    {
        return None;
    }
    for i in 0..4 {
        let (a, b) = (corners[i], corners[(i + 1) % 4]);
        if (a.x == b.x) == (a.y == b.y) {
            return None;
        }
    }
    Some(path.bounding_box())
}
