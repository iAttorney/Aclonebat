//! Baseline-aligned text lines, their horizontally separated segments, and
//! the whitespace gutter between two columns.

use std::ops::Range;

use super::Run;
use super::rules::Rules;
use crate::Rect;

/// `(left, right)` x-extent of a whitespace strip between two columns.
pub(crate) type Gutter = (f32, f32);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Zone {
    Left,
    Spanning,
    Right,
}

impl Zone {
    pub fn of(bbox: Rect, gutter: Option<Gutter>) -> Self {
        match gutter {
            Some((left, _)) if bbox.x1 <= left => Self::Left,
            Some((_, right)) if bbox.x0 >= right => Self::Right,
            Some(_) | None => Self::Spanning,
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Left => 0,
            Self::Spanning => 1,
            Self::Right => 2,
        }
    }
}

/// A horizontally separated piece of a line: a table-cell candidate.
#[derive(Debug, Clone)]
pub(crate) struct Segment {
    pub text: String,
    pub bbox: Rect,
    /// Indices into the line's `runs`.
    pub runs: Range<usize>,
    /// A vertical rule separates this segment from the previous one.
    pub after_rule: bool,
}

/// Baseline-aligned runs, left to right.
#[derive(Debug, Clone)]
pub(crate) struct Line<'a> {
    pub runs: Vec<&'a Run<'a>>,
    pub text: String,
    pub bbox: Rect,
    pub font: &'a str,
    pub size: f32,
    pub ops: Vec<usize>,
    pub zone: Zone,
    pub segments: Vec<Segment>,
}

impl<'a> Line<'a> {
    pub fn new(mut runs: Vec<&'a Run<'a>>, zone: Zone, rules: &Rules) -> Self {
        runs.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
        let bbox = union(&runs);
        // Character-weighted dominant style, so a leading superscript does
        // not break paragraph merging.
        let dominant = dominant(&runs);
        let size = dominant.map_or(12.0, |r| r.size);
        Line {
            text: join_text(&runs),
            bbox,
            font: dominant.map_or("", |r| r.font),
            size,
            ops: runs.iter().filter_map(|r| r.op).collect(),
            zone,
            segments: segments(&runs, size, bbox, rules),
            runs,
        }
    }

    /// Splits wherever a vertical rule separates two segments.
    pub fn split_at_rules(self, rules: &Rules) -> Vec<Self> {
        if !self.segments.iter().any(|s| s.after_rule) {
            return vec![self];
        }
        let mut parts = Vec::new();
        let mut current = Vec::new();
        for segment in &self.segments {
            if segment.after_rule && !current.is_empty() {
                parts.push(Line::new(std::mem::take(&mut current), self.zone, rules));
            }
            current.extend_from_slice(self.runs.get(segment.runs.clone()).unwrap_or_default());
        }
        parts.push(Line::new(current, self.zone, rules));
        parts
    }

    /// Splits at the column gutter so runs of different columns never merge.
    pub fn split_by_gutter(self, gutter: Option<Gutter>, rules: &Rules) -> Vec<Self> {
        if gutter.is_none() {
            return vec![Line { zone: Zone::Spanning, ..self }];
        }
        let mut parts = Vec::new();
        let mut current = Vec::new();
        let mut zone = Zone::Spanning;
        for run in self.runs {
            let run_zone = Zone::of(run.bbox, gutter);
            if !current.is_empty() && run_zone != zone {
                parts.push(Line::new(std::mem::take(&mut current), zone, rules));
            }
            zone = run_zone;
            current.push(run);
        }
        if !current.is_empty() {
            parts.push(Line::new(current, zone, rules));
        }
        parts
    }
}

pub(crate) fn union(runs: &[&Run]) -> Rect {
    runs.iter().map(|r| r.bbox).reduce(Rect::union).unwrap_or_default()
}

pub(crate) fn dominant<'a>(runs: &[&'a Run<'a>]) -> Option<&'a Run<'a>> {
    runs.iter().copied().max_by_key(|r| r.text.trim().chars().count())
}

/// Joins run texts, inserting a space at word gaps (> 0.18 em) or existing
/// whitespace.
pub(crate) fn join_text(runs: &[&Run]) -> String {
    let mut text = String::new();
    let mut prev: Option<&Run> = None;
    for &run in runs {
        let trimmed = run.text.trim();
        let gap = prev.is_some_and(|p| {
            p.text.ends_with(char::is_whitespace)
                || run.text.starts_with(char::is_whitespace)
                || run.bbox.x0 - p.bbox.x1 > p.size.min(run.size).max(1.0) * 0.18
        });
        let wants_space = (trimmed.is_empty() && !run.text.is_empty()) || (gap && !trimmed.is_empty());
        if wants_space && !text.is_empty() && !text.ends_with(' ') {
            text.push(' ');
        }
        text.push_str(trimmed);
        if !run.text.is_empty() {
            prev = Some(run);
        }
    }
    text.trim().to_owned()
}

/// A gap wider than 2.2 em (at least 20pt) or a vertical rule between two
/// runs starts a new segment, so word spacing never splits prose.
fn segments(runs: &[&Run], size: f32, bbox: Rect, rules: &Rules) -> Vec<Segment> {
    let threshold = (size * 2.2).max(20.0);
    let mut out = Vec::new();
    let (mut start, mut after_rule) = (0, false);
    for (i, pair) in runs.windows(2).enumerate() {
        let (prev, run) = (pair[0].bbox, pair[1].bbox);
        let at_rule =
            !rules.vertical.is_empty() && rules.vertical_between(prev.center().0, run.center().0, bbox.y0, bbox.y1);
        if at_rule || run.x0 - prev.x1 > threshold {
            out.push(segment(runs, start..i + 1, after_rule));
            (start, after_rule) = (i + 1, at_rule);
        }
    }
    if start < runs.len() {
        out.push(segment(runs, start..runs.len(), after_rule));
    }
    out
}

fn segment(runs: &[&Run], range: Range<usize>, after_rule: bool) -> Segment {
    let members = runs.get(range.clone()).unwrap_or_default();
    Segment { text: join_text(members), bbox: union(members), runs: range, after_rule }
}

/// Top-to-bottom, then left-to-right.
pub(crate) fn sort_reading_order(runs: &mut [&Run]) {
    runs.sort_by(|a, b| b.bbox.y0.total_cmp(&a.bbox.y0).then(a.bbox.x0.total_cmp(&b.bbox.x0)));
}

/// Groups runs in reading order into baseline-aligned lines (tolerance
/// 0.4 em); whitespace-only runs are dropped.
pub(crate) fn group<'a>(runs: &[&'a Run<'a>], rules: &Rules) -> Vec<Line<'a>> {
    let mut lines = Vec::new();
    let mut current: Vec<&Run> = Vec::new();
    let (mut y0, mut size) = (0.0f32, 0.0f32);
    for &run in runs.iter().filter(|r| !r.text.trim().is_empty()) {
        let same_line = !current.is_empty() && (run.bbox.y0 - y0).abs() <= run.size.max(size) * 0.4;
        if !same_line {
            if !current.is_empty() {
                lines.push(Line::new(std::mem::take(&mut current), Zone::Spanning, rules));
            }
            (y0, size) = (run.bbox.y0, run.size);
        }
        current.push(run);
    }
    if !current.is_empty() {
        lines.push(Line::new(current, Zone::Spanning, rules));
    }
    lines
}

/// Finds a vertical whitespace strip across the middle 30–70% of the page
/// that no line segment crosses, with at least two segments fully on each
/// side overlapping vertically, and at least max(3% of the width, 18pt)
/// wide. The widest strip wins, then the one nearest the center.
pub(crate) fn detect_gutter(lines: &[Line], view: Rect) -> Option<Gutter> {
    let boxes: Vec<Rect> = lines.iter().flat_map(|l| l.segments.iter().map(|s| s.bbox)).collect();
    let width = view.width();
    if boxes.len() < 4 || width <= 0.0 {
        return None;
    }
    let (band_lo, band_hi) = (view.x0 + width * 0.3, view.x0 + width * 0.7);
    let min_width = (width * 0.03).max(18.0);
    let mut covered: Vec<(f32, f32)> = boxes
        .iter()
        .filter(|b| !(b.x0 <= band_lo && b.x1 >= band_hi))
        .map(|b| (b.x0.max(band_lo), b.x1.min(band_hi)))
        .filter(|(lo, hi)| hi > lo)
        .collect();
    if covered.is_empty() {
        return None;
    }
    covered.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut gaps = Vec::new();
    let mut cursor = band_lo;
    for (lo, hi) in covered.into_iter().chain([(band_hi, band_hi)]) {
        if lo > cursor {
            gaps.push((cursor, lo));
        }
        cursor = cursor.max(hi);
    }
    let center = view.center().0;
    let score = |&(lo, hi): &Gutter| (hi - lo, -((lo + hi) / 2.0 - center).abs());
    gaps.into_iter().filter(|&(lo, hi)| hi - lo >= min_width && separates_columns(&boxes, lo, hi)).fold(
        None,
        |best: Option<Gutter>, gap| match best {
            Some(b) if score(&gap) <= score(&b) => Some(b),
            Some(_) | None => Some(gap),
        },
    )
}

fn separates_columns(boxes: &[Rect], lo: f32, hi: f32) -> bool {
    let extent = |side: Vec<&Rect>| {
        (side.len() >= 2)
            .then(|| side.iter().fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), r| (a.min(r.y0), b.max(r.y1))))
    };
    let left = extent(boxes.iter().filter(|b| b.x1 <= lo).collect());
    let right = extent(boxes.iter().filter(|b| b.x0 >= hi).collect());
    matches!((left, right), (Some(l), Some(r)) if l.1 > r.0 && r.1 > l.0)
}
