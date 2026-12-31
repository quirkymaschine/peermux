//! A window's split tree.

use crate::command::Dir;
use crate::proto::PaneId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Node {
    Leaf(PaneId),
    /// `horizontal`: side by side (tmux `split-window -h`), else stacked.
    Split {
        horizontal: bool,
        ratio: f32,
        a: Box<Node>,
        b: Box<Node>,
    },
}

fn divide(area: Rect, horizontal: bool, ratio: f32) -> (Rect, Rect) {
    let total = if horizontal { area.w } else { area.h };
    // One cell goes to the separator.
    let (la, lb) = if total < 3 {
        (total, 0)
    } else {
        let avail = total - 1;
        let la = ((avail as f32 * ratio).round() as u16).clamp(1, avail - 1);
        (la, avail - la)
    };
    if horizontal {
        (Rect { w: la, ..area }, Rect { x: area.x + la + 1, w: lb, ..area })
    } else {
        (Rect { h: la, ..area }, Rect { y: area.y + la + 1, h: lb, ..area })
    }
}

pub const LAYOUTS: [&str; 5] = ["even-horizontal", "even-vertical", "main-horizontal", "main-vertical", "tiled"];

fn even(mut nodes: Vec<Node>, horizontal: bool) -> Node {
    let n = nodes.len();
    let first = nodes.remove(0);
    if nodes.is_empty() {
        return first;
    }
    Node::Split { horizontal, ratio: 1.0 / n as f32, a: Box::new(first), b: Box::new(even(nodes, horizontal)) }
}

impl Node {
    /// One of tmux's preset layouts over these panes, in order.
    pub fn preset(name: &str, panes: &[PaneId]) -> Option<Node> {
        let leaves = |p: &[PaneId]| p.iter().map(|id| Node::Leaf(*id)).collect::<Vec<_>>();
        let (first, rest) = panes.split_first()?;
        Some(match name {
            "even-horizontal" => even(leaves(panes), true),
            "even-vertical" => even(leaves(panes), false),
            "main-horizontal" | "main-vertical" if rest.is_empty() => Node::Leaf(*first),
            "main-horizontal" => {
                Node::Split { horizontal: false, ratio: 0.5, a: Box::new(Node::Leaf(*first)), b: Box::new(even(leaves(rest), true)) }
            }
            "main-vertical" => Node::Split { horizontal: true, ratio: 0.5, a: Box::new(Node::Leaf(*first)), b: Box::new(even(leaves(rest), false)) },
            "tiled" => {
                let cols = (panes.len() as f64).sqrt().ceil() as usize;
                even(panes.chunks(cols).map(|row| even(leaves(row), true)).collect(), false)
            }
            _ => return None,
        })
    }

    /// The tree with only the panes `keep` accepts.
    pub fn filter(&self, keep: &dyn Fn(PaneId) -> bool) -> Option<Node> {
        match self {
            Node::Leaf(id) => keep(*id).then(|| self.clone()),
            Node::Split { horizontal, ratio, a, b } => match (a.filter(keep), b.filter(keep)) {
                (Some(a), Some(b)) => Some(Node::Split { horizontal: *horizontal, ratio: *ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(n), None) | (None, Some(n)) => Some(n),
                (None, None) => None,
            },
        }
    }

    pub fn panes(&self) -> Vec<PaneId> {
        match self {
            Node::Leaf(id) => vec![*id],
            Node::Split { a, b, .. } => {
                let mut v = a.panes();
                v.extend(b.panes());
                v
            }
        }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.panes().contains(&id)
    }

    /// Panes that have no room (w or h of 0) are left out.
    pub fn rects(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        match self {
            Node::Leaf(id) => {
                if area.w == 0 || area.h == 0 {
                    vec![]
                } else {
                    vec![(*id, area)]
                }
            }
            Node::Split { horizontal, ratio, a, b } => {
                let (ra, rb) = divide(area, *horizontal, *ratio);
                let mut v = a.rects(ra);
                v.extend(b.rects(rb));
                v
            }
        }
    }

    /// Split `target` in two; the new pane goes right of / below it.
    pub fn split(&mut self, target: PaneId, new: PaneId, horizontal: bool) -> bool {
        match self {
            Node::Leaf(id) if *id == target => {
                *self = Node::Split { horizontal, ratio: 0.5, a: Box::new(Node::Leaf(target)), b: Box::new(Node::Leaf(new)) };
                true
            }
            Node::Leaf(_) => false,
            Node::Split { a, b, .. } => a.split(target, new, horizontal) || b.split(target, new, horizontal),
        }
    }

    /// The tree without `target`; None if that was the only pane.
    pub fn remove(self, target: PaneId) -> Option<Node> {
        match self {
            Node::Leaf(id) if id == target => None,
            Node::Leaf(_) => Some(self),
            Node::Split { horizontal, ratio, a, b } => match (a.remove(target), b.remove(target)) {
                (Some(a), Some(b)) => Some(Node::Split { horizontal, ratio, a: Box::new(a), b: Box::new(b) }),
                (Some(n), None) | (None, Some(n)) => Some(n),
                (None, None) => None,
            },
        }
    }

    pub fn swap(&mut self, x: PaneId, y: PaneId) {
        match self {
            Node::Leaf(id) if *id == x => *id = y,
            Node::Leaf(id) if *id == y => *id = x,
            Node::Leaf(_) => {}
            Node::Split { a, b, .. } => {
                a.swap(x, y);
                b.swap(x, y);
            }
        }
    }

    /// Move the nearest divider of the right orientation around `target` by
    /// `delta` cells (positive: right/down).
    fn resize_inner(&mut self, area: Rect, target: PaneId, horiz: bool, delta: i32) -> bool {
        let Node::Split { horizontal, ratio, a, b } = self else {
            return false;
        };
        let (ra, rb) = divide(area, *horizontal, *ratio);
        let in_a = a.contains(target);
        if !in_a && !b.contains(target) {
            return false;
        }
        let deeper = if in_a { a.resize_inner(ra, target, horiz, delta) } else { b.resize_inner(rb, target, horiz, delta) };
        if deeper {
            return true;
        }
        if *horizontal != horiz {
            return false;
        }
        let total = if horiz { area.w } else { area.h };
        if total < 3 {
            return true;
        }
        let avail = (total - 1) as i32;
        let cur = if horiz { ra.w } else { ra.h } as i32;
        let new = (cur + delta).clamp(1, avail - 1);
        *ratio = new as f32 / avail as f32;
        true
    }

    /// Move the divider at the right edge (`horiz`) or the bottom edge of
    /// `pane` to column or row `to` of the screen. Each side keeps a cell.
    pub fn move_divider(&mut self, area: Rect, pane: PaneId, horiz: bool, to: u16) -> bool {
        let Node::Split { horizontal, ratio, a, b } = self else {
            return false;
        };
        let (ra, rb) = divide(area, *horizontal, *ratio);
        let in_a = a.contains(pane);
        if !in_a && !b.contains(pane) {
            return false;
        }
        if if in_a { a.move_divider(ra, pane, horiz, to) } else { b.move_divider(rb, pane, horiz, to) } {
            return true;
        }
        // The nearest split of that direction with the pane on its first
        // side: the pane reaches that divider.
        if *horizontal != horiz || !in_a {
            return false;
        }
        let (total, start) = if horiz { (area.w, area.x) } else { (area.h, area.y) };
        if total < 3 {
            return true;
        }
        let avail = (total - 1) as i32;
        let new = (to as i32 - start as i32).clamp(1, avail - 1);
        *ratio = new as f32 / avail as f32;
        true
    }

    pub fn resize(&mut self, area: Rect, target: PaneId, dir: Dir, n: u16) {
        let (horiz, delta) = match dir {
            Dir::Left => (true, -(n as i32)),
            Dir::Right => (true, n as i32),
            Dir::Up => (false, -(n as i32)),
            Dir::Down => (false, n as i32),
        };
        self.resize_inner(area, target, horiz, delta);
    }
}

/// The pane next to `from` in direction `dir`, preferring the one that lines
/// up with `from`'s top-left corner (as tmux does).
pub fn neighbor(rects: &[(PaneId, Rect)], from: PaneId, dir: Dir) -> Option<PaneId> {
    let f = rects.iter().find(|(id, _)| *id == from)?.1;
    let overlap = |a0: u16, a1: u16, b0: u16, b1: u16| a0 < b1 && b0 < a1;
    rects
        .iter()
        .filter(|(id, r)| {
            *id != from
                && match dir {
                    Dir::Left => r.x + r.w + 1 == f.x && overlap(r.y, r.y + r.h, f.y, f.y + f.h),
                    Dir::Right => f.x + f.w + 1 == r.x && overlap(r.y, r.y + r.h, f.y, f.y + f.h),
                    Dir::Up => r.y + r.h + 1 == f.y && overlap(r.x, r.x + r.w, f.x, f.x + f.w),
                    Dir::Down => f.y + f.h + 1 == r.y && overlap(r.x, r.x + r.w, f.x, f.x + f.w),
                }
        })
        .min_by_key(|(_, r)| match dir {
            Dir::Left | Dir::Right => r.y.abs_diff(f.y),
            Dir::Up | Dir::Down => r.x.abs_diff(f.x),
        })
        .map(|(id, _)| *id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Rect = Rect { x: 0, y: 0, w: 81, h: 25 };

    fn tree() -> Node {
        // 1 | 2
        //   | -
        //   | 3
        let mut n = Node::Leaf(1);
        assert!(n.split(1, 2, true));
        assert!(n.split(2, 3, false));
        n
    }

    #[test]
    fn rects_tile_the_area() {
        let r = tree().rects(AREA);
        assert_eq!(r[0], (1, Rect { x: 0, y: 0, w: 40, h: 25 }));
        assert_eq!(r[1], (2, Rect { x: 41, y: 0, w: 40, h: 12 }));
        assert_eq!(r[2], (3, Rect { x: 41, y: 13, w: 40, h: 12 }));
    }

    #[test]
    fn a_divider_moves_to_where_it_is_put() {
        // 1 | (2 over 3): 1 is 40 wide, the line is column 40.
        let mut n = tree();
        assert!(n.move_divider(AREA, 1, true, 30));
        let r = n.rects(AREA);
        assert_eq!((r[0].1.w, r[1].1.x, r[1].1.w), (30, 31, 50));
        // The line under 2, to row 5.
        assert!(n.move_divider(AREA, 2, false, 5));
        let r = n.rects(AREA);
        assert_eq!((r[1].1.h, r[2].1.y, r[2].1.h), (5, 6, 19));
        // Never past the edges: each side keeps a cell.
        assert!(n.move_divider(AREA, 1, true, 500));
        assert_eq!(n.rects(AREA)[1].1.w, 1);
        assert!(n.move_divider(AREA, 1, true, 0));
        assert_eq!(n.rects(AREA)[0].1.w, 1);
        // No such line: nothing below 1 or 3, nothing right of 2, no pane 9.
        let before = n.clone();
        assert!(!n.move_divider(AREA, 1, false, 5) && !n.move_divider(AREA, 3, false, 5));
        assert!(!n.move_divider(AREA, 2, true, 5) && !n.move_divider(AREA, 9, true, 5));
        assert_eq!(n, before);
        // In a row of three the middle pane's right edge is the inner line.
        let mut n = Node::preset("even-horizontal", &[1, 2, 3]).unwrap();
        let area = Rect { x: 0, y: 0, w: 92, h: 10 };
        assert!(n.move_divider(area, 2, true, 70));
        let r = n.rects(area);
        assert_eq!((r[0].1.w, r[1].1.x + r[1].1.w, r[2].1.x), (30, 70, 71));
    }

    #[test]
    fn focus_moves_by_direction() {
        let r = tree().rects(AREA);
        assert_eq!(neighbor(&r, 1, Dir::Right), Some(2));
        assert_eq!(neighbor(&r, 2, Dir::Down), Some(3));
        assert_eq!(neighbor(&r, 3, Dir::Left), Some(1));
        assert_eq!(neighbor(&r, 3, Dir::Up), Some(2));
        assert_eq!(neighbor(&r, 1, Dir::Left), None);
    }

    #[test]
    fn remove_collapses() {
        let n = tree().remove(2).unwrap();
        assert_eq!(n.panes(), [1, 3]);
        assert!(matches!(n, Node::Split { horizontal: true, .. }));
        assert_eq!(Node::Leaf(1).remove(1), None);
        assert_eq!(tree().remove(9).unwrap(), tree());
    }

    #[test]
    fn resize_moves_the_right_divider() {
        let mut n = tree();
        n.resize(AREA, 3, Dir::Left, 5);
        n.resize(AREA, 3, Dir::Up, 2);
        let r = n.rects(AREA);
        assert_eq!(r[0].1.w, 35);
        assert_eq!(r[1].1, Rect { x: 36, y: 0, w: 45, h: 10 });
        assert_eq!(r[2].1.h, 14);
        // Clamped: nothing shrinks below one cell.
        n.resize(AREA, 1, Dir::Left, 500);
        assert_eq!(n.rects(AREA)[0].1.w, 1);
    }

    #[test]
    fn tiny_areas_do_not_panic() {
        for w in 0..6 {
            for h in 0..6 {
                let r = tree().rects(Rect { x: 0, y: 0, w, h });
                assert!(r.iter().all(|(_, r)| r.w > 0 && r.h > 0 && r.x + r.w <= w && r.y + r.h <= h));
            }
        }
    }

    #[test]
    fn presets() {
        let panes = [1, 2, 3, 4, 5];
        for name in LAYOUTS {
            let n = Node::preset(name, &panes).unwrap();
            assert_eq!(n.panes(), panes, "{name}");
            let r = n.rects(Rect { x: 0, y: 0, w: 120, h: 40 });
            assert_eq!(r.len(), 5, "{name}");
            assert_eq!(Node::preset(name, &[7]).unwrap(), Node::Leaf(7));
        }
        let r = Node::preset("even-horizontal", &[1, 2, 3]).unwrap().rects(Rect { x: 0, y: 0, w: 92, h: 10 });
        assert_eq!(r.iter().map(|(_, r)| r.w).collect::<Vec<_>>(), [30, 30, 30]);
        let r = Node::preset("tiled", &[1, 2, 3, 4]).unwrap().rects(Rect { x: 0, y: 0, w: 81, h: 21 });
        assert_eq!(r[3].1, Rect { x: 41, y: 11, w: 40, h: 10 });
        let r = Node::preset("main-vertical", &[1, 2, 3]).unwrap().rects(Rect { x: 0, y: 0, w: 81, h: 21 });
        assert_eq!((r[0].1.h, r[1].1.h, r[2].1.h), (21, 10, 10));
        assert_eq!(Node::preset("nope", &panes), None);
        assert_eq!(Node::preset("tiled", &[]), None);
    }

    #[test]
    fn filter_keeps_shape() {
        assert_eq!(tree().filter(&|id| id != 2).unwrap().panes(), [1, 3]);
        assert_eq!(tree().filter(&|_| false), None);
        assert_eq!(tree().filter(&|_| true).unwrap(), tree());
    }

    #[test]
    fn swap() {
        let mut n = tree();
        n.swap(1, 3);
        assert_eq!(n.panes(), [3, 2, 1]);
    }
}
