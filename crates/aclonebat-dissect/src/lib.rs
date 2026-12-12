use aclonebat_pde::{PdeElement, PdePageContent, Rect, TextRun};
use rstar::{AABB, RTree, RTreeObject};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    Heading,
    Paragraph,
    ListItem,
    Table,
    /// One cell of a table; id is `{table_id}/r{row}c{col}`.
    TableCell,
    Image,
    /// Aggregated vector graphics (rules, borders, shapes); never has text.
    Graphic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextStyle {
    pub font_name: String,
    pub font_size: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomNode {
    pub id: String,
    pub kind: NodeKind,
    pub bbox: Rect,
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cells: Option<Vec<Vec<String>>>,
    pub style: Option<TextStyle>,
    pub source_op_indices: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageDom {
    pub page_number: u32,
    pub media_box: Rect,
    /// Visible region the renderer draws (CropBox ∩ MediaBox), PDF user space.
    pub view_box: Rect,
    /// Page `/Rotate` (0, 90, 180, 270), applied clockwise when displayed.
    #[serde(default)]
    pub rotation: u16,
    pub nodes: Vec<DomNode>,
}

#[derive(Debug, Clone)]
struct SpatialNode {
    node_index: usize,
    bbox: Rect,
}

impl RTreeObject for SpatialNode {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        AABB::from_corners([self.bbox.x0, self.bbox.y0], [self.bbox.x1, self.bbox.y1])
    }
}

/// Spatial index over a dissected page's Semantic DOM nodes.
pub struct PageSpatialIndex {
    tree: RTree<SpatialNode>,
}

impl PageSpatialIndex {
    pub fn build(dom: &PageDom) -> Self {
        let items: Vec<SpatialNode> = dom
            .nodes
            .iter()
            .enumerate()
            .map(|(node_index, node)| SpatialNode {
                node_index,
                bbox: node.bbox,
            })
            .collect();
        Self {
            tree: RTree::bulk_load(items),
        }
    }

    /// Returns indices of DOM nodes whose bounding box intersects `region`.
    pub fn query_rect(&self, region: Rect) -> Vec<usize> {
        let env = AABB::from_corners([region.x0, region.y0], [region.x1, region.y1]);
        self.tree
            .locate_in_envelope_intersecting(&env)
            .map(|item| item.node_index)
            .collect()
    }
}

/// Horizontal zone of a run or node relative to a detected column gutter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Zone {
    Left,
    Right,
    Spanning,
}

impl Zone {
    fn index(self) -> usize {
        match self {
            Zone::Left => 0,
            Zone::Spanning => 1,
            Zone::Right => 2,
        }
    }
}

/// A baseline-aligned group of text runs (before column splitting).
#[derive(Debug, Clone)]
struct Line {
    runs: Vec<TextRun>,
    text: String,
    bbox: Rect,
    font_name: String,
    font_size: f32,
    source_op_indices: Vec<usize>,
    zone: Zone,
}

/// A horizontally separated piece of a line: a table cell candidate.
#[derive(Debug, Clone)]
struct Segment {
    text: String,
    bbox: Rect,
}

/// Fraction of the smaller box's area that must be covered before two text
/// blocks are considered duplicates of the same block.
const MERGE_OVERLAP_RATIO: f32 = 0.25;
/// Fraction of the narrower box's width that two nodes must share before
/// their overlapping vertical boundary is trimmed.
const TRIM_HORIZONTAL_OVERLAP_RATIO: f32 = 0.4;
/// Half of the gap left between two trimmed neighbours (in points).
const TRIM_INSET: f32 = 0.5;
/// Minimum height a box keeps after trimming; smaller boxes are left alone.
const MIN_TRIMMED_HEIGHT: f32 = 4.0;

/// Dissects raw PDE elements into an addressable Semantic DOM (`PageDom`).
///
/// Groups baseline-aligned text runs into lines, detects aligned tabular
/// regions and list items, merges wrapped lines into paragraphs/headings
/// (joining hyphenated words), clamps and de-overlaps the resulting boxes,
/// and orders nodes in reading order. When the page cleanly splits into two
/// columns at a whitespace gutter, left-column nodes precede right-column
/// nodes; full-width headers/footers keep their natural top/bottom position.
pub fn dissect_page(pde: &PdePageContent) -> PageDom {
    let mut sorted_runs: Vec<&TextRun> = Vec::new();
    let mut nodes: Vec<DomNode> = Vec::new();

    for elem in &pde.elements {
        match elem {
            PdeElement::TextRun(run) => sorted_runs.push(run),
            PdeElement::Path(_) => {}
            PdeElement::Image(img) => {
                nodes.push(DomNode {
                    id: String::new(),
                    kind: NodeKind::Image,
                    bbox: img.bbox,
                    text: None,
                    cells: None,
                    style: None,
                    source_op_indices: vec![img.op_index],
                });
            }
        }
    }

    // Sort text runs top-to-bottom (descending PDF Y), then left-to-right.
    sorted_runs.sort_by(|a, b| {
        b.bbox
            .y0
            .total_cmp(&a.bbox.y0)
            .then_with(|| a.bbox.x0.total_cmp(&b.bbox.x0))
    });
    let runs: Vec<TextRun> = sorted_runs.into_iter().cloned().collect();

    let lines = group_runs_into_lines(runs);
    // Coalesce adjacent inline runs into line segments before gutter detection
    // so word-level runs inside a single-column paragraph never hallucinate a
    // column gutter down the middle of the page.
    let line_segments: Vec<Segment> = lines.iter().flat_map(segments_of).collect();
    let gutter = detect_gutter(&line_segments, pde.media_box);

    // Tables are detected on whole lines first; a clean column gutter may
    // still split the remaining lines into independent column text.
    let (table_nodes, remaining_lines) = extract_tables(lines, gutter);
    nodes.extend(table_nodes);

    let flow_lines: Vec<Line> = remaining_lines
        .into_iter()
        .flat_map(|line| split_line_by_gutter(line, gutter))
        .collect();
    nodes.extend(group_lines_into_blocks(flow_lines));
    nodes = resolve_overlapping_nodes(nodes, pde.media_box);

    order_nodes(&mut nodes, gutter);

    for (idx, node) in nodes.iter_mut().enumerate() {
        let prefix = match node.kind {
            NodeKind::Heading => "h",
            NodeKind::Paragraph => "p",
            NodeKind::ListItem => "li",
            NodeKind::Table => "tbl",
            NodeKind::TableCell => "cell",
            NodeKind::Image => "img",
            NodeKind::Graphic => "g",
        };
        node.id = format!("p{}/{prefix}{idx}", pde.page_number);
    }

    PageDom {
        page_number: pde.page_number,
        media_box: pde.media_box,
        view_box: pde.crop_box,
        rotation: pde.rotation,
        nodes,
    }
}

/// Finds a vertical whitespace gutter across the middle of the page using
/// coalesced line segments (never raw word-level runs).
///
/// A gutter is accepted only when at least two segments lie strictly on each
/// side with vertical overlap (true side-by-side columns), at least 75% of
/// segments lie entirely on one side, and the strip is at least 18pt (or 3%
/// of the page width) wide.
fn detect_gutter(segments: &[Segment], media_box: Rect) -> Option<(f32, f32)> {
    if segments.len() < 4 {
        return None;
    }
    let page_width = media_box.x1 - media_box.x0;
    if page_width <= 0.0 {
        return None;
    }
    let band_lo = media_box.x0 + page_width * 0.30;
    let band_hi = media_box.x0 + page_width * 0.70;
    let min_width = (page_width * 0.03).max(18.0);
    let center = (media_box.x0 + media_box.x1) / 2.0;

    let mut left_edges: Vec<f32> = vec![band_lo];
    left_edges.extend(
        segments
            .iter()
            .map(|seg| seg.bbox.x1)
            .filter(|x| *x >= band_lo && *x <= band_hi),
    );
    left_edges.sort_by(|a, b| a.total_cmp(b));
    left_edges.dedup();

    let mut right_edges: Vec<f32> = vec![band_hi];
    right_edges.extend(
        segments
            .iter()
            .map(|seg| seg.bbox.x0)
            .filter(|x| *x >= band_lo && *x <= band_hi),
    );
    right_edges.sort_by(|a, b| a.total_cmp(b));
    right_edges.dedup();

    let mut best: Option<(f32, f32, usize)> = None;
    for &left in &left_edges {
        for &right in &right_edges {
            let width = right - left;
            if width < min_width {
                continue;
            }
            let mut left_count = 0usize;
            let mut right_count = 0usize;
            let mut crossings = 0usize;
            let mut left_y_min = f32::INFINITY;
            let mut left_y_max = f32::NEG_INFINITY;
            let mut right_y_min = f32::INFINITY;
            let mut right_y_max = f32::NEG_INFINITY;
            for seg in segments {
                if seg.bbox.x1 <= left {
                    left_count += 1;
                    left_y_min = left_y_min.min(seg.bbox.y0);
                    left_y_max = left_y_max.max(seg.bbox.y1);
                } else if seg.bbox.x0 >= right {
                    right_count += 1;
                    right_y_min = right_y_min.min(seg.bbox.y0);
                    right_y_max = right_y_max.max(seg.bbox.y1);
                } else {
                    crossings += 1;
                }
            }
            let vertical_overlap = left_y_max > right_y_min && right_y_max > left_y_min;
            if left_count < 2
                || right_count < 2
                || !vertical_overlap
                || crossings * 4 > segments.len()
            {
                continue;
            }
            let midpoint_distance = ((left + right) / 2.0 - center).abs();
            let is_better = match best {
                None => true,
                Some((best_left, best_right, best_crossings)) => {
                    let best_width = best_right - best_left;
                    let best_distance = ((best_left + best_right) / 2.0 - center).abs();
                    crossings < best_crossings
                        || (crossings == best_crossings && width > best_width)
                        || (crossings == best_crossings
                            && width == best_width
                            && midpoint_distance < best_distance)
                        || (crossings == best_crossings
                            && width == best_width
                            && midpoint_distance == best_distance
                            && left < best_left)
                }
            };
            if is_better {
                best = Some((left, right, crossings));
            }
        }
    }
    best.map(|(left, right, _)| (left, right))
}

fn zone_for_bbox(bbox: Rect, gutter: Option<(f32, f32)>) -> Zone {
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

/// Groups sorted runs into baseline-aligned lines, ordered by descending Y
/// and ascending X within each line.
fn group_runs_into_lines(runs: Vec<TextRun>) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let mut current_runs: Vec<TextRun> = Vec::new();
    let mut current_y0 = 0.0f32;
    let mut current_font_size = 0.0f32;

    for run in runs {
        if run.text.trim().is_empty() {
            continue;
        }
        let tolerance = run.font_size.max(current_font_size) * 0.4;
        let same_line = !current_runs.is_empty() && (run.bbox.y0 - current_y0).abs() <= tolerance;
        if same_line {
            current_runs.push(run);
        } else {
            if !current_runs.is_empty() {
                lines.push(line_from_runs(
                    std::mem::take(&mut current_runs),
                    Zone::Spanning,
                ));
            }
            current_y0 = run.bbox.y0;
            current_font_size = run.font_size;
            current_runs.push(run);
        }
    }
    if !current_runs.is_empty() {
        lines.push(line_from_runs(current_runs, Zone::Spanning));
    }
    lines
}

fn line_from_runs(mut runs: Vec<TextRun>, zone: Zone) -> Line {
    runs.sort_by(|a, b| a.bbox.x0.total_cmp(&b.bbox.x0));
    let text = runs
        .iter()
        .map(|run| run.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let bbox = runs
        .iter()
        .map(|run| run.bbox)
        .reduce(Rect::union)
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
    let source_op_indices = runs.iter().map(|run| run.op_index).collect();
    // Pick the character-weighted dominant font style on the line so a
    // leading superscript or footnote marker does not break paragraph merging.
    let dominant = runs
        .iter()
        .max_by_key(|run| run.text.trim().chars().count());
    let font_name = dominant
        .map(|run| run.font_name.clone())
        .unwrap_or_default();
    let font_size = dominant.map(|run| run.font_size).unwrap_or(12.0);
    Line {
        runs,
        text,
        bbox,
        font_name,
        font_size,
        source_op_indices,
        zone,
    }
}

/// Splits one line's runs into horizontally separated segments. A gap wider
/// than 2.2x the font size (at least 20pt) starts a new segment so normal
/// word spacing or justified prose never falsely splits into table columns.
fn segments_of(line: &Line) -> Vec<Segment> {
    let gap_threshold = (line.font_size * 2.2).max(20.0);
    let mut segments: Vec<Segment> = Vec::new();
    let mut current_runs: Vec<&TextRun> = Vec::new();
    let mut previous_x1: Option<f32> = None;

    for run in &line.runs {
        let starts_new = previous_x1.is_some_and(|x1| run.bbox.x0 - x1 > gap_threshold);
        if starts_new && !current_runs.is_empty() {
            segments.push(segment_from_runs(std::mem::take(&mut current_runs)));
        }
        previous_x1 = Some(run.bbox.x1);
        current_runs.push(run);
    }
    if !current_runs.is_empty() {
        segments.push(segment_from_runs(current_runs));
    }
    segments
}

fn segment_from_runs(runs: Vec<&TextRun>) -> Segment {
    let text = runs
        .iter()
        .map(|run| run.text.trim())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let bbox = runs
        .iter()
        .map(|run| run.bbox)
        .reduce(Rect::union)
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
    Segment { text, bbox }
}

/// Assigns segments to columns by start X, in order. Returns one cell per
/// column (empty when a column has no segment in this row), or `None` when a
/// segment aligns with no remaining column.
fn assign_segments(
    segments: &[Segment],
    column_starts: &[f32],
    tolerance: f32,
) -> Option<Vec<String>> {
    let mut cells = vec![String::new(); column_starts.len()];
    let mut next_column = 0usize;
    for segment in segments {
        let mut assigned = None;
        for (idx, &start) in column_starts.iter().enumerate().skip(next_column) {
            if (segment.bbox.x0 - start).abs() <= tolerance {
                assigned = Some(idx);
                break;
            }
        }
        let idx = assigned?;
        cells[idx] = segment.text.clone();
        next_column = idx + 1;
    }
    Some(cells)
}

fn is_table_row(
    candidate: &Line,
    first_line: &Line,
    previous_line: &Line,
    column_starts: &[f32],
    tolerance: f32,
) -> bool {
    if (candidate.font_size - first_line.font_size).abs() > 1.0 {
        return false;
    }
    let gap = previous_line.bbox.y0 - candidate.bbox.y1;
    if gap > candidate.font_size * 2.5 || gap < -candidate.font_size {
        return false;
    }
    let segments = segments_of(candidate);
    if segments.len() < 2 {
        return false;
    }
    match assign_segments(&segments, column_starts, tolerance) {
        Some(cells) => cells.iter().filter(|cell| !cell.is_empty()).count() >= 2,
        None => false,
    }
}

/// Two-segment rows split by a clean gutter whose segments are long text
/// lines are column text, not a two-column table.
fn is_column_text_rows(rows: &[Line], gutter: Option<(f32, f32)>) -> bool {
    let Some((gutter_left, gutter_right)) = gutter else {
        return false;
    };
    rows.iter().all(|row| {
        let segments = segments_of(row);
        segments.len() == 2
            && segments[0].bbox.x1 <= gutter_left
            && segments[1].bbox.x0 >= gutter_right
            && segments.iter().all(|segment| {
                let words = segment.text.split_whitespace().count();
                let width = segment.bbox.x1 - segment.bbox.x0;
                words >= 4 || width >= 120.0
            })
    })
}

fn table_node(rows: &[Line], column_starts: &[f32], tolerance: f32) -> DomNode {
    let column_count = column_starts.len();
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|row| {
            assign_segments(&segments_of(row), column_starts, tolerance)
                .unwrap_or_else(|| vec![String::new(); column_count])
        })
        .collect();
    let text = cells
        .iter()
        .map(|row| row.join(" | "))
        .collect::<Vec<_>>()
        .join("\n");
    let bbox = rows
        .iter()
        .map(|row| row.bbox)
        .reduce(Rect::union)
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
    let source_op_indices: Vec<usize> = rows
        .iter()
        .flat_map(|row| row.source_op_indices.iter().copied())
        .collect();
    DomNode {
        id: String::new(),
        kind: NodeKind::Table,
        bbox,
        text: Some(text),
        cells: Some(cells),
        style: rows.first().map(|row| TextStyle {
            font_name: row.font_name.clone(),
            font_size: row.font_size,
        }),
        source_op_indices,
    }
}

/// Detects tables: at least two consecutive lines, each with at least two
/// horizontally separated segments whose start X positions align into the
/// columns defined by the first row. Returns table nodes and unconsumed lines.
fn extract_tables(lines: Vec<Line>, gutter: Option<(f32, f32)>) -> (Vec<DomNode>, Vec<Line>) {
    let mut consumed = vec![false; lines.len()];
    let mut tables: Vec<DomNode> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let first_segments = segments_of(&lines[i]);
        if first_segments.len() < 2 {
            i += 1;
            continue;
        }
        let column_starts: Vec<f32> = first_segments.iter().map(|s| s.bbox.x0).collect();
        let tolerance = lines[i].font_size.max(8.0);

        let mut j = i + 1;
        while j < lines.len()
            && is_table_row(
                &lines[j],
                &lines[i],
                &lines[j - 1],
                &column_starts,
                tolerance,
            )
        {
            j += 1;
        }

        if j - i >= 2 && !is_column_text_rows(&lines[i..j], gutter) {
            tables.push(table_node(&lines[i..j], &column_starts, tolerance));
            for slot in &mut consumed[i..j] {
                *slot = true;
            }
            i = j;
        } else {
            i += 1;
        }
    }

    let remaining: Vec<Line> = lines
        .into_iter()
        .zip(consumed)
        .filter(|(_, used)| !used)
        .map(|(line, _)| line)
        .collect();
    (tables, remaining)
}

/// Splits a line at the column gutter so runs from different columns never
/// merge into one text line. Runs crossing the gutter form their own part.
fn split_line_by_gutter(line: Line, gutter: Option<(f32, f32)>) -> Vec<Line> {
    let Some(gutter) = gutter else {
        return vec![Line {
            zone: Zone::Spanning,
            ..line
        }];
    };
    let mut parts: Vec<Line> = Vec::new();
    let mut current_runs: Vec<TextRun> = Vec::new();
    let mut current_zone = Zone::Spanning;

    for run in line.runs {
        let zone = zone_for_bbox(run.bbox, Some(gutter));
        if !current_runs.is_empty() && zone != current_zone {
            parts.push(line_from_runs(
                std::mem::take(&mut current_runs),
                current_zone,
            ));
        }
        current_zone = zone;
        current_runs.push(run);
    }
    if !current_runs.is_empty() {
        parts.push(line_from_runs(current_runs, current_zone));
    }
    parts
}

/// Returns the list item text without its marker, or `None` when the line
/// does not start with a bullet (`•`) or dash/star bullet (`- `, `* `), a
/// number (`1. `, `2) `), or a single letter (`a) `, `A. `).
fn strip_list_marker(text: &str) -> Option<String> {
    let trimmed = text.trim_start();

    if let Some(rest) = trimmed.strip_prefix(['•', '·', '–']) {
        let rest = rest.trim_start();
        return (!rest.is_empty()).then(|| rest.to_string());
    }

    let mut chars = trimmed.chars();
    if let Some('-' | '*') = chars.next() {
        if chars.next().is_some_and(|c| c.is_whitespace()) {
            let rest = trimmed[1..].trim_start();
            return (!rest.is_empty()).then(|| rest.to_string());
        }
        return None;
    }

    let separator = trimmed.find(['.', ')'])?;
    let prefix = &trimmed[..separator];
    let after = &trimmed[separator + 1..];
    if !after.starts_with(|c: char| c.is_whitespace()) {
        return None;
    }
    let rest = after.trim_start();
    if rest.is_empty() {
        return None;
    }
    let is_numbered =
        !prefix.is_empty() && prefix.len() <= 3 && prefix.chars().all(|c| c.is_ascii_digit());
    let is_lettered = prefix.len() == 1
        && prefix
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic());
    (is_numbered || is_lettered).then(|| rest.to_string())
}

/// Appends a wrapped line to block text. A trailing word hyphen before a
/// lowercase continuation is removed and joined directly (`docu-` + `ment`
/// becomes `document`); other wrapped lines are joined with a newline.
fn append_wrapped_line(text: &mut String, next_line: &str) {
    let next_line = next_line.trim();
    if next_line.is_empty() {
        return;
    }
    let before_hyphen = text.chars().rev().nth(1);
    let hyphenated = text.ends_with('-')
        && before_hyphen.is_some_and(|c| c.is_alphanumeric() || c == '_')
        && next_line.chars().next().is_some_and(|c| c.is_lowercase());
    if hyphenated {
        text.pop();
        text.push_str(next_line);
    } else {
        text.push('\n');
        text.push_str(next_line);
    }
}

/// Reading-order phase for a node when a column gutter exists: full-width
/// headers first, then the left column, then any remaining full-width nodes,
/// then the right column, then full-width footers.
fn column_phase(
    node: &DomNode,
    gutter: (f32, f32),
    column_top_y1: Option<f32>,
    column_bottom_y0: Option<f32>,
) -> u8 {
    match zone_for_bbox(node.bbox, Some(gutter)) {
        Zone::Left => 1,
        Zone::Right => 3,
        Zone::Spanning => match (column_top_y1, column_bottom_y0) {
            (Some(top), Some(bottom)) => {
                if node.bbox.y0 >= top {
                    0
                } else if node.bbox.y1 <= bottom {
                    4
                } else {
                    2
                }
            }
            _ => 0,
        },
    }
}

fn order_nodes(nodes: &mut [DomNode], gutter: Option<(f32, f32)>) {
    let (column_top_y1, column_bottom_y0) = match gutter {
        Some(gutter) => {
            let mut top: Option<f32> = None;
            let mut bottom: Option<f32> = None;
            for node in nodes.iter() {
                if zone_for_bbox(node.bbox, Some(gutter)) != Zone::Spanning {
                    top = Some(top.map_or(node.bbox.y1, |t| t.max(node.bbox.y1)));
                    bottom = Some(bottom.map_or(node.bbox.y0, |b| b.min(node.bbox.y0)));
                }
            }
            (top, bottom)
        }
        None => (None, None),
    };

    nodes.sort_by(|a, b| {
        let phase_a = gutter.map_or(0, |g| column_phase(a, g, column_top_y1, column_bottom_y0));
        let phase_b = gutter.map_or(0, |g| column_phase(b, g, column_top_y1, column_bottom_y0));
        phase_a
            .cmp(&phase_b)
            .then_with(|| b.bbox.y1.total_cmp(&a.bbox.y1))
            .then_with(|| a.bbox.x0.total_cmp(&b.bbox.x0))
    });
}

/// Merges flow lines into heading, list-item, and paragraph blocks. Lines
/// only merge with an open block in the same column zone; a list-marker line
/// always starts a new `ListItem` block.
fn group_lines_into_blocks(lines: Vec<Line>) -> Vec<DomNode> {
    let mut finished: Vec<DomNode> = Vec::new();
    let mut open: Vec<Option<DomNode>> = vec![None, None, None];

    for line in lines {
        let (kind, text) = if line.font_size >= 16.0 {
            (NodeKind::Heading, line.text.clone())
        } else if let Some(stripped) = strip_list_marker(&line.text) {
            (NodeKind::ListItem, stripped)
        } else {
            (NodeKind::Paragraph, line.text.clone())
        };

        let zone_idx = line.zone.index();
        let can_merge = kind != NodeKind::ListItem
            && open[zone_idx].as_ref().is_some_and(|block| {
                let gap = block.bbox.y0 - line.bbox.y1;
                let same_kind_or_list_cont = block.kind == kind
                    || (block.kind == NodeKind::ListItem
                        && kind == NodeKind::Paragraph
                        && line.bbox.x0 >= block.bbox.x0 - 4.0);
                let x_overlaps = line.bbox.x0 < block.bbox.x1 + line.font_size * 2.0
                    && block.bbox.x0 < line.bbox.x1 + line.font_size * 2.0;
                same_kind_or_list_cont
                    && x_overlaps
                    && block
                        .style
                        .as_ref()
                        .is_some_and(|s| (s.font_size - line.font_size).abs() <= 1.5)
                    && gap <= line.font_size * 1.8
                    && gap >= -line.font_size
            });

        if can_merge {
            if let Some(block) = open[zone_idx].as_mut() {
                if let Some(block_text) = block.text.as_mut() {
                    append_wrapped_line(block_text, &text);
                }
                block.bbox = block.bbox.union(line.bbox);
                block
                    .source_op_indices
                    .extend(line.source_op_indices.iter().copied());
            }
        } else {
            if let Some(previous) = open[zone_idx].take() {
                finished.push(previous);
            }
            open[zone_idx] = Some(DomNode {
                id: String::new(),
                kind,
                bbox: line.bbox,
                text: Some(text),
                cells: None,
                style: Some(TextStyle {
                    font_name: line.font_name.clone(),
                    font_size: line.font_size,
                }),
                source_op_indices: line.source_op_indices.clone(),
            });
        }
    }

    for block in open.into_iter().flatten() {
        finished.push(block);
    }
    finished
}

/// Clamps every node into the page, merges heavily overlapping text blocks of
/// the same kind, then trims vertically overlapping neighbours so adjacent
/// boxes never bleed into each other.
fn resolve_overlapping_nodes(nodes: Vec<DomNode>, media_box: Rect) -> Vec<DomNode> {
    let clamped: Vec<DomNode> = nodes
        .into_iter()
        .map(|mut node| {
            node.bbox = clamp_to_media_box(node.bbox, media_box);
            node
        })
        .collect();
    let mut resolved = merge_overlapping_text_blocks(clamped);
    trim_vertical_overlaps(&mut resolved);
    resolved
}

fn clamp_to_media_box(bbox: Rect, media_box: Rect) -> Rect {
    // Normalizing first keeps `clamp` panic-free for inverted media boxes.
    let media_box = Rect::new(media_box.x0, media_box.y0, media_box.x1, media_box.y1);
    Rect::new(
        bbox.x0.clamp(media_box.x0, media_box.x1),
        bbox.y0.clamp(media_box.y0, media_box.y1),
        bbox.x1.clamp(media_box.x0, media_box.x1),
        bbox.y1.clamp(media_box.y0, media_box.y1),
    )
}

fn is_text_block(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Heading | NodeKind::Paragraph)
}

fn area(bbox: Rect) -> f32 {
    (bbox.x1 - bbox.x0).max(0.0) * (bbox.y1 - bbox.y0).max(0.0)
}

fn intersection_area(a: Rect, b: Rect) -> f32 {
    let width = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let height = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    width * height
}

/// True when `a` comes before `b` in reading order: higher on the page first,
/// then further left.
fn reading_before(a: Rect, b: Rect) -> bool {
    b.y1
        .total_cmp(&a.y1)
        .then_with(|| a.x0.total_cmp(&b.x0))
        .is_lt()
}

fn merge_overlapping_text_blocks(nodes: Vec<DomNode>) -> Vec<DomNode> {
    let mut merged: Vec<DomNode> = Vec::with_capacity(nodes.len());
    for node in nodes {
        let target = if is_text_block(node.kind) {
            merged.iter_mut().find(|candidate| {
                candidate.kind == node.kind
                    && intersection_area(candidate.bbox, node.bbox)
                        > area(candidate.bbox).min(area(node.bbox)) * MERGE_OVERLAP_RATIO
            })
        } else {
            None
        };
        match target {
            Some(target) => merge_text_block(target, node),
            None => merged.push(node),
        }
    }
    merged
}

/// Folds `other` into `target`, keeping the target's id and style.
fn merge_text_block(target: &mut DomNode, other: DomNode) {
    let target_text = target.text.take().unwrap_or_default();
    let other_text = other.text.unwrap_or_default();
    let (first, second) = if reading_before(other.bbox, target.bbox) {
        (other_text, target_text)
    } else {
        (target_text, other_text)
    };
    let text = [first, second]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    target.text = Some(text);
    target.bbox = target.bbox.union(other.bbox);
    target.source_op_indices.extend(other.source_op_indices);
}

/// True when the two boxes share more than `TRIM_HORIZONTAL_OVERLAP_RATIO` of
/// the narrower box's width.
fn shares_horizontal_span(a: Rect, b: Rect) -> bool {
    let overlap = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let narrower = (a.x1 - a.x0).min(b.x1 - b.x0);
    narrower > 0.0 && overlap > narrower * TRIM_HORIZONTAL_OVERLAP_RATIO
}

/// Splits vertically overlapping neighbours at the midpoint of the overlap so
/// the higher box ends above the lower box, leaving a `TRIM_INSET` gap.
fn trim_vertical_overlaps(nodes: &mut [DomNode]) {
    for i in 0..nodes.len() {
        for j in (i + 1)..nodes.len() {
            let (upper, lower) = if nodes[i].bbox.y0 >= nodes[j].bbox.y0 {
                (i, j)
            } else {
                (j, i)
            };
            let (upper_bbox, lower_bbox) = (nodes[upper].bbox, nodes[lower].bbox);
            if upper_bbox.y0 >= lower_bbox.y1 || !shares_horizontal_span(upper_bbox, lower_bbox) {
                continue;
            }
            let mid = (upper_bbox.y0 + lower_bbox.y1) / 2.0;
            let upper_y0 = mid + TRIM_INSET;
            let lower_y1 = mid - TRIM_INSET;
            let keeps_height = upper_bbox.y1 - upper_y0 >= MIN_TRIMMED_HEIGHT
                && lower_y1 - lower_bbox.y0 >= MIN_TRIMMED_HEIGHT;
            if keeps_height {
                nodes[upper].bbox.y0 = upper_y0;
                nodes[lower].bbox.y1 = lower_y1;
            }
        }
    }
}

fn markdown_row(cells: &[String], column_count: usize) -> String {
    let escaped: Vec<String> = (0..column_count)
        .map(|idx| {
            cells
                .get(idx)
                .map(|cell| cell.replace('|', "\\|").replace('\n', " "))
                .unwrap_or_default()
        })
        .collect();
    format!("| {} |\n", escaped.join(" | "))
}

impl PageDom {
    /// Renders a compact, LLM-friendly Markdown representation annotated with node IDs.
    pub fn to_annotated_markdown(&self) -> String {
        let mut out = format!("# Page {}\n\n", self.page_number);
        for node in &self.nodes {
            match node.kind {
                NodeKind::Heading => {
                    let text = node.text.as_deref().unwrap_or("");
                    out.push_str(&format!("<!-- {} -->\n## {}\n\n", node.id, text));
                }
                NodeKind::Paragraph => {
                    let text = node.text.as_deref().unwrap_or("");
                    out.push_str(&format!("<!-- {} -->\n{}\n\n", node.id, text));
                }
                NodeKind::ListItem => {
                    let text = node.text.as_deref().unwrap_or("").replace('\n', " ");
                    out.push_str(&format!("<!-- {} -->\n- {}\n\n", node.id, text));
                }
                NodeKind::Table => {
                    out.push_str(&format!("<!-- {} -->\n", node.id));
                    let cells = node.cells.as_ref().filter(|cells| !cells.is_empty());
                    match cells {
                        Some(rows) => {
                            let column_count = rows.iter().map(|row| row.len()).max().unwrap_or(0);
                            if column_count == 0 {
                                let text = node.text.as_deref().unwrap_or("");
                                out.push_str(text);
                            } else {
                                out.push_str(&markdown_row(&rows[0], column_count));
                                let separator = vec!["---".to_string(); column_count];
                                out.push_str(&markdown_row(&separator, column_count));
                                for row in &rows[1..] {
                                    out.push_str(&markdown_row(row, column_count));
                                }
                            }
                        }
                        None => {
                            let text = node.text.as_deref().unwrap_or("");
                            out.push_str(text);
                        }
                    }
                    out.push('\n');
                }
                NodeKind::TableCell => {
                    let text = node.text.as_deref().unwrap_or("").replace('\n', " ");
                    out.push_str(&format!("<!-- {} -->\n{}\n\n", node.id, text));
                }
                NodeKind::Graphic => {
                    out.push_str(&format!(
                        "<!-- {} -->\n[Graphic bbox=({:.1}, {:.1}, {:.1}, {:.1})]\n\n",
                        node.id, node.bbox.x0, node.bbox.y0, node.bbox.x1, node.bbox.y1
                    ));
                }
                NodeKind::Image => {
                    out.push_str(&format!(
                        "<!-- {} -->\n[Image bbox=({:.1}, {:.1}, {:.1}, {:.1})]\n\n",
                        node.id, node.bbox.x0, node.bbox.y0, node.bbox.x1, node.bbox.y1
                    ));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_run(text: &str, font_size: f32, bbox: Rect, op_index: usize) -> PdeElement {
        PdeElement::TextRun(TextRun {
            text: text.into(),
            font_name: "F2".into(),
            font_size,
            bbox,
            op_index,
            in_form: false,
        })
    }

    fn page(elements: Vec<PdeElement>) -> PdePageContent {
        PdePageContent {
            page_number: 1,
            media_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            crop_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            rotation: 0,
            elements,
        }
    }

    #[test]
    fn groups_runs_into_heading_and_paragraph() {
        let pde = PdePageContent {
            page_number: 1,
            media_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            crop_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            rotation: 0,
            elements: vec![
                PdeElement::TextRun(TextRun {
                    text: "Title".into(),
                    font_name: "F1".into(),
                    font_size: 20.0,
                    bbox: Rect::new(72.0, 700.0, 140.0, 720.0),
                    op_index: 0,
                    in_form: false,
                }),
                PdeElement::TextRun(TextRun {
                    text: "First line".into(),
                    font_name: "F2".into(),
                    font_size: 12.0,
                    bbox: Rect::new(72.0, 660.0, 150.0, 672.0),
                    op_index: 1,
                    in_form: false,
                }),
                PdeElement::TextRun(TextRun {
                    text: "Second line".into(),
                    font_name: "F2".into(),
                    font_size: 12.0,
                    bbox: Rect::new(72.0, 646.0, 160.0, 658.0),
                    op_index: 2,
                    in_form: false,
                }),
            ],
        };

        let dom = dissect_page(&pde);
        assert_eq!(dom.nodes.len(), 2);
        assert_eq!(dom.nodes[0].id, "p1/h0");
        assert_eq!(dom.nodes[0].kind, NodeKind::Heading);
        assert_eq!(dom.nodes[1].id, "p1/p1");
        assert_eq!(
            dom.nodes[1].text.as_deref(),
            Some("First line\nSecond line")
        );

        let index = PageSpatialIndex::build(&dom);
        let hits = index.query_rect(Rect::new(70.0, 695.0, 100.0, 725.0));
        assert_eq!(hits, vec![0]);
    }

    #[test]
    fn detects_list_items_and_strips_markers() {
        let lines = [
            ("• First item", 0),
            ("- Second item", 1),
            ("1. Third item", 2),
            ("2) Fourth item", 3),
            ("* Fifth item", 4),
            ("a) Sixth item", 5),
        ];
        let elements: Vec<PdeElement> = lines
            .iter()
            .enumerate()
            .map(|(idx, (text, _))| {
                let y = 700.0 - idx as f32 * 14.0;
                text_run(text, 12.0, Rect::new(72.0, y, 220.0, y + 12.0), idx)
            })
            .collect();

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 6);
        let expected = [
            "First item",
            "Second item",
            "Third item",
            "Fourth item",
            "Fifth item",
            "Sixth item",
        ];
        for (idx, node) in dom.nodes.iter().enumerate() {
            assert_eq!(node.kind, NodeKind::ListItem, "node {idx}");
            assert_eq!(node.id, format!("p1/li{idx}"));
            assert_eq!(node.text.as_deref(), Some(expected[idx]));
            assert_eq!(node.cells, None);
        }

        let markdown = dom.to_annotated_markdown();
        assert!(markdown.contains("- First item"), "{markdown}");
        assert!(markdown.contains("- Sixth item"), "{markdown}");
        assert!(!markdown.contains('•'), "{markdown}");
    }

    #[test]
    fn detects_aligned_table_and_renders_markdown() {
        let rows: [[&str; 3]; 3] = [
            ["Name", "Age", "City"],
            ["Alice", "30", "Paris"],
            ["Bob", "25", "Rome"],
        ];
        let starts = [72.0, 200.0, 340.0];
        let widths = [48.0, 40.0, 50.0];
        let mut elements = Vec::new();
        for (r, row) in rows.iter().enumerate() {
            let y = 700.0 - r as f32 * 18.0;
            for (c, cell) in row.iter().enumerate() {
                elements.push(text_run(
                    cell,
                    12.0,
                    Rect::new(starts[c], y, starts[c] + widths[c], y + 12.0),
                    r * 3 + c,
                ));
            }
        }

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 1, "{dom:?}");
        let table = &dom.nodes[0];
        assert_eq!(table.kind, NodeKind::Table);
        assert_eq!(table.id, "p1/tbl0");
        assert_eq!(
            table.cells,
            Some(vec![
                vec!["Name".to_string(), "Age".to_string(), "City".to_string()],
                vec!["Alice".to_string(), "30".to_string(), "Paris".to_string()],
                vec!["Bob".to_string(), "25".to_string(), "Rome".to_string()],
            ])
        );
        assert_eq!(
            table.text.as_deref(),
            Some("Name | Age | City\nAlice | 30 | Paris\nBob | 25 | Rome")
        );

        let markdown = dom.to_annotated_markdown();
        assert!(markdown.contains("| Name | Age | City |"), "{markdown}");
        assert!(markdown.contains("| --- | --- | --- |"), "{markdown}");
        assert!(markdown.contains("| Alice | 30 | Paris |"), "{markdown}");
        assert!(markdown.contains("| Bob | 25 | Rome |"), "{markdown}");
    }

    #[test]
    fn orders_two_columns_left_before_right_with_header_and_footer() {
        // Elements are deliberately interleaved: input order must not matter.
        let elements = vec![
            text_run(
                "Right column first line here",
                12.0,
                Rect::new(320.0, 700.0, 540.0, 712.0),
                0,
            ),
            text_run(
                "Left column first line here",
                12.0,
                Rect::new(72.0, 700.0, 280.0, 712.0),
                1,
            ),
            text_run("Page header", 16.0, Rect::new(72.0, 740.0, 540.0, 756.0), 2),
            text_run(
                "Right column second line here",
                12.0,
                Rect::new(320.0, 686.0, 540.0, 698.0),
                3,
            ),
            text_run(
                "Left column second line here",
                12.0,
                Rect::new(72.0, 686.0, 275.0, 698.0),
                4,
            ),
            text_run("Page footer", 12.0, Rect::new(72.0, 40.0, 540.0, 52.0), 5),
            text_run(
                "Right column third line here",
                12.0,
                Rect::new(320.0, 672.0, 540.0, 684.0),
                6,
            ),
            text_run(
                "Left column third line here",
                12.0,
                Rect::new(72.0, 672.0, 280.0, 684.0),
                7,
            ),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 4, "{dom:?}");
        // Header (full width) first, then the whole left column, then the
        // whole right column, then the footer (full width).
        assert_eq!(dom.nodes[0].kind, NodeKind::Heading);
        assert_eq!(dom.nodes[0].text.as_deref(), Some("Page header"));
        assert_eq!(dom.nodes[1].kind, NodeKind::Paragraph);
        assert_eq!(
            dom.nodes[1].text.as_deref(),
            Some(
                "Left column first line here\nLeft column second line here\nLeft column third line here"
            )
        );
        assert_eq!(dom.nodes[2].kind, NodeKind::Paragraph);
        assert_eq!(
            dom.nodes[2].text.as_deref(),
            Some(
                "Right column first line here\nRight column second line here\nRight column third line here"
            )
        );
        assert_eq!(dom.nodes[3].kind, NodeKind::Paragraph);
        assert_eq!(dom.nodes[3].text.as_deref(), Some("Page footer"));
        for node in &dom.nodes {
            assert_eq!(node.cells, None);
        }
    }

    #[test]
    fn joins_hyphenated_wrapped_lines_without_space_or_newline() {
        let elements = vec![
            text_run(
                "Read the docu-",
                12.0,
                Rect::new(72.0, 700.0, 220.0, 712.0),
                0,
            ),
            text_run(
                "ment carefully today",
                12.0,
                Rect::new(72.0, 686.0, 240.0, 698.0),
                1,
            ),
            text_run("A state-", 12.0, Rect::new(72.0, 650.0, 180.0, 662.0), 2),
            text_run(
                "Capital city",
                12.0,
                Rect::new(72.0, 636.0, 200.0, 648.0),
                3,
            ),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 2, "{dom:?}");
        // Lowercase continuation: hyphen stripped, joined directly.
        assert_eq!(
            dom.nodes[0].text.as_deref(),
            Some("Read the document carefully today")
        );
        // Uppercase continuation: hyphen and newline kept.
        assert_eq!(dom.nodes[1].text.as_deref(), Some("A state-\nCapital city"));
    }

    #[test]
    fn fragmented_word_runs_in_one_paragraph_stay_single_box() {
        // Reproduces real PDFs where a single 5-line paragraph is emitted as
        // many word-level TextRuns with small inter-word gaps across the page
        // center, a leading superscript, and 1.5x line spacing.
        let mut elements = Vec::new();
        let mut op = 0usize;
        let ys = [700.0f32, 682.0, 664.0, 646.0, 628.0];
        for (line_idx, &y) in ys.iter().enumerate() {
            if line_idx == 2 {
                // Leading smaller superscript should not break paragraph merging.
                elements.push(text_run("1", 8.0, Rect::new(72.0, y + 3.0, 78.0, y + 11.0), op));
                op += 1;
            }
            let words = [
                ("This", 80.0, 110.0),
                ("paragraph", 116.0, 180.0),
                ("contains", 186.0, 240.0),
                ("multiple", 246.0, 298.0),
                ("fragmented", 312.0, 385.0),
                ("word", 392.0, 425.0),
                ("runs", 432.0, 465.0),
                ("across", 472.0, 520.0),
            ];
            for (word, x0, x1) in words {
                elements.push(text_run(word, 12.0, Rect::new(x0, y, x1, y + 12.0), op));
                op += 1;
            }
        }

        let dom = dissect_page(&page(elements));
        assert_eq!(
            dom.nodes.len(),
            1,
            "single 5-line paragraph must not shatter into multiple boxes: {dom:?}"
        );
        assert_eq!(dom.nodes[0].kind, NodeKind::Paragraph);
    }

    #[test]
    fn merges_deeply_overlapping_paragraph_boxes_into_one() {
        // The second line sits deep inside the first one's vertical span, so
        // block grouping keeps them apart but their boxes nearly coincide.
        let elements = vec![
            text_run(
                "Second block",
                12.0,
                Rect::new(72.0, 700.0, 280.0, 712.0),
                0,
            ),
            text_run(
                "First block",
                12.0,
                Rect::new(72.0, 694.0, 280.0, 716.0),
                1,
            ),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 1, "{dom:?}");
        let node = &dom.nodes[0];
        assert_eq!(node.kind, NodeKind::Paragraph);
        assert_eq!(node.text.as_deref(), Some("First block\nSecond block"));
        assert_eq!(node.bbox, Rect::new(72.0, 694.0, 280.0, 716.0));
        assert_eq!(node.source_op_indices, vec![0, 1]);
    }

    #[test]
    fn trims_vertical_overlap_between_heading_and_paragraph() {
        let elements = vec![
            text_run(
                "Section heading",
                18.0,
                Rect::new(72.0, 690.0, 300.0, 712.0),
                0,
            ),
            text_run(
                "Body first line",
                12.0,
                Rect::new(72.0, 680.0, 300.0, 694.0),
                1,
            ),
            text_run(
                "Body second line",
                12.0,
                Rect::new(72.0, 666.0, 300.0, 678.0),
                2,
            ),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 2, "{dom:?}");
        let heading = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Heading)
            .expect("heading node");
        let paragraph = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Paragraph)
            .expect("paragraph node");
        assert!(
            heading.bbox.y0 >= paragraph.bbox.y1,
            "heading {:?} still bleeds into paragraph {:?}",
            heading.bbox,
            paragraph.bbox
        );
    }

    #[test]
    fn wrapped_list_item_continuation_stays_in_same_list_item() {
        let elements = vec![
            text_run(
                "• First line of a long bullet item",
                12.0,
                Rect::new(72.0, 700.0, 340.0, 712.0),
                0,
            ),
            text_run(
                "wrapped onto the second line cleanly",
                12.0,
                Rect::new(84.0, 684.0, 320.0, 696.0),
                1,
            ),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 1, "{dom:?}");
        assert_eq!(dom.nodes[0].kind, NodeKind::ListItem);
        assert_eq!(
            dom.nodes[0].text.as_deref(),
            Some("First line of a long bullet item\nwrapped onto the second line cleanly")
        );
    }
}
