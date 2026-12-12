//! Axis-aligned rules (table borders, separators) from painted paths. Rules
//! are hard barriers for text grouping.

use super::PathRef;
use crate::Rect;

/// Max deviation (pt) for a segment to count as axis-aligned.
const AXIS_TOLERANCE: f32 = 1.0;
/// Collinear rules closer than this (pt) merge.
const MERGE_TOLERANCE: f32 = 1.0;
/// Shorter segments are ignored (curve chords, ticks, glyph-like shapes).
const MIN_LENGTH: f32 = 4.0;
/// A filled rectangle at most this thick (pt) is a rule.
const THIN_FILL: f32 = 2.0;

/// `pos` is the y (horizontal) or x (vertical) coordinate; `lo..hi` the extent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rule {
    pub pos: f32,
    pub lo: f32,
    pub hi: f32,
}

impl Rule {
    pub fn overlap(self, lo: f32, hi: f32) -> f32 {
        (self.hi.min(hi) - self.lo.max(lo)).max(0.0)
    }
}

/// Merged rules, each list sorted by `pos`.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    pub horizontal: Vec<Rule>,
    pub vertical: Vec<Rule>,
}

impl Rules {
    pub fn detect(paths: &[PathRef]) -> Self {
        let mut rules = Self::default();
        for path in paths {
            rules.add_path(path);
        }
        Self { horizontal: merge_collinear(rules.horizontal), vertical: merge_collinear(rules.vertical) }
    }

    fn add_path(&mut self, path: &PathRef) {
        if path.paint.strokes() {
            for &[x0, y0, x1, y1] in path.segments {
                self.add(Rect::new(x0, y0, x1, y1), AXIS_TOLERANCE);
            }
        }
        if path.paint.fills() {
            self.add(path.bbox, THIN_FILL);
        }
    }

    /// Adds `b` as a horizontal or vertical rule when it is at most
    /// `thickness` thick and long enough.
    fn add(&mut self, b: Rect, thickness: f32) {
        let (w, h) = (b.width(), b.height());
        if h <= thickness && w >= MIN_LENGTH {
            self.horizontal.push(Rule { pos: (b.y0 + b.y1) / 2.0, lo: b.x0, hi: b.x1 });
        } else if w <= thickness && h >= MIN_LENGTH {
            self.vertical.push(Rule { pos: (b.x0 + b.x1) / 2.0, lo: b.y0, hi: b.y1 });
        }
    }

    /// True when a vertical rule strictly between `x_lo` and `x_hi` covers at
    /// least half of `y_lo..y_hi`.
    pub fn vertical_between(&self, x_lo: f32, x_hi: f32, y_lo: f32, y_hi: f32) -> bool {
        let need = (y_hi - y_lo).max(0.0) * 0.5;
        in_range(&self.vertical, x_lo, x_hi).iter().any(|r| {
            let covered = r.overlap(y_lo, y_hi);
            covered > 0.0 && covered >= need
        })
    }

    /// True when a horizontal rule separates line `upper` from `lower`.
    /// Underlines of the upper line do not count.
    pub fn separates(&self, upper: Rect, upper_size: f32, lower: Rect, lower_size: f32) -> bool {
        let (y_lo, y_hi) = (lower.y0 + lower_size * 0.5, upper.y0 + upper_size * 0.15);
        let (x_lo, x_hi) = if upper.x1.min(lower.x1) > upper.x0.max(lower.x0) {
            (upper.x0.max(lower.x0), upper.x1.min(lower.x1))
        } else {
            (upper.x0.min(lower.x0), upper.x1.max(lower.x1))
        };
        in_range(&self.horizontal, y_lo, y_hi).iter().any(|r| {
            let underline = r.pos >= upper.y0 - upper_size * 0.3 && r.lo >= upper.x0 - 2.0 && r.hi <= upper.x1 + 2.0;
            let covered = r.overlap(x_lo, x_hi);
            !underline && covered > 0.0 && covered >= (x_hi - x_lo).min(r.hi - r.lo) * 0.5
        })
    }
}

/// True when the path paints at least one rule; such paths never become a `Graphic`.
pub(crate) fn is_rule(path: &PathRef) -> bool {
    let mut rules = Rules::default();
    rules.add_path(path);
    !rules.horizontal.is_empty() || !rules.vertical.is_empty()
}

/// Rules whose position is strictly inside `lo..hi` (`rules` sorted by `pos`).
fn in_range(rules: &[Rule], lo: f32, hi: f32) -> &[Rule] {
    let start = rules.partition_point(|r| r.pos <= lo);
    let end = rules.partition_point(|r| r.pos < hi).max(start);
    rules.get(start..end).unwrap_or_default()
}

/// Merges collinear rules whose extents overlap or touch; sorted by `pos`.
fn merge_collinear(mut rules: Vec<Rule>) -> Vec<Rule> {
    rules.sort_by(|a, b| a.pos.total_cmp(&b.pos).then(a.lo.total_cmp(&b.lo)));
    let mut merged: Vec<Rule> = Vec::with_capacity(rules.len());
    let mut rest = rules.as_mut_slice();
    while let Some(base) = rest.first().map(|r| r.pos) {
        let split = rest.iter().position(|r| r.pos - base > MERGE_TOLERANCE).unwrap_or(rest.len());
        let (group, tail) = rest.split_at_mut(split);
        group.sort_by(|a, b| a.lo.total_cmp(&b.lo));
        let mut current = group[0];
        for rule in &group[1..] {
            if rule.lo <= current.hi + MERGE_TOLERANCE {
                current.hi = current.hi.max(rule.hi);
            } else {
                merged.push(current);
                current = *rule;
            }
        }
        merged.push(current);
        rest = tail;
    }
    merged.sort_by(|a, b| a.pos.total_cmp(&b.pos));
    merged
}
