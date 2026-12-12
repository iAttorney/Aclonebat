//! Horizontal and vertical rules (table borders, separators) derived from
//! painted vector paths. Rules act as hard barriers for text grouping.

use aclonebat_pde::{PathElement, Rect};

/// Max deviation (pt) for a segment to count as axis-aligned.
const AXIS_TOLERANCE: f32 = 1.0;
/// Collinear rules closer than this (pt) are merged.
const MERGE_TOLERANCE: f32 = 1.0;
/// Shorter segments are ignored (curve chords, ticks, glyph-like shapes).
const MIN_RULE_LENGTH: f32 = 4.0;
/// A filled rectangle at most this thick (pt) is drawn as a rule.
const THIN_FILL_MAX: f32 = 2.0;
/// Fraction of the text height a vertical rule must cover to split a line.
const VERTICAL_COVERAGE: f32 = 0.5;
/// Fraction of the shared span a horizontal rule must cover to separate lines.
const HORIZONTAL_COVERAGE: f32 = 0.5;

/// An axis-aligned rule: `pos` is the y (horizontal) or x (vertical)
/// coordinate; `lo..hi` is its extent along the other axis.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Rule {
    pub pos: f32,
    pub lo: f32,
    pub hi: f32,
}

impl Rule {
    fn len(&self) -> f32 {
        self.hi - self.lo
    }

    /// Length of the overlap between the rule's extent and `lo..hi`.
    pub fn overlap(&self, lo: f32, hi: f32) -> f32 {
        (self.hi.min(hi) - self.lo.max(lo)).max(0.0)
    }
}

/// Merged page rules, each list sorted by `pos`.
#[derive(Debug, Default)]
pub(crate) struct Rules {
    pub horizontal: Vec<Rule>,
    pub vertical: Vec<Rule>,
}

impl Rules {
    /// Builds rules from stroked path segments and thin filled rectangles.
    pub fn detect(paths: &[&PathElement]) -> Self {
        let mut horizontal = Vec::new();
        let mut vertical = Vec::new();
        for path in paths {
            if path.stroked {
                for segment in &path.segments {
                    classify_segment(*segment, &mut horizontal, &mut vertical);
                }
            }
            if path.filled {
                classify_thin_fill(path.bbox, &mut horizontal, &mut vertical);
            }
        }
        Self {
            horizontal: merge_collinear(horizontal),
            vertical: merge_collinear(vertical),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.horizontal.is_empty() && self.vertical.is_empty()
    }

    /// True when a vertical rule lies strictly between `x_lo` and `x_hi` and
    /// covers at least half of the text span `y_lo..y_hi`.
    pub fn vertical_between(&self, x_lo: f32, x_hi: f32, y_lo: f32, y_hi: f32) -> bool {
        let need = (y_hi - y_lo).max(0.0) * VERTICAL_COVERAGE;
        in_pos_range(&self.vertical, x_lo, x_hi)
            .iter()
            .any(|rule| rule.overlap(y_lo, y_hi) > 0.0 && rule.overlap(y_lo, y_hi) >= need)
    }

    /// True when a horizontal rule separates the `upper` text line from the
    /// `lower` one. Underlines of the upper line (just below its baseline and
    /// no wider than its text) do not count.
    pub fn separates_lines(
        &self,
        upper: Rect,
        upper_size: f32,
        lower: Rect,
        lower_size: f32,
    ) -> bool {
        let y_lo = lower.y0 + lower_size * 0.5;
        let y_hi = upper.y0 + upper_size * 0.15;
        let (x_lo, x_hi) = shared_span(upper.x0, upper.x1, lower.x0, lower.x1);
        in_pos_range(&self.horizontal, y_lo, y_hi).iter().any(|rule| {
            let underline = rule.pos >= upper.y0 - upper_size * 0.3
                && rule.lo >= upper.x0 - 2.0
                && rule.hi <= upper.x1 + 2.0;
            let need = (x_hi - x_lo).min(rule.len()) * HORIZONTAL_COVERAGE;
            !underline && rule.overlap(x_lo, x_hi) > 0.0 && rule.overlap(x_lo, x_hi) >= need
        })
    }

    /// True when a rule lies in the gap between two disjoint boxes: a
    /// vertical rule between side-by-side boxes, or a horizontal rule between
    /// stacked boxes.
    pub fn separates_boxes(&self, a: Rect, b: Rect) -> bool {
        let (left, right) = if a.x0 <= b.x0 { (a, b) } else { (b, a) };
        if left.x1 <= right.x0 {
            let (y_lo, y_hi) = shared_span(a.y0, a.y1, b.y0, b.y1);
            if self.vertical_between(left.x1 - 1.0, right.x0 + 1.0, y_lo, y_hi) {
                return true;
            }
        }
        let (upper, lower) = if a.y0 >= b.y0 { (a, b) } else { (b, a) };
        if lower.y1 <= upper.y0 {
            let (x_lo, x_hi) = shared_span(a.x0, a.x1, b.x0, b.x1);
            let need = (x_hi - x_lo) * HORIZONTAL_COVERAGE;
            return in_pos_range(&self.horizontal, lower.y1 - 1.0, upper.y0 + 1.0)
                .iter()
                .any(|rule| rule.overlap(x_lo, x_hi) > 0.0 && rule.overlap(x_lo, x_hi) >= need);
        }
        false
    }
}

/// The overlap of two spans, or their union when they do not overlap.
fn shared_span(a_lo: f32, a_hi: f32, b_lo: f32, b_hi: f32) -> (f32, f32) {
    let lo = a_lo.max(b_lo);
    let hi = a_hi.min(b_hi);
    if hi > lo {
        (lo, hi)
    } else {
        (a_lo.min(b_lo), a_hi.max(b_hi))
    }
}

/// Rules (sorted by `pos`) whose position is strictly inside `lo..hi`.
pub(crate) fn in_pos_range(rules: &[Rule], lo: f32, hi: f32) -> &[Rule] {
    let start = rules.partition_point(|rule| rule.pos <= lo);
    let end = rules.partition_point(|rule| rule.pos < hi).max(start);
    &rules[start..end]
}

fn classify_segment(segment: [f32; 4], horizontal: &mut Vec<Rule>, vertical: &mut Vec<Rule>) {
    let [x0, y0, x1, y1] = segment;
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    if dy <= AXIS_TOLERANCE && dx >= MIN_RULE_LENGTH {
        horizontal.push(Rule {
            pos: (y0 + y1) / 2.0,
            lo: x0.min(x1),
            hi: x0.max(x1),
        });
    } else if dx <= AXIS_TOLERANCE && dy >= MIN_RULE_LENGTH {
        vertical.push(Rule {
            pos: (x0 + x1) / 2.0,
            lo: y0.min(y1),
            hi: y0.max(y1),
        });
    }
}

fn classify_thin_fill(bbox: Rect, horizontal: &mut Vec<Rule>, vertical: &mut Vec<Rule>) {
    let width = bbox.x1 - bbox.x0;
    let height = bbox.y1 - bbox.y0;
    if height <= THIN_FILL_MAX && width >= MIN_RULE_LENGTH {
        horizontal.push(Rule {
            pos: (bbox.y0 + bbox.y1) / 2.0,
            lo: bbox.x0,
            hi: bbox.x1,
        });
    } else if width <= THIN_FILL_MAX && height >= MIN_RULE_LENGTH {
        vertical.push(Rule {
            pos: (bbox.x0 + bbox.x1) / 2.0,
            lo: bbox.y0,
            hi: bbox.y1,
        });
    }
}

/// Merges collinear rules (positions within `MERGE_TOLERANCE`) whose extents
/// overlap or touch. Returns rules sorted by position.
fn merge_collinear(mut rules: Vec<Rule>) -> Vec<Rule> {
    rules.sort_by(|a, b| a.pos.total_cmp(&b.pos).then(a.lo.total_cmp(&b.lo)));
    let mut merged: Vec<Rule> = Vec::with_capacity(rules.len());
    let mut start = 0usize;
    while start < rules.len() {
        let base = rules[start].pos;
        let mut end = start;
        while end < rules.len() && rules[end].pos - base <= MERGE_TOLERANCE {
            end += 1;
        }
        let group = &mut rules[start..end];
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
        start = end;
    }
    merged.sort_by(|a, b| a.pos.total_cmp(&b.pos));
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(segments: Vec<[f32; 4]>) -> PathElement {
        PathElement {
            bbox: Rect::new(0.0, 0.0, 1.0, 1.0),
            first_op_index: 0,
            op_index: 1,
            stroked: true,
            filled: false,
            segments,
            in_form: false,
        }
    }

    #[test]
    fn merges_collinear_and_overlapping_segments() {
        let path = stroke(vec![
            [10.0, 100.0, 60.0, 100.0],
            [59.5, 100.4, 120.0, 100.4],
            [200.0, 100.0, 260.0, 100.0],
            [50.0, 10.0, 50.0, 90.0],
            [0.0, 0.0, 2.0, 2.0],
        ]);
        let rules = Rules::detect(&[&path]);
        assert_eq!(rules.horizontal.len(), 2, "{rules:?}");
        assert_eq!(rules.horizontal[0].lo, 10.0);
        assert_eq!(rules.horizontal[0].hi, 120.0);
        assert_eq!(rules.vertical.len(), 1);
    }

    #[test]
    fn thin_filled_rect_becomes_rule() {
        let path = PathElement {
            bbox: Rect::new(72.0, 500.0, 540.0, 500.8),
            first_op_index: 0,
            op_index: 1,
            stroked: false,
            filled: true,
            segments: Vec::new(),
            in_form: false,
        };
        let rules = Rules::detect(&[&path]);
        assert_eq!(rules.horizontal.len(), 1);
        assert!(rules.vertical.is_empty());
    }
}
