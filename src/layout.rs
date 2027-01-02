//! A session's view as the server describes it, and its projection onto cells.

use ratatui::layout::Rect;
use serde::Deserialize;

#[derive(Deserialize, Default, Clone, Debug)]
pub struct SessionView {
    pub session_id: String,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub label: String,
    pub active_window_id: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub windows: Vec<Window>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Window {
    pub window_id: String,
    #[serde(default)]
    pub label: String,
    pub focused_block_id: Option<String>,
    pub zoomed_block_id: Option<String>,
    pub tiled_zoomed_block_id: Option<String>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub layers: Vec<Layer>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Layer {
    pub kind: String,
    #[serde(default)]
    pub state: String,
    pub bounds: [f64; 4],
    pub layout: Option<Node>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub blocks: Vec<Block>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Block {
    pub block_id: String,
    #[serde(default)]
    pub label: String,
    pub owner: Option<String>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Node {
    pub block_id: Option<String>,
    pub split: Option<Box<Split>>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Split {
    pub split_id: String,
    pub direction: String,
    pub ratio: f64,
    pub before: Node,
    pub after: Node,
}

fn null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

impl SessionView {
    pub fn active_window(&self) -> Option<&Window> {
        let active = self.active_window_id.as_ref()?;
        self.windows
            .iter()
            .find(|window| &window.window_id == active)
    }

    pub fn active_index(&self) -> Option<usize> {
        let active = self.active_window_id.as_ref()?;
        self.windows
            .iter()
            .position(|window| &window.window_id == active)
    }

    pub fn focused_block(&self) -> Option<&str> {
        self.active_window()?.focused_block_id.as_deref()
    }

    pub fn blocks(&self) -> impl Iterator<Item = &Block> {
        self.windows.iter().flat_map(Window::blocks)
    }
}

impl Window {
    /// The label, unless Rex made it from the window's ID.
    pub fn given_label(&self) -> Option<&str> {
        let automatic = self
            .label
            .strip_prefix("Window ")
            .is_some_and(|id| id.len() == 8 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        (!self.label.is_empty() && !automatic).then_some(&self.label)
    }

    pub fn blocks(&self) -> impl Iterator<Item = &Block> {
        self.layers.iter().flat_map(|layer| &layer.blocks)
    }

    /// The tiled layout, which fills the window behind any floating layer.
    pub fn tiled(&self) -> Option<&Node> {
        self.layers
            .iter()
            .find(|layer| layer.kind == "tiled")?
            .layout
            .as_ref()
    }

    /// The layout of the layer that holds `block_id`.
    pub fn layout_of(&self, block_id: &str) -> Option<&Node> {
        let holds = |layer: &&Layer| layer.blocks.iter().any(|block| block.block_id == block_id);
        self.layers.iter().find(holds)?.layout.as_ref()
    }

    /// Whether a best-fit split of `block_id` puts the new pane beside it: when
    /// the pane is at least as wide as it is high, as it looks and not in cells.
    /// The window fills `area`, and `cell` is a cell's width and height in pixels.
    pub fn splits_side_by_side(
        &self,
        block_id: &str,
        area: Rect,
        cell: Option<(u16, u16)>,
    ) -> bool {
        // A split ends the zoom, so the pane's own size counts.
        let window = Window {
            zoomed_block_id: None,
            tiled_zoomed_block_id: None,
            ..self.clone()
        };
        let layers = window.place(area);
        let mut panes = layers.iter().flat_map(|layer| &layer.panes);
        let Some((_, pane)) = panes.find(|(block, _)| block == block_id) else {
            return true;
        };
        // Terminals that don't say have cells about twice as high as wide.
        let (width, height) = cell.unwrap_or((1, 2));
        u32::from(pane.width) * u32::from(width) >= u32::from(pane.height) * u32::from(height)
    }

    /// Panes and borders of every visible layer, from back to front.
    pub fn place(&self, area: Rect) -> Vec<PlacedLayer> {
        let mut placed = Vec::new();
        for layer in &self.layers {
            if layer.state == "minimized" {
                continue;
            }
            let Some(layout) = &layer.layout else {
                continue;
            };
            let mut result = PlacedLayer::default();
            if layer.kind == "tiled" {
                match &self.tiled_zoomed_block_id {
                    Some(zoomed) => result.panes.push((zoomed.clone(), area)),
                    None => layout.place(area, &mut result),
                }
            } else {
                let frame = scale(area, layer.bounds);
                result.frame = Some(frame);
                layout.place(inner(frame), &mut result);
            }
            placed.push(result);
        }
        if let Some(zoomed) = &self.zoomed_block_id
            && self.tiled_zoomed_block_id.as_ref() != Some(zoomed)
        {
            placed.push(PlacedLayer {
                panes: vec![(zoomed.clone(), area)],
                ..Default::default()
            });
        }
        placed
    }
}

#[derive(Default, Debug)]
pub struct PlacedLayer {
    /// The box around a floating layer.
    pub frame: Option<Rect>,
    pub panes: Vec<(String, Rect)>,
    pub borders: Vec<Border>,
}

/// The line between the two sides of a split. A block from each side names it in
/// `session.resize_pane`.
#[derive(Clone, Debug)]
pub struct Border {
    pub split_id: String,
    pub line: Rect,
    pub direction: String,
    pub before_block: String,
    pub after_block: String,
    /// Where the split starts and how many cells its two sides share.
    pub start: u16,
    pub cells: u16,
}

impl Border {
    /// The ratio that puts this border at `position` along its axis.
    pub fn ratio_at(&self, position: i32) -> Option<f64> {
        if self.cells < 2 {
            return None;
        }
        let before = (position - i32::from(self.start)).clamp(1, i32::from(self.cells) - 1);
        Some(f64::from(before) / f64::from(self.cells))
    }

    pub fn position(&self) -> i32 {
        i32::from(if self.direction == "vertical" {
            self.line.y
        } else {
            self.line.x
        })
    }
}

impl Node {
    pub fn first_block(&self) -> &str {
        match (&self.split, &self.block_id) {
            (Some(split), _) => split.before.first_block(),
            (None, Some(block)) => block,
            (None, None) => "",
        }
    }

    pub fn contains(&self, block_id: &str) -> bool {
        match &self.split {
            Some(split) => split.before.contains(block_id) || split.after.contains(block_id),
            None => self.block_id.as_deref() == Some(block_id),
        }
    }

    fn place(&self, area: Rect, result: &mut PlacedLayer) {
        let Some(split) = &self.split else {
            if let Some(block) = &self.block_id {
                result.panes.push((block.clone(), area));
            }
            return;
        };
        let vertical = split.direction == "vertical";
        let (start, length) = if vertical {
            (area.y, area.height)
        } else {
            (area.x, area.width)
        };
        let cells = length.saturating_sub(1);
        let mut before = (f64::from(cells) * split.ratio).round() as u16;
        if cells >= 2 {
            before = before.clamp(1, cells - 1);
        }
        let after = cells - before;
        let (first, line, second) = if vertical {
            (
                Rect {
                    height: before,
                    ..area
                },
                Rect {
                    y: area.y + before,
                    height: length.min(1),
                    ..area
                },
                Rect {
                    y: area.y + length - after,
                    height: after,
                    ..area
                },
            )
        } else {
            (
                Rect {
                    width: before,
                    ..area
                },
                Rect {
                    x: area.x + before,
                    width: length.min(1),
                    ..area
                },
                Rect {
                    x: area.x + length - after,
                    width: after,
                    ..area
                },
            )
        };
        result.borders.push(Border {
            split_id: split.split_id.clone(),
            line,
            direction: split.direction.clone(),
            before_block: split.before.first_block().to_string(),
            after_block: split.after.first_block().to_string(),
            start,
            cells,
        });
        split.before.place(first, result);
        split.after.place(second, result);
    }

    /// The split whose border `resize-pane` moves for a block: the border after
    /// it, or the one before it when the block is last along that axis.
    pub fn resize_target(&self, block_id: &str, direction: &str) -> Option<&str> {
        let (mut border_after, mut border_before) = (None, None);
        let mut node = self;
        while let Some(split) = &node.split {
            let in_before = split.before.contains(block_id);
            if split.direction == direction {
                let border = if in_before {
                    &mut border_after
                } else {
                    &mut border_before
                };
                *border = Some(split.split_id.as_str());
            }
            node = if in_before {
                &split.before
            } else {
                &split.after
            };
        }
        border_after.or(border_before)
    }
}

pub fn inner(frame: Rect) -> Rect {
    Rect {
        x: frame.x + 1.min(frame.width),
        y: frame.y + 1.min(frame.height),
        width: frame.width.saturating_sub(2),
        height: frame.height.saturating_sub(2),
    }
}

/// Scale `[x, y, w, h]` fractions to cells inside `area`.
pub fn scale(area: Rect, [x, y, w, h]: [f64; 4]) -> Rect {
    let along = |length: u16, fraction: f64| (f64::from(length) * fraction).round() as u16;
    let (left, top) = (along(area.width, x), along(area.height, y));
    let (right, bottom) = (along(area.width, x + w), along(area.height, y + h));
    Rect {
        x: area.x + left,
        y: area.y + top,
        width: right.saturating_sub(left),
        height: bottom.saturating_sub(top),
    }
    .intersection(area)
}

/// A centred box taking a percentage of `area`, as `display-popup -w -h` does.
pub fn centered(area: Rect, width_percent: u16, height_percent: u16) -> Rect {
    let part = |length: u16, percent: u16| (u32::from(length) * u32::from(percent) / 100) as u16;
    let (width, height) = (
        part(area.width, width_percent),
        part(area.height, height_percent),
    );
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn leaf(id: &str) -> serde_json::Value {
        json!({"rect": [0, 0, 1, 1], "block_id": id})
    }

    fn split(
        direction: &str,
        before: serde_json::Value,
        after: serde_json::Value,
    ) -> serde_json::Value {
        json!({"rect": [0, 0, 1, 1], "split": {
            "split_id": direction, "direction": direction, "ratio": 0.5, "before": before, "after": after}})
    }

    /// a | b
    ///   | -
    ///   | c
    fn node() -> Node {
        serde_json::from_value(split(
            "horizontal",
            leaf("a"),
            split("vertical", leaf("b"), leaf("c")),
        ))
        .unwrap()
    }

    #[test]
    fn panes_and_borders_cover_the_area_exactly() {
        for (width, height) in [(80, 24), (81, 25), (7, 5), (3, 3)] {
            let mut placed = PlacedLayer::default();
            node().place(Rect::new(0, 0, width, height), &mut placed);
            let cells: u32 = placed
                .panes
                .iter()
                .map(|(_, rect)| rect.area())
                .sum::<u32>()
                + placed
                    .borders
                    .iter()
                    .map(|border| border.line.area())
                    .sum::<u32>();
            assert_eq!(
                cells,
                u32::from(width) * u32::from(height),
                "{width}x{height}"
            );
        }
    }

    #[test]
    fn a_best_fit_split_crosses_the_longer_side() {
        let mut window: Window = serde_json::from_value(json!({
            "window_id": "w", "layers": [{"kind": "tiled", "bounds": [0, 0, 1, 1], "layout": split(
                "horizontal", leaf("a"), split("vertical", leaf("b"), leaf("c")))}]}))
        .unwrap();
        let area = Rect::new(0, 0, 101, 41);
        // a is 50 by 41 cells, b is 50 by 20.
        assert!(!window.splits_side_by_side("a", area, None));
        assert!(window.splits_side_by_side("b", area, None));
        // Square cells make a pane wider than it is high.
        assert!(window.splits_side_by_side("a", area, Some((10, 10))));
        assert!(!window.splits_side_by_side("b", area, Some((10, 30))));
        // The size without the zoom counts.
        window.tiled_zoomed_block_id = Some("a".to_string());
        window.zoomed_block_id = Some("a".to_string());
        assert!(!window.splits_side_by_side("a", area, None));
    }

    #[test]
    fn tiny_areas_do_not_panic() {
        for width in 0..4 {
            for height in 0..4 {
                node().place(Rect::new(0, 0, width, height), &mut PlacedLayer::default());
            }
        }
    }

    #[test]
    fn a_border_ratio_round_trips_through_layout() {
        let mut placed = PlacedLayer::default();
        node().place(Rect::new(10, 0, 81, 24), &mut placed);
        let border = &placed.borders[0];
        for position in 12..88 {
            let ratio = border.ratio_at(position).unwrap();
            assert_eq!(
                (f64::from(border.cells) * ratio).round() as i32 + 10,
                position
            );
        }
    }

    #[test]
    fn resize_moves_the_border_after_the_pane_or_else_the_one_before() {
        assert_eq!(node().resize_target("a", "horizontal"), Some("horizontal"));
        assert_eq!(node().resize_target("c", "horizontal"), Some("horizontal"));
        assert_eq!(node().resize_target("b", "vertical"), Some("vertical"));
        assert_eq!(node().resize_target("a", "vertical"), None);
        let nested: Node = serde_json::from_value(split(
            "vertical",
            json!({"split": {
            "split_id": "inner", "direction": "vertical", "ratio": 0.5,
            "before": leaf("a"), "after": leaf("b")}}),
            leaf("c"),
        ))
        .unwrap();
        assert_eq!(nested.resize_target("a", "vertical"), Some("inner"));
        assert_eq!(nested.resize_target("b", "vertical"), Some("vertical"));
    }
}
