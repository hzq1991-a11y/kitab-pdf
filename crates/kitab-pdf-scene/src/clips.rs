//! Ownership-preserving normalization of adjacent equal clipping scopes.
use crate::Item;

pub(crate) fn coalesce(items: Vec<Item>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    let mut input = items.into_iter().peekable();
    let mut open: Vec<usize> = Vec::new();
    while let Some(item) = input.next() {
        match item {
            Item::PushClip { .. } => {
                open.push(out.len());
                out.push(item);
            }
            Item::PopClip => {
                let same = match (open.last().and_then(|index| out.get(*index)), input.peek()) {
                    (
                        Some(Item::PushClip { path, rule }),
                        Some(Item::PushClip {
                            path: next,
                            rule: next_rule,
                        }),
                    ) => path == next && rule == next_rule,
                    _ => false,
                };
                if same {
                    // Keeping this scope open preserves draw order. Only the
                    // immediately adjacent equal push/pop disappear, at any depth.
                    input.next();
                } else {
                    open.pop();
                    out.push(Item::PopClip);
                }
            }
            Item::PushMask(mut mask) => {
                mask.items = coalesce(std::mem::take(&mut mask.items));
                out.push(Item::PushMask(mask));
            }
            item => out.push(item),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Color, FillRule, MaskKind, MaskScene, Paint};
    use kurbo::{Rect, Shape};

    fn clip(rule: FillRule) -> Item {
        Item::PushClip {
            path: Rect::new(0.0, 0.0, 20.0, 20.0).to_path(0.1),
            rule,
        }
    }
    fn fill() -> Item {
        Item::Fill {
            path: Rect::new(2.0, 2.0, 5.0, 5.0).to_path(0.1),
            paint: Paint::Solid(Color::BLACK),
            rule: FillRule::NonZero,
        }
    }

    #[test]
    fn adjacent_equal_scopes_are_merged_inside_an_outer_clip() {
        let outer = Item::PushClip {
            path: Rect::new(-1.0, -1.0, 30.0, 30.0).to_path(0.1),
            rule: FillRule::NonZero,
        };
        let result = coalesce(vec![
            outer,
            clip(FillRule::NonZero),
            fill(),
            Item::PopClip,
            clip(FillRule::NonZero),
            fill(),
            Item::PopClip,
            Item::PopClip,
        ]);
        assert_eq!(result.len(), 6);
        assert!(matches!(
            &result[2..4],
            [Item::Fill { .. }, Item::Fill { .. }]
        ));
    }

    #[test]
    fn different_winding_rules_do_not_merge() {
        let result = coalesce(vec![
            clip(FillRule::NonZero),
            fill(),
            Item::PopClip,
            clip(FillRule::EvenOdd),
            fill(),
            Item::PopClip,
        ]);
        assert_eq!(result.len(), 6);
    }

    #[test]
    fn an_unclipped_drawing_between_scopes_is_preserved() {
        let items = vec![
            clip(FillRule::NonZero),
            fill(),
            Item::PopClip,
            fill(),
            clip(FillRule::NonZero),
            fill(),
            Item::PopClip,
        ];
        let result = coalesce(items.clone());
        assert_eq!(result, items);
    }

    #[test]
    fn image_payload_allocations_are_moved_even_inside_masks() {
        let rgba = vec![20; 16];
        let original_ptr = rgba.as_ptr();
        let image = Item::Image {
            width: 2,
            height: 2,
            rgba,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        };
        let mask = MaskScene {
            background: None,
            transfer: None,
            kind: MaskKind::Alpha,
            items: vec![
                clip(FillRule::NonZero),
                image,
                Item::PopClip,
                clip(FillRule::NonZero),
                fill(),
                Item::PopClip,
            ],
        };
        let result = coalesce(vec![Item::PushMask(Box::new(mask)), Item::PopMask]);
        let Item::PushMask(mask) = &result[0] else {
            panic!("mask was removed")
        };
        assert_eq!(mask.items.len(), 4);
        let Item::Image { rgba, .. } = &mask.items[1] else {
            panic!("image was removed")
        };
        assert_eq!(
            rgba.as_ptr(),
            original_ptr,
            "normalization must not clone RGBA payloads"
        );
    }
}
