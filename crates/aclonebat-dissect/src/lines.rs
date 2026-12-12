//! Baseline-aligned text lines, their horizontally separated segments, and
//! the whitespace gutter between two columns.

use std::ops::Range;

use aclonebat_pde::{Rect, TextRun};

use crate::rules::Rules;

/// Page-width fraction where a column gutter may start.
const GUTTER_BAND_LOW: f32 = 0.30;
/// Page-width fraction where a column gutter may end.
const GUTTER_BAND_HIGH: f32 = 0.70;
/// Minimum gutter width as a fraction of the page width.
const GUTTER_MIN_WIDTH_RATIO: f32 = 0.03;
/// Absolute minimum gutter width (pt).
const MIN_GUTTER_WIDTH: f32 = 18.0;
/// Minimum number of segments that must sit on each side of a gutter.
const MIN_GUTTER_SEGMENTS: usize = 2;

/// Horizontal zone of a run or node relative to a detected column gutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Zone {
    Left,
    Right,
    Spanning,
}

impl Zone {
    pub fn index(self) -> usize {
        match self {
            Zone::Left => 0,
            Zone::Spanning => 1,
            Zone::Right => 2,
        }
    }
}

pub(crate) fn zone_for_bbox(bbox: Rect, gutter: Option<(f32, f32)>) -> Zone {
    match gutter {
        None => Zone::Spanning,
        Some((gutter_left, gutter_right)) => {
            if bbox.x1 <= gutter_left {
                Zone::Left
            } else if bbox.x0 >= gutter_right {
                Zone::Right
            } else {
                Zone::Spanning
            }
        }
    }
}

/// A horizontally separated piece of a line: a table cell candidate.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    pub text: String,
    pub bbox: Rect,
    /// Indices into the owning line's `runs`.
    pub runs: Range<usize>,
    /// True when a vertical rule separates this segment from the previous one.
    pub after_rule: bool,
}

/// A baseline-aligned group of text runs, sorted left to right.
#[derive(Debug, Clone)]
pub(crate) struct Line<'a> {
    pub runs: Vec<&'a TextRun>,
    pub text: String,
    pub bbox: Rect,
    pub font_name: &'a str,
    pub font_size: f32,
    /// Op indices of the line's editable runs (runs drawn inside Form
    /// XObjects are read-only and contribute none).
    pub source_op_indices: Vec<usize>,
    pub zone: Zone,
    pub segments: Vec<Segment>,
}

impl<'a> Line<'a> {
    pub fn new(mut runs: Vec<&'a TextRun>, zone: Zone, rules: &Rules) -> Self {
        runs.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
        let text = join_run_text(&runs);
        let bbox = union_bbox(runs.iter().map(|run| run.bbox));
        let source_op_indices = editable_ops(&runs);
        // Character-weighted dominant style so a leading superscript or
        // footnote marker does not break paragraph merging.
        let dominant = dominant_run(&runs);
        let font_name = dominant.map(|run| run.font_name.as_str()).unwrap_or("");
        let font_size = dominant.map(|run| run.font_size).unwrap_or(12.0);
        let segments = segments_of(&runs, font_size, bbox, rules);
        Line {
            runs,
            text,
            bbox,
            font_name,
            font_size,
            source_op_indices,
            zone,
            segments,
        }
    }
}

pub(crate) fn join_run_text(runs: &[&TextRun]) -> String {
    let mut text = String::new();
    let mut prev: Option<&TextRun> = None;

    for &run in runs {
        if run.text.is_empty() {
            continue;
        }
        let has_leading_ws = run.text.starts_with(char::is_whitespace);
        let trimmed = run.text.trim();
        if trimmed.is_empty() {
            if !text.is_empty() && !text.ends_with(' ') {
                text.push(' ');
            }
            prev = Some(run);
            continue;
        }

        if let Some(p) = prev {
            let prev_trailing_ws = p.text.ends_with(char::is_whitespace);
            let gap = run.bbox.x0 - p.bbox.x1;
            let ref_size = p.font_size.min(run.font_size).max(1.0);
            let word_gap = gap > ref_size * 0.18;
            if !text.is_empty()
                && !text.ends_with(' ')
                && (prev_trailing_ws || has_leading_ws || word_gap)
            {
                text.push(' ');
            }
        }
        text.push_str(trimmed);
        prev = Some(run);
    }

    text.trim().to_string()
}

pub(crate) fn union_bbox(boxes: impl Iterator<Item = Rect>) -> Rect {
    boxes
        .reduce(Rect::union)
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))
}

pub(crate) fn editable_ops(runs: &[&TextRun]) -> Vec<usize> {
    runs.iter()
        .filter(|run| !run.in_form)
        .map(|run| run.op_index)
        .collect()
}

pub(crate) fn dominant_run<'a>(runs: &[&'a TextRun]) -> Option<&'a TextRun> {
    runs.iter()
        .copied()
        .max_by_key(|run| run.text.trim().chars().count())
}

/// Splits a line's runs into horizontally separated segments. A gap wider
/// than 2.2x the font size (at least 20pt) or a vertical rule between two
/// runs starts a new segment, so normal word spacing never splits prose.
fn segments_of(runs: &[&TextRun], font_size: f32, bbox: Rect, rules: &Rules) -> Vec<Segment> {
    let gap_threshold = (font_size * 2.2).max(20.0);
    let mut segments: Vec<Segment> = Vec::new();
    let mut start = 0usize;
    let mut after_rule = false;

    for idx in 1..runs.len() {
        let prev = runs[idx - 1].bbox;
        let run = runs[idx].bbox;
        let at_rule = !rules.vertical.is_empty()
            && rules.vertical_between(
                (prev.x0 + prev.x1) / 2.0,
                (run.x0 + run.x1) / 2.0,
                bbox.y0,
                bbox.y1,
            );
        if at_rule || run.x0 - prev.x1 > gap_threshold {
            segments.push(segment(runs, start..idx, after_rule));
            start = idx;
            after_rule = at_rule;
        }
    }
    if start < runs.len() {
        segments.push(segment(runs, start..runs.len(), after_rule));
    }
    segments
}

fn segment(runs: &[&TextRun], range: Range<usize>, after_rule: bool) -> Segment {
    let members = &runs[range.clone()];
    Segment {
        text: join_run_text(members),
        bbox: union_bbox(members.iter().map(|run| run.bbox)),
        runs: range,
        after_rule,
    }
}

/// Groups runs sorted top-to-bottom (descending Y) into baseline-aligned
/// lines. Whitespace-only runs are dropped.
pub(crate) fn group_runs_into_lines<'a>(runs: &[&'a TextRun], rules: &Rules) -> Vec<Line<'a>> {
    let mut lines: Vec<Line<'a>> = Vec::new();
    let mut current: Vec<&'a TextRun> = Vec::new();
    let mut current_y0 = 0.0f32;
    let mut current_font_size = 0.0f32;

    for &run in runs {
        if run.text.trim().is_empty() {
            continue;
        }
        let tolerance = run.font_size.max(current_font_size) * 0.4;
        let same_line = !current.is_empty() && (run.bbox.y0 - current_y0).abs() <= tolerance;
        if !same_line {
            if !current.is_empty() {
                lines.push(Line::new(
                    std::mem::take(&mut current),
                    Zone::Spanning,
                    rules,
                ));
            }
            current_y0 = run.bbox.y0;
            current_font_size = run.font_size;
        }
        current.push(run);
    }
    if !current.is_empty() {
        lines.push(Line::new(current, Zone::Spanning, rules));
    }
    lines
}

/// Sorts runs top-to-bottom (descending PDF Y), then left-to-right.
pub(crate) fn sort_reading_order(runs: &mut [&TextRun]) {
    runs.sort_by(|a, b| {
        b.bbox
            .y0
            .total_cmp(&a.bbox.y0)
            .then_with(|| a.bbox.x0.total_cmp(&b.bbox.x0))
    });
}

/// Vertical extent `(min y0, max y1)` of a set of boxes.
type VerticalSpan = (f32, f32);

/// Merges sorted, possibly overlapping spans into maximal disjoint spans;
/// touching spans merge too, since they leave no whitespace between them.
fn merge_spans(mut spans: Vec<(f32, f32)>) -> Vec<(f32, f32)> {
    spans.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut merged: Vec<(f32, f32)> = Vec::with_capacity(spans.len());
    for (lo, hi) in spans {
        match merged.last_mut() {
            Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

/// Finds a vertical whitespace gutter across the middle of the page using
/// coalesced line segments (never raw word-level runs).
///
/// The middle band of the page is projected onto the X axis: every segment
/// that neither spans the whole band (headers, footers, full-width rules) nor
/// lies outside it covers a piece of the band, and the free gaps between the
/// merged covered pieces are the only columns of whitespace that cross no
/// text. Prefix/suffix vertical extents over the segments sorted by their right
/// and left edges then make each gap an O(log n) test.
///
/// A gutter is accepted only when at least two segments lie entirely on each
/// side with vertical overlap (true side-by-side columns) and the strip is at
/// least 18pt (or 3% of the page width) wide. The widest such strip wins,
/// preferring one closer to the page center and then the leftmost.
pub(crate) fn detect_gutter(segments: &[&Segment], media_box: Rect) -> Option<(f32, f32)> {
    if segments.len() < 2 * MIN_GUTTER_SEGMENTS {
        return None;
    }
    let page_width = media_box.x1 - media_box.x0;
    if page_width <= 0.0 {
        return None;
    }
    let band_lo = media_box.x0 + page_width * GUTTER_BAND_LOW;
    let band_hi = media_box.x0 + page_width * GUTTER_BAND_HIGH;
    let min_width = (page_width * GUTTER_MIN_WIDTH_RATIO).max(MIN_GUTTER_WIDTH);
    let center = (media_box.x0 + media_box.x1) / 2.0;

    let mut covered: Vec<(f32, f32)> = Vec::new();
    for segment in segments {
        let bbox = segment.bbox;
        if bbox.x0 <= band_lo && bbox.x1 >= band_hi {
            continue;
        }
        let (lo, hi) = (bbox.x0.max(band_lo), bbox.x1.min(band_hi));
        if hi > lo {
            covered.push((lo, hi));
        }
    }
    if covered.is_empty() {
        return None;
    }
    let covered = merge_spans(covered);

    // Segments ending at or before a gap bound it on the left; aggregating
    // their vertical extent by right edge gives a prefix table.
    let mut by_right_edge: Vec<(f32, Rect)> = segments
        .iter()
        .map(|segment| (segment.bbox.x1, segment.bbox))
        .collect();
    by_right_edge.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut left_spans: Vec<VerticalSpan> = Vec::with_capacity(by_right_edge.len());
    let (mut y_lo, mut y_hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for (_, bbox) in &by_right_edge {
        y_lo = y_lo.min(bbox.y0);
        y_hi = y_hi.max(bbox.y1);
        left_spans.push((y_lo, y_hi));
    }

    // Symmetrically, a suffix table over segments sorted by their left edge.
    let mut by_left_edge: Vec<(f32, Rect)> = segments
        .iter()
        .map(|segment| (segment.bbox.x0, segment.bbox))
        .collect();
    by_left_edge.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut right_spans: Vec<VerticalSpan> = vec![(0.0, 0.0); by_left_edge.len()];
    let (mut y_lo, mut y_hi) = (f32::INFINITY, f32::NEG_INFINITY);
    for idx in (0..by_left_edge.len()).rev() {
        let bbox = by_left_edge[idx].1;
        y_lo = y_lo.min(bbox.y0);
        y_hi = y_hi.max(bbox.y1);
        right_spans[idx] = (y_lo, y_hi);
    }

    let mut gaps: Vec<(f32, f32)> = Vec::with_capacity(covered.len() + 1);
    let mut cursor = band_lo;
    for &(lo, hi) in &covered {
        if lo > cursor {
            gaps.push((cursor, lo));
        }
        cursor = cursor.max(hi);
    }
    if cursor < band_hi {
        gaps.push((cursor, band_hi));
    }

    let mut best: Option<(f32, f32)> = None;
    let mut best_width = 0.0f32;
    let mut best_distance = f32::INFINITY;
    for (gap_lo, gap_hi) in gaps {
        let width = gap_hi - gap_lo;
        if width < min_width {
            continue;
        }
        let left_count = by_right_edge.partition_point(|(right, _)| *right <= gap_lo);
        let right_count =
            by_left_edge.len() - by_left_edge.partition_point(|(left, _)| *left < gap_hi);
        if left_count < MIN_GUTTER_SEGMENTS || right_count < MIN_GUTTER_SEGMENTS {
            continue;
        }
        let (left_y0, left_y1) = left_spans[left_count - 1];
        let (right_y0, right_y1) = right_spans[by_left_edge.len() - right_count];
        if left_y1 <= right_y0 || right_y1 <= left_y0 {
            continue;
        }
        let distance = ((gap_lo + gap_hi) / 2.0 - center).abs();
        let better = match best {
            None => true,
            Some((best_lo, _)) => {
                width > best_width
                    || (width == best_width && distance < best_distance)
                    || (width == best_width && distance == best_distance && gap_lo < best_lo)
            }
        };
        if better {
            best = Some((gap_lo, gap_hi));
            best_width = width;
            best_distance = distance;
        }
    }
    best
}

/// Splits a line wherever a vertical rule separates two of its segments so
/// text on either side of a rule never joins the same block.
pub(crate) fn split_line_at_rules<'a>(line: Line<'a>, rules: &Rules) -> Vec<Line<'a>> {
    if !line.segments.iter().any(|segment| segment.after_rule) {
        return vec![line];
    }
    let mut parts = Vec::new();
    let mut current: Vec<&'a TextRun> = Vec::new();
    for segment in &line.segments {
        if segment.after_rule && !current.is_empty() {
            parts.push(Line::new(std::mem::take(&mut current), line.zone, rules));
        }
        current.extend_from_slice(&line.runs[segment.runs.clone()]);
    }
    if !current.is_empty() {
        parts.push(Line::new(current, line.zone, rules));
    }
    parts
}

/// Splits a line at the column gutter so runs from different columns never
/// merge into one text line. Runs crossing the gutter form their own part.
pub(crate) fn split_line_by_gutter<'a>(
    line: Line<'a>,
    gutter: Option<(f32, f32)>,
    rules: &Rules,
) -> Vec<Line<'a>> {
    if gutter.is_none() {
        return vec![Line {
            zone: Zone::Spanning,
            ..line
        }];
    }
    let mut parts = Vec::new();
    let mut current: Vec<&'a TextRun> = Vec::new();
    let mut current_zone = Zone::Spanning;
    for run in line.runs {
        let zone = zone_for_bbox(run.bbox, gutter);
        if !current.is_empty() && zone != current_zone {
            parts.push(Line::new(std::mem::take(&mut current), current_zone, rules));
        }
        current_zone = zone;
        current.push(run);
    }
    if !current.is_empty() {
        parts.push(Line::new(current, current_zone, rules));
    }
    parts
}
