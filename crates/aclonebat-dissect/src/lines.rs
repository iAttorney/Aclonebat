//! Baseline-aligned text lines and their horizontally separated segments.

use std::ops::Range;

use aclonebat_pde::{Rect, TextRun};

use crate::rules::Rules;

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
    runs.iter()
        .map(|run| run.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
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
                lines.push(Line::new(std::mem::take(&mut current), Zone::Spanning, rules));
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
