//! Dissection of raw PDE elements into an addressable Semantic DOM.
//!
//! The pipeline is:
//! 1. [rules](rules) classify painted paths into axis-aligned rules, which act
//!    as hard barriers for text grouping.
//! 2. [tables] turns ruled grids into `Table` nodes (with `TableCell` children)
//!    and detects whitespace-aligned tables that tolerate wrapped cells.
//! 3. [lines] groups the leftover runs into baseline-aligned lines, whose
//!    segments are computed once and reused for gutter detection and splitting.
//! 4. Remaining lines become heading/paragraph/list blocks.
//! 5. [graphics] aggregates leftover paths into a bounded number of `Graphic`
//!    nodes.
//! 6. Boxes are clamped, de-overlapped, ordered in reading order and addressed.

mod graphics;
mod lines;
mod rules;
mod tables;

use aclonebat_pde::{PathElement, PdeElement, PdePageContent, Rect, TextRun};
use rstar::{AABB, RTree, RTreeObject};
use serde::{Deserialize, Serialize};

use crate::graphics::{graphic_nodes, is_page_background};
use crate::lines::{
    Line, Segment, Zone, detect_gutter, group_runs_into_lines, sort_reading_order,
    split_line_at_rules, split_line_by_gutter, zone_for_bbox,
};
use crate::rules::{Rules, path_is_rule};
use crate::tables::{extract_ruled_tables, extract_whitespace_tables};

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
    /// Content-stream operators behind this node. Empty for content drawn
    /// inside Form XObjects: it is visible but read-only through page ops.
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

/// A top-level node plus the children that must stay directly behind it in
/// reading order (table cells follow their table).
#[derive(Debug)]
pub(crate) struct NodeGroup {
    pub node: DomNode,
    pub children: Vec<DomNode>,
}

impl NodeGroup {
    fn leaf(node: DomNode) -> Self {
        Self {
            node,
            children: Vec::new(),
        }
    }

    /// The node followed by its children.
    fn into_nodes(self) -> impl Iterator<Item = DomNode> {
        std::iter::once(self.node).chain(self.children)
    }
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

/// Minimal union-find over dense indices.
pub(crate) struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    pub fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    pub fn find(&mut self, mut idx: usize) -> usize {
        while self.parent[idx] != idx {
            self.parent[idx] = self.parent[self.parent[idx]];
            idx = self.parent[idx];
        }
        idx
    }

    pub fn union(&mut self, a: usize, b: usize) {
        let (root_a, root_b) = (self.find(a), self.find(b));
        if root_a != root_b {
            self.parent[root_a.max(root_b)] = root_a.min(root_b);
        }
    }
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
/// Lines at or above this font size (pt) become headings.
const HEADING_MIN_FONT_SIZE: f32 = 16.0;
/// How far a wrapped list-item line may be indented from its first line (pt).
const LIST_CONTINUATION_INDENT: f32 = 4.0;

/// Dissects raw PDE elements into an addressable Semantic DOM (`PageDom`).
///
/// Ruled-table grids become `Table` nodes followed by their `TableCell`
/// children, whitespace-aligned tables are detected from line segments, and
/// the remaining lines are merged into heading/paragraph/list blocks
/// (joining hyphenated words). Axis-aligned rules from paths are hard
/// barriers: text never crosses a rule into another block. Leftover paths
/// aggregate into a bounded set of `Graphic` nodes; full-page background
/// fills are dropped.
///
/// Boxes are then clamped into the media box, deeply overlapping text blocks
/// are merged, vertically overlapping flow boxes are trimmed apart, and nodes
/// are ordered in reading order. When the page cleanly splits into two
/// columns at a whitespace gutter, left-column nodes precede right-column
/// nodes; full-width headers/footers keep their natural top/bottom position.
/// Paths never enlarge a text box, and form-derived nodes carry no op indices
/// because they are read-only through the page's content stream.
pub fn dissect_page(pde: &PdePageContent) -> PageDom {
    let mut runs: Vec<&TextRun> = Vec::new();
    let mut paths: Vec<&PathElement> = Vec::new();
    let mut images: Vec<NodeGroup> = Vec::new();

    for element in &pde.elements {
        match element {
            PdeElement::TextRun(run) => runs.push(run),
            PdeElement::Path(path) => paths.push(path),
            PdeElement::Image(image) => images.push(NodeGroup::leaf(DomNode {
                id: String::new(),
                kind: NodeKind::Image,
                bbox: image.bbox,
                text: None,
                cells: None,
                style: None,
                source_op_indices: editable_op(image.in_form, image.op_index),
            })),
        }
    }

    sort_reading_order(&mut runs);
    let rules = Rules::detect(&paths);
    let view_box = view_box_of(pde);

    // Ruled-table grids own their runs; everything else stays in the flow.
    let ruled = extract_ruled_tables(&rules, runs, &paths);
    let mut groups = ruled.groups;

    // Line segments are built once and reused by the gutter sweep, the
    // whitespace-table pass, and the per-line splitting below.
    let lines = group_runs_into_lines(&ruled.leftover_runs, &rules);
    let segments: Vec<&Segment> = lines.iter().flat_map(|line| line.segments.iter()).collect();
    let gutter = detect_gutter(&segments, pde.media_box);

    let (table_groups, flow_lines) = extract_whitespace_tables(lines, gutter);
    groups.extend(table_groups);

    let flow: Vec<Line> = flow_lines
        .into_iter()
        .flat_map(|line| split_line_at_rules(line, &rules))
        .flat_map(|line| split_line_by_gutter(line, gutter, &rules))
        .collect();
    groups.extend(group_lines_into_blocks(flow, &rules));
    groups.extend(images);
    groups.extend(graphic_groups(&paths, &ruled.consumed_paths, view_box));

    let mut groups = clamp_groups(groups, pde.media_box);
    groups = merge_overlapping_text_blocks(groups);
    trim_vertical_overlaps(&mut groups);
    order_groups(&mut groups, gutter);
    assign_ids(&mut groups, pde.page_number);

    PageDom {
        page_number: pde.page_number,
        media_box: pde.media_box,
        view_box,
        rotation: pde.rotation,
        nodes: groups.into_iter().flat_map(NodeGroup::into_nodes).collect(),
    }
}

/// Visible page region: the CropBox clamped to the MediaBox, falling back to
/// the MediaBox when the CropBox is degenerate.
fn view_box_of(pde: &PdePageContent) -> Rect {
    let view = clamp_to_media_box(pde.crop_box, pde.media_box);
    if area(view) > 0.0 {
        view
    } else {
        pde.media_box
    }
}

/// Op indices an edit may target. Paint inside a Form XObject is addressed by
/// the page-level `Do`, so it is read-only and contributes nothing.
fn editable_op(in_form: bool, op_index: usize) -> Vec<usize> {
    if in_form { Vec::new() } else { vec![op_index] }
}

/// Aggregates every path that is neither a rule nor a border of a detected
/// table into `Graphic` nodes, dropping full-page background fills.
fn graphic_groups(paths: &[&PathElement], consumed: &[bool], view_box: Rect) -> Vec<NodeGroup> {
    let candidates: Vec<&PathElement> = paths
        .iter()
        .zip(consumed)
        .filter(|(_, consumed)| !**consumed)
        .map(|(path, _)| *path)
        .filter(|path| !path_is_rule(path) && !is_page_background(path, view_box))
        .collect();
    graphic_nodes(&candidates, view_box)
        .into_iter()
        .map(NodeGroup::leaf)
        .collect()
}

fn clamp_groups(mut groups: Vec<NodeGroup>, media_box: Rect) -> Vec<NodeGroup> {
    for group in &mut groups {
        group.node.bbox = clamp_to_media_box(group.node.bbox, media_box);
        for child in &mut group.children {
            child.bbox = clamp_to_media_box(child.bbox, media_box);
        }
    }
    groups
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

pub(crate) fn area(bbox: Rect) -> f32 {
    (bbox.x1 - bbox.x0).max(0.0) * (bbox.y1 - bbox.y0).max(0.0)
}

pub(crate) fn intersection_area(a: Rect, b: Rect) -> f32 {
    let width = (a.x1.min(b.x1) - a.x0.max(b.x0)).max(0.0);
    let height = (a.y1.min(b.y1) - a.y0.max(b.y0)).max(0.0);
    width * height
}

/// True when `a` comes before `b` in reading order: higher on the page first,
/// then further left.
fn reading_before(a: Rect, b: Rect) -> bool {
    b.y1.total_cmp(&a.y1)
        .then_with(|| a.x0.total_cmp(&b.x0))
        .is_lt()
}

fn is_text_block(kind: NodeKind) -> bool {
    matches!(kind, NodeKind::Heading | NodeKind::Paragraph)
}

/// Kinds whose boxes are flow content and may be trimmed against each other.
fn is_trimmable(kind: NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Heading | NodeKind::Paragraph | NodeKind::ListItem
    )
}

fn envelope(bbox: Rect) -> AABB<[f32; 2]> {
    AABB::from_corners([bbox.x0, bbox.y0], [bbox.x1, bbox.y1])
}

/// Merges same-kind text blocks that cover a large part of each other.
///
/// Overlaps are found through an `rstar` tree and closed transitively, so a
/// chain of overlapping boxes collapses into one block; members are folded in
/// DOM order, which keeps op indices and ids deterministic.
fn merge_overlapping_text_blocks(groups: Vec<NodeGroup>) -> Vec<NodeGroup> {
    let text_slots: Vec<usize> = groups
        .iter()
        .enumerate()
        .filter(|(_, group)| is_text_block(group.node.kind) && group.children.is_empty())
        .map(|(index, _)| index)
        .collect();
    if text_slots.len() < 2 {
        return groups;
    }

    let tree = RTree::bulk_load(
        text_slots
            .iter()
            .enumerate()
            .map(|(slot, &index)| SpatialNode {
                node_index: slot,
                bbox: groups[index].node.bbox,
            })
            .collect(),
    );
    let mut union = UnionFind::new(text_slots.len());
    for (slot, &index) in text_slots.iter().enumerate() {
        let node = &groups[index].node;
        for other in tree.locate_in_envelope_intersecting(&envelope(node.bbox)) {
            if other.node_index <= slot {
                continue;
            }
            let candidate = &groups[text_slots[other.node_index]].node;
            let shared = intersection_area(candidate.bbox, node.bbox);
            let smaller = area(candidate.bbox).min(area(node.bbox));
            if candidate.kind == node.kind && shared > smaller * MERGE_OVERLAP_RATIO {
                union.union(slot, other.node_index);
            }
        }
    }

    let mut slot_of_group: Vec<Option<usize>> = vec![None; groups.len()];
    for (slot, &index) in text_slots.iter().enumerate() {
        slot_of_group[index] = Some(slot);
    }
    let roots: Vec<usize> = (0..text_slots.len()).map(|slot| union.find(slot)).collect();

    let mut merged: Vec<NodeGroup> = Vec::with_capacity(groups.len());
    let mut target_of_root: Vec<usize> = vec![usize::MAX; text_slots.len()];
    for (index, group) in groups.into_iter().enumerate() {
        let Some(slot) = slot_of_group[index] else {
            merged.push(group);
            continue;
        };
        let root = roots[slot];
        let target = target_of_root[root];
        if target == usize::MAX {
            target_of_root[root] = merged.len();
            merged.push(group);
        } else {
            merge_text_block(&mut merged[target].node, group.node);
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

/// Splits vertically overlapping flow neighbours at the midpoint of the
/// overlap so the higher box ends above the lower box, leaving a
/// `TRIM_INSET` gap. Candidate pairs come from an `rstar` tree built over the
/// untrimmed boxes, which is a superset of the pairs that still overlap after
/// trimming.
fn trim_vertical_overlaps(groups: &mut [NodeGroup]) {
    let tree = RTree::bulk_load(
        groups
            .iter()
            .enumerate()
            .filter(|(_, group)| is_trimmable(group.node.kind))
            .map(|(index, group)| SpatialNode {
                node_index: index,
                bbox: group.node.bbox,
            })
            .collect(),
    );

    for i in 0..groups.len() {
        if !is_trimmable(groups[i].node.kind) {
            continue;
        }
        let bbox = groups[i].node.bbox;
        let mut partners: Vec<usize> = tree
            .locate_in_envelope_intersecting(&envelope(bbox))
            .map(|item| item.node_index)
            .filter(|&j| j > i)
            .collect();
        partners.sort_unstable();

        for j in partners {
            let (upper, lower) = if groups[i].node.bbox.y0 >= groups[j].node.bbox.y0 {
                (i, j)
            } else {
                (j, i)
            };
            let (upper_bbox, lower_bbox) = (groups[upper].node.bbox, groups[lower].node.bbox);
            if upper_bbox.y0 >= lower_bbox.y1 || !shares_horizontal_span(upper_bbox, lower_bbox) {
                continue;
            }
            let mid = (upper_bbox.y0 + lower_bbox.y1) / 2.0;
            let upper_y0 = mid + TRIM_INSET;
            let lower_y1 = mid - TRIM_INSET;
            let keeps_height = upper_bbox.y1 - upper_y0 >= MIN_TRIMMED_HEIGHT
                && lower_y1 - lower_bbox.y0 >= MIN_TRIMMED_HEIGHT;
            if keeps_height {
                groups[upper].node.bbox.y0 = upper_y0;
                groups[lower].node.bbox.y1 = lower_y1;
            }
        }
    }
}

/// Vertical extent of every node that sits fully left or right of the gutter.
fn column_bounds(
    boxes: impl Iterator<Item = Rect>,
    gutter: (f32, f32),
) -> (Option<f32>, Option<f32>) {
    let mut top: Option<f32> = None;
    let mut bottom: Option<f32> = None;
    for bbox in boxes {
        if zone_for_bbox(bbox, Some(gutter)) != Zone::Spanning {
            top = Some(top.map_or(bbox.y1, |t| t.max(bbox.y1)));
            bottom = Some(bottom.map_or(bbox.y0, |b| b.min(bbox.y0)));
        }
    }
    (top, bottom)
}

/// Reading-order phase for a node when a column gutter exists: full-width
/// headers first, then the left column, then any remaining full-width nodes,
/// then the right column, then full-width footers.
fn column_phase(
    bbox: Rect,
    gutter: (f32, f32),
    column_top_y1: Option<f32>,
    column_bottom_y0: Option<f32>,
) -> u8 {
    match zone_for_bbox(bbox, Some(gutter)) {
        Zone::Left => 1,
        Zone::Right => 3,
        Zone::Spanning => match (column_top_y1, column_bottom_y0) {
            (Some(top), Some(bottom)) => {
                if bbox.y0 >= top {
                    0
                } else if bbox.y1 <= bottom {
                    4
                } else {
                    2
                }
            }
            _ => 0,
        },
    }
}

/// Orders whole node groups; children keep following their parent.
fn order_groups(groups: &mut [NodeGroup], gutter: Option<(f32, f32)>) {
    let (column_top_y1, column_bottom_y0) = match gutter {
        Some(gutter) => column_bounds(groups.iter().map(|group| group.node.bbox), gutter),
        None => (None, None),
    };

    groups.sort_by(|a, b| {
        let phase_a = gutter.map_or(0, |g| {
            column_phase(a.node.bbox, g, column_top_y1, column_bottom_y0)
        });
        let phase_b = gutter.map_or(0, |g| {
            column_phase(b.node.bbox, g, column_top_y1, column_bottom_y0)
        });
        phase_a
            .cmp(&phase_b)
            .then_with(|| b.node.bbox.y1.total_cmp(&a.node.bbox.y1))
            .then_with(|| a.node.bbox.x0.total_cmp(&b.node.bbox.x0))
    });
}

fn kind_prefix(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::Heading => "h",
        NodeKind::Paragraph => "p",
        NodeKind::ListItem => "li",
        NodeKind::Table => "tbl",
        NodeKind::TableCell => "cell",
        NodeKind::Image => "img",
        NodeKind::Graphic => "g",
    }
}

/// Addresses nodes in final reading order: `p{page}/{prefix}{index}`, with
/// table cells as `{table_id}/r{row}c{col}`.
fn assign_ids(groups: &mut [NodeGroup], page_number: u32) {
    for (index, group) in groups.iter_mut().enumerate() {
        let id = format!("p{page_number}/{}{index}", kind_prefix(group.node.kind));
        for child in &mut group.children {
            child.id = format!("{id}/{}", child.id);
        }
        group.node.id = id;
    }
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

/// An open block that following lines may still extend.
struct OpenBlock {
    node: DomNode,
    /// Bbox and font size of the block's last line: rules separate lines, so
    /// only the last line may be checked against them.
    last_line: Rect,
    last_font_size: f32,
}

/// Merges flow lines into heading, list-item, and paragraph blocks. Lines
/// only merge with an open block in the same column zone, never across an
/// axis-aligned rule, and a list-marker line always starts a `ListItem`.
fn group_lines_into_blocks(lines: Vec<Line>, rules: &Rules) -> Vec<NodeGroup> {
    let mut finished: Vec<NodeGroup> = Vec::new();
    let mut open: [Option<OpenBlock>; 3] = [None, None, None];

    for line in lines {
        let (kind, text) = if line.font_size >= HEADING_MIN_FONT_SIZE {
            (NodeKind::Heading, line.text.clone())
        } else if let Some(stripped) = strip_list_marker(&line.text) {
            (NodeKind::ListItem, stripped)
        } else {
            (NodeKind::Paragraph, line.text.clone())
        };

        let zone_idx = line.zone.index();
        let can_merge = kind != NodeKind::ListItem
            && open[zone_idx].as_ref().is_some_and(|block| {
                let gap = block.last_line.y0 - line.bbox.y1;
                let same_kind_or_list_cont = block.node.kind == kind
                    || (block.node.kind == NodeKind::ListItem
                        && kind == NodeKind::Paragraph
                        && line.bbox.x0 >= block.node.bbox.x0 - LIST_CONTINUATION_INDENT);
                let x_overlaps = line.bbox.x0 < block.node.bbox.x1 + line.font_size * 2.0
                    && block.node.bbox.x0 < line.bbox.x1 + line.font_size * 2.0;
                same_kind_or_list_cont
                    && x_overlaps
                    && block
                        .node
                        .style
                        .as_ref()
                        .is_some_and(|style| (style.font_size - line.font_size).abs() <= 1.5)
                    && gap <= line.font_size * 1.8
                    && gap >= -line.font_size
                    && !rules.separates_lines(
                        block.last_line,
                        block.last_font_size,
                        line.bbox,
                        line.font_size,
                    )
            });

        if can_merge {
            if let Some(block) = open[zone_idx].as_mut() {
                if let Some(block_text) = block.node.text.as_mut() {
                    append_wrapped_line(block_text, &text);
                }
                block.node.bbox = block.node.bbox.union(line.bbox);
                block
                    .node
                    .source_op_indices
                    .extend(line.source_op_indices.iter().copied());
                block.last_line = line.bbox;
                block.last_font_size = line.font_size;
            }
        } else {
            if let Some(previous) = open[zone_idx].take() {
                finished.push(NodeGroup::leaf(previous.node));
            }
            open[zone_idx] = Some(OpenBlock {
                node: DomNode {
                    id: String::new(),
                    kind,
                    bbox: line.bbox,
                    text: Some(text),
                    cells: None,
                    style: Some(TextStyle {
                        font_name: line.font_name.to_string(),
                        font_size: line.font_size,
                    }),
                    source_op_indices: line.source_op_indices.clone(),
                },
                last_line: line.bbox,
                last_font_size: line.font_size,
            });
        }
    }

    for block in open.into_iter().flatten() {
        finished.push(NodeGroup::leaf(block.node));
    }
    finished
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
    ///
    /// Table cells stay addressable as `{table_id}/r{row}c{col}` but are
    /// rendered once, as part of their table.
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
                NodeKind::TableCell => {}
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
    use aclonebat_pde::ImagePlacement;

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

    fn stroke_path(segments: Vec<[f32; 4]>, op_index: usize) -> PdeElement {
        let bbox = segments
            .iter()
            .map(|[x0, y0, x1, y1]| Rect::new(*x0, *y0, *x1, *y1))
            .reduce(Rect::union)
            .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0));
        PdeElement::Path(PathElement {
            bbox,
            first_op_index: op_index,
            op_index,
            stroked: true,
            filled: false,
            segments,
            in_form: false,
        })
    }

    fn fill_rect(bbox: Rect, op_index: usize) -> PdeElement {
        PdeElement::Path(PathElement {
            bbox,
            first_op_index: op_index,
            op_index,
            stroked: false,
            filled: true,
            segments: Vec::new(),
            in_form: false,
        })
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
        // The table node is followed by one addressable node per non-empty cell.
        assert_eq!(dom.nodes.len(), 10, "{dom:?}");
        let table = &dom.nodes[0];
        assert_eq!(table.kind, NodeKind::Table);
        assert_eq!(table.id, "p1/tbl0");
        assert_eq!(table.text, None);
        assert_eq!(
            table.cells,
            Some(vec![
                vec!["Name".to_string(), "Age".to_string(), "City".to_string()],
                vec!["Alice".to_string(), "30".to_string(), "Paris".to_string()],
                vec!["Bob".to_string(), "25".to_string(), "Rome".to_string()],
            ])
        );
        let cell_ids: Vec<&str> = dom.nodes[1..].iter().map(|node| node.id.as_str()).collect();
        assert_eq!(
            cell_ids,
            vec![
                "p1/tbl0/r0c0",
                "p1/tbl0/r0c1",
                "p1/tbl0/r0c2",
                "p1/tbl0/r1c0",
                "p1/tbl0/r1c1",
                "p1/tbl0/r1c2",
                "p1/tbl0/r2c0",
                "p1/tbl0/r2c1",
                "p1/tbl0/r2c2",
            ]
        );
        for node in &dom.nodes[1..] {
            assert_eq!(node.kind, NodeKind::TableCell);
        }
        // Cells + the table share the runs' op indices; nothing is duplicated.
        let mut table_ops = table.source_op_indices.clone();
        table_ops.sort_unstable();
        assert_eq!(table_ops, (0..9).collect::<Vec<usize>>());

        let markdown = dom.to_annotated_markdown();
        assert!(markdown.contains("| Name | Age | City |"), "{markdown}");
        assert!(markdown.contains("| --- | --- | --- |"), "{markdown}");
        assert!(markdown.contains("| Alice | 30 | Paris |"), "{markdown}");
        assert!(markdown.contains("| Bob | 25 | Rome |"), "{markdown}");
        // Cells render once, as part of the table.
        assert_eq!(markdown.matches("Alice").count(), 1, "{markdown}");
    }

    #[test]
    fn whitespace_table_absorbs_wrapped_cells() {
        let elements = vec![
            text_run("Name", 12.0, Rect::new(72.0, 700.0, 110.0, 712.0), 0),
            text_run(
                "Description",
                12.0,
                Rect::new(200.0, 700.0, 300.0, 712.0),
                1,
            ),
            text_run("Alice", 12.0, Rect::new(72.0, 680.0, 110.0, 692.0), 2),
            text_run(
                "Likes long walks",
                12.0,
                Rect::new(200.0, 680.0, 300.0, 692.0),
                3,
            ),
            text_run("and coffee", 12.0, Rect::new(200.0, 666.0, 280.0, 678.0), 4),
        ];

        let dom = dissect_page(&page(elements));
        let table = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Table)
            .unwrap_or_else(|| panic!("no table in {dom:?}"));
        assert_eq!(
            table.cells,
            Some(vec![
                vec!["Name".to_string(), "Description".to_string()],
                vec![
                    "Alice".to_string(),
                    "Likes long walks\nand coffee".to_string()
                ],
            ])
        );
        // The wrapped line joins its cell instead of becoming a new row.
        assert!(
            dom.nodes
                .iter()
                .all(|node| node.kind != NodeKind::Paragraph),
            "{dom:?}"
        );
    }

    #[test]
    fn paragraph_after_whitespace_table_is_not_absorbed() {
        let elements = vec![
            text_run("Name", 12.0, Rect::new(72.0, 700.0, 110.0, 712.0), 0),
            text_run("Role", 12.0, Rect::new(250.0, 700.0, 300.0, 712.0), 1),
            text_run("Alice", 12.0, Rect::new(72.0, 682.0, 110.0, 694.0), 2),
            text_run("Engineer", 12.0, Rect::new(250.0, 682.0, 320.0, 694.0), 3),
            text_run(
                "This paragraph follows the table closely",
                12.0,
                Rect::new(72.0, 660.0, 240.0, 672.0),
                4,
            ),
        ];

        let dom = dissect_page(&page(elements));
        let table = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Table)
            .unwrap_or_else(|| panic!("no table in {dom:?}"));
        assert_eq!(
            table.cells,
            Some(vec![
                vec!["Name".to_string(), "Role".to_string()],
                vec!["Alice".to_string(), "Engineer".to_string()],
            ])
        );
        let paragraph = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Paragraph)
            .unwrap_or_else(|| panic!("no paragraph in {dom:?}"));
        assert_eq!(
            paragraph.text.as_deref(),
            Some("This paragraph follows the table closely")
        );
    }

    #[test]
    fn ruled_grid_becomes_table_with_cell_children() {
        let grid = Rect::new(72.0, 660.0, 300.0, 700.0);
        let mut segments = Vec::new();
        for y in [660.0, 680.0, 700.0] {
            segments.push([grid.x0, y, grid.x1, y]);
        }
        for x in [72.0, 186.0, 300.0] {
            segments.push([x, grid.y0, x, grid.y1]);
        }
        let elements = vec![
            stroke_path(segments, 4),
            text_run("A", 12.0, Rect::new(80.0, 684.0, 170.0, 696.0), 0),
            text_run("B", 12.0, Rect::new(192.0, 684.0, 290.0, 696.0), 1),
            text_run("C", 12.0, Rect::new(80.0, 664.0, 170.0, 676.0), 2),
            text_run("D", 12.0, Rect::new(192.0, 664.0, 290.0, 676.0), 3),
        ];

        let dom = dissect_page(&page(elements));
        assert_eq!(dom.nodes.len(), 5, "{dom:?}");
        let table = &dom.nodes[0];
        assert_eq!(table.kind, NodeKind::Table);
        assert_eq!(table.id, "p1/tbl0");
        assert_eq!(table.text, None);
        assert_eq!(
            table.cells,
            Some(vec![
                vec!["A".to_string(), "B".to_string()],
                vec!["C".to_string(), "D".to_string()],
            ])
        );
        // Cell text ops plus the border path op.
        let mut ops = table.source_op_indices.clone();
        ops.sort_unstable();
        assert_eq!(ops, vec![0, 1, 2, 3, 4]);

        let cells: Vec<&DomNode> = dom.nodes[1..].iter().collect();
        assert_eq!(cells.len(), 4);
        let expected = ["r0c0", "r0c1", "r1c0", "r1c1"];
        for (node, id) in cells.iter().zip(expected) {
            assert_eq!(node.kind, NodeKind::TableCell);
            assert_eq!(node.id, format!("p1/tbl0/{id}"));
            // A ruled cell keeps its grid rectangle, text or not.
            assert!(
                node.bbox.x0 >= grid.x0 && node.bbox.x1 <= grid.x1,
                "{node:?}"
            );
        }
        // Borders are the table's, not a separate graphic.
        assert!(
            dom.nodes.iter().all(|node| node.kind != NodeKind::Graphic),
            "{dom:?}"
        );
    }

    #[test]
    fn vertical_rule_splits_side_by_side_text() {
        // Two runs on one baseline with a tall vertical rule between them
        // belong to different blocks even without a ruled grid.
        let elements = vec![
            stroke_path(vec![[300.0, 640.0, 300.0, 720.0]], 3),
            text_run(
                "Left column text here",
                12.0,
                Rect::new(72.0, 700.0, 280.0, 712.0),
                0,
            ),
            text_run(
                "Right column text here",
                12.0,
                Rect::new(320.0, 700.0, 540.0, 712.0),
                1,
            ),
        ];

        let dom = dissect_page(&page(elements));
        let paragraphs: Vec<&DomNode> = dom
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Paragraph)
            .collect();
        assert_eq!(paragraphs.len(), 2, "{dom:?}");
        assert_eq!(paragraphs[0].text.as_deref(), Some("Left column text here"));
        assert_eq!(
            paragraphs[1].text.as_deref(),
            Some("Right column text here")
        );
    }

    #[test]
    fn horizontal_rule_stops_paragraph_merging() {
        let elements = vec![
            text_run(
                "Above the rule",
                12.0,
                Rect::new(72.0, 700.0, 300.0, 712.0),
                0,
            ),
            stroke_path(vec![[72.0, 696.0, 300.0, 696.0]], 2),
            text_run(
                "Below the rule",
                12.0,
                Rect::new(72.0, 680.0, 300.0, 692.0),
                1,
            ),
        ];

        let dom = dissect_page(&page(elements));
        let paragraphs: Vec<&DomNode> = dom
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Paragraph)
            .collect();
        assert_eq!(paragraphs.len(), 2, "{dom:?}");
        assert_eq!(paragraphs[0].text.as_deref(), Some("Above the rule"));
        assert_eq!(paragraphs[1].text.as_deref(), Some("Below the rule"));
    }

    #[test]
    fn form_derived_nodes_are_read_only() {
        let elements = vec![
            PdeElement::TextRun(TextRun {
                text: "Inside a form".into(),
                font_name: "F2".into(),
                font_size: 12.0,
                bbox: Rect::new(72.0, 700.0, 200.0, 712.0),
                op_index: 5,
                in_form: true,
            }),
            PdeElement::Image(ImagePlacement {
                xobject_name: "Im1".into(),
                bbox: Rect::new(300.0, 300.0, 400.0, 400.0),
                op_index: 6,
                in_form: true,
            }),
            text_run("Page text", 12.0, Rect::new(72.0, 400.0, 200.0, 412.0), 7),
        ];

        let dom = dissect_page(&page(elements));
        let form_text = dom
            .nodes
            .iter()
            .find(|node| node.text.as_deref() == Some("Inside a form"))
            .expect("form text node");
        assert!(form_text.source_op_indices.is_empty(), "{form_text:?}");
        let image = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Image)
            .expect("image node");
        assert!(image.source_op_indices.is_empty(), "{image:?}");
        let page_text = dom
            .nodes
            .iter()
            .find(|node| node.text.as_deref() == Some("Page text"))
            .expect("page text node");
        assert_eq!(page_text.source_op_indices, vec![7]);
    }

    #[test]
    fn paths_never_enlarge_text_boxes() {
        let text_bbox = Rect::new(72.0, 700.0, 200.0, 712.0);
        let elements = vec![
            text_run("Only text", 12.0, text_bbox, 0),
            fill_rect(Rect::new(100.0, 600.0, 500.0, 720.0), 1),
        ];

        let dom = dissect_page(&page(elements));
        let text = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Paragraph)
            .expect("paragraph node");
        assert_eq!(text.bbox, text_bbox);
        let graphic = dom
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Graphic)
            .expect("graphic node");
        assert_eq!(graphic.source_op_indices, vec![1]);
    }

    #[test]
    fn page_background_fill_is_dropped_and_graphics_are_capped() {
        let page_box = Rect::new(0.0, 0.0, 612.0, 792.0);
        let mut elements = vec![fill_rect(page_box, 0)];
        // 80 isolated small shapes, far more than the cap.
        for idx in 0..80 {
            let x = 40.0 + (idx % 10) as f32 * 55.0;
            let y = 60.0 + (idx / 10) as f32 * 80.0;
            elements.push(fill_rect(Rect::new(x, y, x + 30.0, y + 30.0), idx + 1));
        }

        let dom = dissect_page(&page(elements));
        let graphics: Vec<&DomNode> = dom
            .nodes
            .iter()
            .filter(|node| node.kind == NodeKind::Graphic)
            .collect();
        assert!(
            !graphics.is_empty() && graphics.len() <= 64,
            "{} graphics",
            graphics.len()
        );
        // The background fill never becomes a node.
        assert!(
            graphics
                .iter()
                .all(|node| node.source_op_indices != vec![0]),
            "{graphics:?}"
        );
    }

    #[test]
    fn page_view_box_and_rotation_come_from_the_crop_box() {
        let mut pde = page(vec![text_run(
            "Body",
            12.0,
            Rect::new(80.0, 700.0, 200.0, 712.0),
            0,
        )]);
        pde.crop_box = Rect::new(20.0, 30.0, 600.0, 780.0);
        pde.rotation = 90;

        let dom = dissect_page(&pde);
        assert_eq!(dom.view_box, Rect::new(20.0, 30.0, 600.0, 780.0));
        assert_eq!(dom.rotation, 90);
        assert_eq!(dom.media_box, pde.media_box);
    }

    #[test]
    fn degenerate_crop_box_falls_back_to_the_media_box() {
        let mut pde = page(vec![text_run(
            "Body",
            12.0,
            Rect::new(80.0, 700.0, 200.0, 712.0),
            0,
        )]);
        pde.crop_box = Rect::new(10.0, 10.0, 10.0, 10.0);

        let dom = dissect_page(&pde);
        assert_eq!(dom.view_box, pde.media_box);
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
                elements.push(text_run(
                    "1",
                    8.0,
                    Rect::new(72.0, y + 3.0, 78.0, y + 11.0),
                    op,
                ));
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
            text_run("First block", 12.0, Rect::new(72.0, 694.0, 280.0, 716.0), 1),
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
