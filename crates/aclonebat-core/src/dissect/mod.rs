//! Dissection of interpreted page elements into an addressable Semantic DOM.
//!
//! 1. [`rules`]: painted paths become axis-aligned rules (text barriers).
//! 2. [`tables`]: ruled grids, then whitespace-aligned tables.
//! 3. [`lines`]: leftover runs become lines, split at rules and the gutter.
//! 4. Lines merge into heading / paragraph / list-item blocks.
//! 5. [`graphics`]: leftover paths cluster into `Graphic` nodes.
//! 6. Boxes are clamped, de-duplicated, trimmed apart, ordered and addressed.

mod graphics;
mod lines;
mod rules;
mod tables;

use rstar::{AABB, RTree, RTreeObject};
use serde::{Serialize, Serializer};

use crate::Rect;
use crate::content::{Element, Origin, Paint, Shape};
use lines::{Gutter, Line, Zone};
use rules::Rules;

/// Lines at or above this size (pt) are headings.
const HEADING_SIZE: f32 = 16.0;
/// Same-kind text blocks sharing this fraction of the smaller area merge.
const MERGE_RATIO: f32 = 0.25;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Text {
    pub text: String,
    pub font: String,
    pub size: f32,
}

/// What a node is; serialized as `"kind": "heading" | ...`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    Heading(Text),
    Paragraph(Text),
    ListItem(Text),
    Table {
        rows: usize,
        cols: usize,
    },
    /// Always follows its table; id `{table}/r{row}c{col}`.
    TableCell {
        row: usize,
        col: usize,
        #[serde(flatten)]
        text: Text,
    },
    Image,
    Graphic,
}

impl Content {
    pub fn text(&self) -> Option<&Text> {
        match self {
            Self::Heading(t) | Self::Paragraph(t) | Self::ListItem(t) | Self::TableCell { text: t, .. } => Some(t),
            Self::Table { .. } | Self::Image | Self::Graphic => None,
        }
    }

    pub fn text_mut(&mut self) -> Option<&mut Text> {
        match self {
            Self::Heading(t) | Self::Paragraph(t) | Self::ListItem(t) | Self::TableCell { text: t, .. } => Some(t),
            Self::Table { .. } | Self::Image | Self::Graphic => None,
        }
    }

    fn id_prefix(&self) -> &'static str {
        match self {
            Self::Heading(_) => "h",
            Self::Paragraph(_) => "p",
            Self::ListItem(_) => "li",
            Self::Table { .. } => "tbl",
            Self::TableCell { .. } => "cell",
            Self::Image => "img",
            Self::Graphic => "g",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DomNode {
    pub id: String,
    pub bbox: Rect,
    /// Page operators behind the node; empty (read-only) for Form XObject content.
    #[serde(rename = "editable", serialize_with = "non_empty")]
    pub(crate) ops: Vec<usize>,
    #[serde(flatten)]
    pub content: Content,
}

fn non_empty<S: Serializer>(ops: &[usize], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(!ops.is_empty())
}

impl DomNode {
    fn new(id: String, bbox: Rect, ops: Vec<usize>, content: Content) -> Self {
        Self { id, bbox, ops, content }
    }

    pub fn editable(&self) -> bool {
        !self.ops.is_empty()
    }

    /// True for table cells of `parent` (`{parent}/…`).
    pub fn is_child_of(&self, parent: &str) -> bool {
        self.id.strip_prefix(parent).is_some_and(|rest| rest.starts_with('/'))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PageDom {
    pub page_number: u32,
    /// Visible region (CropBox ∩ MediaBox) in PDF user space.
    pub view_box: Rect,
    /// Clockwise display rotation: 0, 90, 180 or 270.
    pub rotation: u16,
    pub nodes: Vec<DomNode>,
}

#[derive(Debug)]
pub(crate) struct Run<'a> {
    text: &'a str,
    font: &'a str,
    size: f32,
    bbox: Rect,
    /// `None` inside a Form XObject.
    op: Option<usize>,
}

#[derive(Debug)]
pub(crate) struct PathRef<'a> {
    bbox: Rect,
    paint: Paint,
    segments: &'a [[f32; 4]],
    ops: Vec<usize>,
    /// Page-level `Do` of the enclosing Form XObject.
    form: Option<usize>,
}

/// A node plus children that follow it in reading order (table cells).
struct Group {
    node: DomNode,
    children: Vec<DomNode>,
}

impl Group {
    fn leaf(node: DomNode) -> Self {
        Self { node, children: Vec::new() }
    }
}

pub(crate) struct UnionFind(Vec<usize>);

impl UnionFind {
    pub fn new(len: usize) -> Self {
        Self((0..len).collect())
    }

    pub fn find(&mut self, mut i: usize) -> usize {
        while self.0[i] != i {
            self.0[i] = self.0[self.0[i]];
            i = self.0[i];
        }
        i
    }

    /// The smaller index becomes the root, so roots are first in input order.
    pub fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        self.0[a.max(b)] = a.min(b);
    }
}

struct Indexed(usize, AABB<[f32; 2]>);

impl RTreeObject for Indexed {
    type Envelope = AABB<[f32; 2]>;

    fn envelope(&self) -> Self::Envelope {
        self.1
    }
}

/// Pairs `(i, j)`, `i < j`, of boxes closer than `gap`, in lexicographic order.
fn near_pairs(boxes: &[Rect], gap: f32) -> Vec<(usize, usize)> {
    let m = gap / 2.0;
    let env = |b: &Rect| AABB::from_corners([b.x0 - m, b.y0 - m], [b.x1 + m, b.y1 + m]);
    let tree = RTree::bulk_load(boxes.iter().enumerate().map(|(i, b)| Indexed(i, env(b))).collect());
    let mut pairs = Vec::new();
    for (i, b) in boxes.iter().enumerate() {
        let mut near: Vec<usize> =
            tree.locate_in_envelope_intersecting(&env(b)).map(|o| o.0).filter(|&j| j > i).collect();
        near.sort_unstable();
        pairs.extend(near.into_iter().map(|j| (i, j)));
    }
    pairs
}

/// Dissects a page's elements into its Semantic DOM.
pub(crate) fn dissect(page_number: u32, view_box: Rect, rotation: u16, elements: &[Element]) -> PageDom {
    let mut runs = Vec::new();
    let mut paths = Vec::new();
    let mut images = Vec::new();
    for e in elements {
        match (&e.shape, e.origin) {
            (Shape::Text { text, font, size }, origin) => {
                let op = match origin {
                    Origin::Page { first, .. } => Some(first),
                    Origin::Form(_) => None,
                };
                runs.push(Run { text, font, size: *size, bbox: e.bbox, op });
            }
            (Shape::Path { paint, segments }, origin) => {
                let form = match origin {
                    Origin::Form(page_do) => Some(page_do),
                    Origin::Page { .. } => None,
                };
                paths.push(PathRef { bbox: e.bbox, paint: *paint, segments, ops: e.ops(), form });
            }
            (Shape::Image, _) => images.push(Group::leaf(DomNode::new(String::new(), e.bbox, e.ops(), Content::Image))),
        }
    }
    let mut runs: Vec<&Run> = runs.iter().collect();
    lines::sort_reading_order(&mut runs);
    let rules = Rules::detect(&paths);
    let ruled = tables::ruled(&rules, runs, &paths);
    let mut groups = ruled.groups;
    let found = lines::group(&ruled.leftover, &rules);
    let gutter = lines::detect_gutter(&found, view_box);
    let (table_groups, flow) = tables::whitespace(found, gutter);
    groups.extend(table_groups);
    let flow = flow
        .into_iter()
        .flat_map(|line| line.split_at_rules(&rules))
        .flat_map(|line| line.split_by_gutter(gutter, &rules));
    groups.extend(blocks(flow, &rules));
    groups.extend(images);
    let leftover_paths: Vec<&PathRef> = paths
        .iter()
        .zip(&ruled.consumed)
        .filter(|(p, used)| !**used && !rules::is_rule(p) && !graphics::is_background(p, view_box))
        .map(|(p, _)| p)
        .collect();
    groups.extend(graphics::nodes(&leftover_paths, view_box).into_iter().map(Group::leaf));
    for group in &mut groups {
        for node in std::iter::once(&mut group.node).chain(&mut group.children) {
            node.bbox = node.bbox.clamp(view_box);
        }
    }
    let mut groups = merge_overlaps(groups);
    trim_overlaps(&mut groups);
    order(&mut groups, gutter);
    PageDom { page_number, view_box, rotation, nodes: assign_ids(groups, page_number) }
}

/// Text without its list marker (`•`, `- `, `1. `, `2) `, `a) `), if any.
fn strip_list_marker(text: &str) -> Option<String> {
    let trimmed = text.trim_start();
    let rest = if let Some(rest) = trimmed.strip_prefix(['•', '·', '–']) {
        rest
    } else if let Some(rest) = trimmed.strip_prefix(['-', '*']) {
        rest.strip_prefix(char::is_whitespace)?
    } else {
        let (prefix, rest) = trimmed.split_at(trimmed.find(['.', ')'])?);
        let numbered = (1..=3).contains(&prefix.len()) && prefix.chars().all(|c| c.is_ascii_digit());
        let lettered = prefix.len() == 1 && prefix.chars().all(|c| c.is_ascii_alphabetic());
        rest.get(1..).filter(|r| (numbered || lettered) && r.starts_with(char::is_whitespace))?
    };
    let rest = rest.trim_start();
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// Appends a wrapped line, joining `docu-` + `ment` into `document`.
fn append_line(text: &mut String, line: &str) {
    let line = line.trim();
    let hyphenated = text.ends_with('-')
        && text.chars().rev().nth(1).is_some_and(|c| c.is_alphanumeric() || c == '_')
        && line.starts_with(char::is_lowercase);
    if hyphenated {
        text.pop();
    } else if !line.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

struct OpenBlock {
    node: DomNode,
    last_line: Rect,
    last_size: f32,
}

impl OpenBlock {
    fn accepts(&self, line: &Line, list_item: bool, rules: &Rules) -> bool {
        let Some(text) = self.node.content.text() else { return false };
        let b = self.node.bbox;
        let gap = self.last_line.y0 - line.bbox.y1;
        let kind_fits = match (&self.node.content, line.size >= HEADING_SIZE) {
            (Content::Heading(_), heading) => heading,
            (Content::Paragraph(_), heading) => !heading,
            (Content::ListItem(_), heading) => !heading && line.bbox.x0 >= b.x0 - 4.0,
            (Content::Table { .. } | Content::TableCell { .. } | Content::Image | Content::Graphic, _) => false,
        };
        !list_item
            && kind_fits
            && line.bbox.x0 < b.x1 + line.size * 2.0
            && b.x0 < line.bbox.x1 + line.size * 2.0
            && (text.size - line.size).abs() <= 1.5
            && gap <= line.size * 1.8
            && gap >= -line.size
            && !rules.separates(self.last_line, self.last_size, line.bbox, line.size)
    }
}

/// Merges flow lines into blocks per column zone, never across a rule; a
/// list-marker line always starts a new list item.
fn blocks<'a>(lines: impl Iterator<Item = Line<'a>>, rules: &Rules) -> Vec<Group> {
    let mut done = Vec::new();
    let mut open: [Option<OpenBlock>; 3] = [None, None, None];
    for line in lines {
        let marker = (line.size < HEADING_SIZE).then(|| strip_list_marker(&line.text)).flatten();
        let slot = &mut open[line.zone.index()];
        if let Some(block) = slot.as_mut().filter(|b| b.accepts(&line, marker.is_some(), rules)) {
            if let Some(text) = block.node.content.text_mut() {
                append_line(&mut text.text, &line.text);
            }
            block.node.bbox = block.node.bbox.union(line.bbox);
            block.node.ops.extend_from_slice(&line.ops);
            (block.last_line, block.last_size) = (line.bbox, line.size);
            continue;
        }
        let text = |t: String| Text { text: t, font: line.font.to_owned(), size: line.size };
        let content = match marker {
            Some(item) => Content::ListItem(text(item)),
            None if line.size >= HEADING_SIZE => Content::Heading(text(line.text.clone())),
            None => Content::Paragraph(text(line.text.clone())),
        };
        let node = DomNode::new(String::new(), line.bbox, line.ops, content);
        if let Some(previous) = slot.replace(OpenBlock { node, last_line: line.bbox, last_size: line.size }) {
            done.push(Group::leaf(previous.node));
        }
    }
    done.extend(open.into_iter().flatten().map(|b| Group::leaf(b.node)));
    done
}

fn same_text_kind(a: &Content, b: &Content) -> bool {
    matches!((a, b), (Content::Heading(_), Content::Heading(_)) | (Content::Paragraph(_), Content::Paragraph(_)))
}

/// Merges same-kind heading/paragraph blocks that largely cover each other,
/// folding members in DOM order.
fn merge_overlaps(groups: Vec<Group>) -> Vec<Group> {
    let boxes: Vec<Rect> = groups.iter().map(|g| g.node.bbox).collect();
    let mut uf = UnionFind::new(groups.len());
    for (i, j) in near_pairs(&boxes, 0.0) {
        let (a, b) = (&groups[i], &groups[j]);
        let leaf = a.children.is_empty() && b.children.is_empty();
        if leaf
            && same_text_kind(&a.node.content, &b.node.content)
            && boxes[i].overlap_area(boxes[j]) > boxes[i].area().min(boxes[j].area()) * MERGE_RATIO
        {
            uf.union(i, j);
        }
    }
    let mut out: Vec<Group> = Vec::with_capacity(groups.len());
    let mut position = vec![0; groups.len()];
    for (i, group) in groups.into_iter().enumerate() {
        let root = uf.find(i);
        if root == i {
            position[i] = out.len();
            out.push(group);
        } else if let Some(target) = out.get_mut(position[root]) {
            merge_into(&mut target.node, group.node);
        }
    }
    out
}

fn merge_into(target: &mut DomNode, other: DomNode) {
    let reads_first =
        other.bbox.y1 > target.bbox.y1 || (other.bbox.y1 == target.bbox.y1 && other.bbox.x0 < target.bbox.x0);
    if let (Some(t), Some(o)) = (target.content.text_mut(), other.content.text()) {
        let (first, second) =
            if reads_first { (o.text.as_str(), t.text.as_str()) } else { (t.text.as_str(), o.text.as_str()) };
        t.text = [first, second].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n");
    }
    target.bbox = target.bbox.union(other.bbox);
    target.ops.extend(other.ops);
}

/// Splits vertically overlapping flow neighbours at the overlap midpoint,
/// leaving a 1pt gap, when they share 40% of the narrower width.
fn trim_overlaps(groups: &mut [Group]) {
    let flow: Vec<usize> = (0..groups.len())
        .filter(|&i| {
            matches!(groups[i].node.content, Content::Heading(_) | Content::Paragraph(_) | Content::ListItem(_))
        })
        .collect();
    let boxes: Vec<Rect> = flow.iter().map(|&i| groups[i].node.bbox).collect();
    for (a, b) in near_pairs(&boxes, 0.0) {
        let (i, j) = (flow[a], flow[b]);
        let (upper, lower) = if groups[i].node.bbox.y0 >= groups[j].node.bbox.y0 { (i, j) } else { (j, i) };
        let (u, l) = (groups[upper].node.bbox, groups[lower].node.bbox);
        let shared = (u.x1.min(l.x1) - u.x0.max(l.x0)).max(0.0);
        let narrower = u.width().min(l.width());
        if u.y0 >= l.y1 || narrower <= 0.0 || shared <= narrower * 0.4 {
            continue;
        }
        let mid = (u.y0 + l.y1) / 2.0;
        if u.y1 - (mid + 0.5) >= 4.0 && (mid - 0.5) - l.y0 >= 4.0 {
            groups[upper].node.bbox.y0 = mid + 0.5;
            groups[lower].node.bbox.y1 = mid - 0.5;
        }
    }
}

/// Reading order: top-down, left-right; with a gutter, full-width headers,
/// then the left column, mid-page full-width nodes, the right column, footers.
fn order(groups: &mut [Group], gutter: Option<Gutter>) {
    let columns = gutter.and_then(|g| {
        let side: Vec<Rect> =
            groups.iter().map(|x| x.node.bbox).filter(|b| Zone::of(*b, Some(g)) != Zone::Spanning).collect();
        let top = side.iter().map(|b| b.y1).reduce(f32::max)?;
        let bottom = side.iter().map(|b| b.y0).reduce(f32::min)?;
        Some((g, top, bottom))
    });
    let phase = |b: Rect| match (gutter, columns) {
        (None, _) => 0,
        (Some(g), columns) => match (Zone::of(b, Some(g)), columns) {
            (Zone::Left, _) => 1,
            (Zone::Right, _) => 3,
            (Zone::Spanning, Some((_, top, _))) if b.y0 >= top => 0,
            (Zone::Spanning, Some((_, _, bottom))) if b.y1 <= bottom => 4,
            (Zone::Spanning, Some(_)) => 2,
            (Zone::Spanning, None) => 0,
        },
    };
    groups.sort_by(|a, b| {
        let (a, b) = (a.node.bbox, b.node.bbox);
        phase(a).cmp(&phase(b)).then(b.y1.total_cmp(&a.y1)).then(a.x0.total_cmp(&b.x0))
    });
}

/// `p{page}/{prefix}{index}` in reading order; cells become `{table}/r{r}c{c}`.
fn assign_ids(groups: Vec<Group>, page: u32) -> Vec<DomNode> {
    let mut nodes = Vec::new();
    for (index, mut group) in groups.into_iter().enumerate() {
        group.node.id = format!("p{page}/{}{index}", group.node.content.id_prefix());
        for child in &mut group.children {
            child.id = format!("{}/{}", group.node.id, child.id);
        }
        nodes.push(group.node);
        nodes.extend(group.children);
    }
    nodes
}

impl PageDom {
    /// Compact Markdown annotated with node ids, for LLMs.
    pub fn to_markdown(&self) -> String {
        let mut out = format!("# Page {}\n\n", self.page_number);
        let mut nodes = self.nodes.iter().peekable();
        while let Some(node) = nodes.next() {
            out.push_str(&format!("<!-- {} -->\n", node.id));
            let b = node.bbox;
            let body = match &node.content {
                Content::Heading(t) => format!("## {}", t.text),
                Content::Paragraph(t) | Content::TableCell { text: t, .. } => t.text.clone(),
                Content::ListItem(t) => format!("- {}", t.text.replace('\n', " ")),
                Content::Table { rows, cols } => {
                    let mut cells = Vec::new();
                    while let Some(cell) = nodes.next_if(|n| n.is_child_of(&node.id)) {
                        cells.push(cell);
                    }
                    markdown_table(*rows, *cols, &cells)
                }
                Content::Image => format!("[Image bbox=({:.1}, {:.1}, {:.1}, {:.1})]", b.x0, b.y0, b.x1, b.y1),
                Content::Graphic => format!("[Graphic bbox=({:.1}, {:.1}, {:.1}, {:.1})]", b.x0, b.y0, b.x1, b.y1),
            };
            out.push_str(&body);
            out.push_str("\n\n");
        }
        out
    }
}

fn markdown_table(rows: usize, cols: usize, cells: &[&DomNode]) -> String {
    let mut grid = vec![vec![String::new(); cols]; rows];
    for cell in cells {
        if let Content::TableCell { row, col, text } = &cell.content
            && let Some(slot) = grid.get_mut(*row).and_then(|r| r.get_mut(*col))
        {
            *slot = text.text.replace('|', "\\|").replace('\n', " ");
        }
    }
    let mut lines: Vec<String> = grid.iter().map(|row| format!("| {} |", row.join(" | "))).collect();
    if !lines.is_empty() {
        lines.insert(1, format!("|{}", " --- |".repeat(cols)));
    }
    lines.join("\n")
}
