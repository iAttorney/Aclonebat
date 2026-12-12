//! Table detection: ruled grids built from rules, and whitespace-aligned
//! tables built from line segments. Both emit a `Table` node whose `cells`
//! grid carries the content, followed by one `TableCell` child per non-empty
//! cell.

use std::collections::{BTreeMap, HashSet};

use aclonebat_pde::{PathElement, Rect, TextRun};
use rstar::{AABB, RTree};

use crate::lines::{Line, dominant_run, group_runs_into_lines, sort_reading_order, union_bbox};
use crate::rules::{Rule, Rules};
use crate::{DomNode, NodeGroup, NodeKind, SpatialNode, TextStyle, UnionFind};

/// Rules whose ends are this close (pt) to another rule are connected.
const CONNECT_TOLERANCE: f32 = 2.0;
/// Rule positions closer than this (pt) form one grid line.
const GRID_TOLERANCE: f32 = 3.0;
/// Fraction of a cell edge that rules must cover for the edge to be a border.
const BOUNDARY_COVERAGE: f32 = 0.5;
/// Paths within this distance (pt) of a grid's box belong to the table.
const BORDER_MARGIN: f32 = 2.0;

/// One table cell before it becomes a `TableCell` node.
struct CellInput<'a> {
    row: usize,
    col: usize,
    runs: Vec<&'a TextRun>,
    /// Ruled rectangle; `None` for whitespace tables (bbox = text extent).
    rect: Option<Rect>,
}

struct CellContent {
    text: String,
    bbox: Option<Rect>,
    style: Option<TextStyle>,
    ops: Vec<usize>,
}

fn cell_content(mut runs: Vec<&TextRun>) -> CellContent {
    if runs.is_empty() {
        return CellContent {
            text: String::new(),
            bbox: None,
            style: None,
            ops: Vec::new(),
        };
    }
    sort_reading_order(&mut runs);
    // A cell's own rectangle is its boundary, so rules never split its text.
    let lines = group_runs_into_lines(&runs, &Rules::default());
    let text = lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let ops = lines
        .iter()
        .flat_map(|line| line.source_op_indices.iter().copied())
        .collect();
    let style = dominant_run(&runs).map(|run| TextStyle {
        font_name: run.font_name.clone(),
        font_size: run.font_size,
    });
    CellContent {
        text,
        bbox: Some(union_bbox(runs.iter().map(|run| run.bbox))),
        style,
        ops,
    }
}

/// Builds the table node and its cell children. `cells` must be row-major.
/// Empty cells fill the grid but get no child node: there is no content to
/// address or select.
fn table_group(
    cells: Vec<CellInput>,
    rows: usize,
    cols: usize,
    bbox: Rect,
    border_ops: Vec<usize>,
) -> NodeGroup {
    let mut grid = vec![vec![String::new(); cols]; rows];
    let mut children = Vec::with_capacity(cells.len());
    let mut ops: Vec<usize> = Vec::new();
    for cell in cells {
        let content = cell_content(cell.runs);
        grid[cell.row][cell.col] = content.text.clone();
        let Some(cell_bbox) = cell.rect.or(content.bbox) else {
            continue;
        };
        ops.extend(content.ops.iter().copied());
        children.push(DomNode {
            // Prefixed with the table id once ids are assigned.
            id: format!("r{}c{}", cell.row, cell.col),
            kind: NodeKind::TableCell,
            bbox: cell_bbox,
            text: Some(content.text),
            cells: None,
            style: content.style,
            source_op_indices: content.ops,
        });
    }
    ops.extend(border_ops);
    let mut seen = HashSet::new();
    ops.retain(|op| seen.insert(*op));
    NodeGroup {
        node: DomNode {
            id: String::new(),
            kind: NodeKind::Table,
            bbox,
            text: None,
            cells: Some(grid),
            style: None,
            source_op_indices: ops,
        },
        children,
    }
}

// ---------------------------------------------------------------------------
// Ruled tables
// ---------------------------------------------------------------------------

struct GridCell {
    row: usize,
    col: usize,
    rect: Rect,
}

/// A ruled grid: `xs` ascending, `ys` descending (row 0 is the top row).
struct Grid {
    xs: Vec<f32>,
    ys: Vec<f32>,
    cells: Vec<GridCell>,
    /// Elementary (row-major) cell -> index into `cells` (spans share one).
    cell_of: Vec<usize>,
    bbox: Rect,
}

impl Grid {
    fn rows(&self) -> usize {
        self.ys.len() - 1
    }

    fn cols(&self) -> usize {
        self.xs.len() - 1
    }

    /// Index into `cells` of the cell containing the point, if inside.
    fn locate(&self, x: f32, y: f32) -> Option<usize> {
        if x < self.bbox.x0 || x > self.bbox.x1 || y < self.bbox.y0 || y > self.bbox.y1 {
            return None;
        }
        let col = self
            .xs
            .partition_point(|&gx| gx <= x)
            .saturating_sub(1)
            .min(self.cols() - 1);
        let row = self
            .ys
            .partition_point(|&gy| gy >= y)
            .saturating_sub(1)
            .min(self.rows() - 1);
        Some(self.cell_of[row * self.cols() + col])
    }
}

/// Clusters sorted positions within `GRID_TOLERANCE` into their means.
fn cluster_positions(sorted: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < sorted.len() {
        let mut end = start;
        while end < sorted.len() && sorted[end] - sorted[start] <= GRID_TOLERANCE {
            end += 1;
        }
        let members = &sorted[start..end];
        out.push(members.iter().sum::<f32>() / members.len() as f32);
        start = end;
    }
    out
}

fn nearest_index(sorted_asc: &[f32], value: f32) -> usize {
    let idx = sorted_asc.partition_point(|&v| v < value);
    if idx == 0 {
        0
    } else if idx == sorted_asc.len() || value - sorted_asc[idx - 1] <= sorted_asc[idx] - value {
        idx - 1
    } else {
        idx
    }
}

/// Total length of the rules covering `lo..hi`.
fn coverage(rules: &[Rule], lo: f32, hi: f32) -> f32 {
    rules.iter().map(|rule| rule.overlap(lo, hi)).sum()
}

/// Finds connected rule components that form a grid of at least 2x2 cells.
fn detect_grids(rules: &Rules) -> Vec<Grid> {
    let (h, v) = (&rules.horizontal, &rules.vertical);
    if h.len() < 3 || v.len() < 3 {
        return Vec::new();
    }
    let mut uf = UnionFind::new(h.len() + v.len());
    for (hi, hr) in h.iter().enumerate() {
        let start = v.partition_point(|r| r.pos < hr.lo - CONNECT_TOLERANCE);
        let end = v.partition_point(|r| r.pos <= hr.hi + CONNECT_TOLERANCE);
        for (vi, vr) in v.iter().enumerate().take(end).skip(start) {
            if hr.pos >= vr.lo - CONNECT_TOLERANCE && hr.pos <= vr.hi + CONNECT_TOLERANCE {
                uf.union(hi, h.len() + vi);
            }
        }
    }
    let mut components: BTreeMap<usize, (Vec<Rule>, Vec<Rule>)> = BTreeMap::new();
    for (idx, rule) in h.iter().enumerate() {
        components.entry(uf.find(idx)).or_default().0.push(*rule);
    }
    for (idx, rule) in v.iter().enumerate() {
        components
            .entry(uf.find(h.len() + idx))
            .or_default()
            .1
            .push(*rule);
    }
    components
        .into_values()
        .filter(|(hs, vs)| hs.len() >= 3 && vs.len() >= 3)
        .filter_map(|(hs, vs)| build_grid(&hs, &vs))
        .collect()
}

/// Builds cells from one rule component. Adjacent elementary cells merge
/// (spans) when no rule covers the edge between them.
fn build_grid(hs: &[Rule], vs: &[Rule]) -> Option<Grid> {
    // Both rule lists come sorted by position.
    let xs = cluster_positions(&vs.iter().map(|r| r.pos).collect::<Vec<_>>());
    let ys_asc = cluster_positions(&hs.iter().map(|r| r.pos).collect::<Vec<_>>());
    if xs.len() < 3 || ys_asc.len() < 3 {
        return None;
    }
    let ys: Vec<f32> = ys_asc.iter().rev().copied().collect();
    let (rows, cols) = (ys.len() - 1, xs.len() - 1);

    let mut v_at: Vec<Vec<Rule>> = vec![Vec::new(); xs.len()];
    for rule in vs {
        v_at[nearest_index(&xs, rule.pos)].push(*rule);
    }
    let mut h_at: Vec<Vec<Rule>> = vec![Vec::new(); ys.len()];
    for rule in hs {
        h_at[ys.len() - 1 - nearest_index(&ys_asc, rule.pos)].push(*rule);
    }

    let mut uf = UnionFind::new(rows * cols);
    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            let (top, bottom) = (ys[row], ys[row + 1]);
            if col + 1 < cols
                && coverage(&v_at[col + 1], bottom, top) < (top - bottom) * BOUNDARY_COVERAGE
            {
                uf.union(idx, idx + 1);
            }
            let (left, right) = (xs[col], xs[col + 1]);
            if row + 1 < rows
                && coverage(&h_at[row + 1], left, right) < (right - left) * BOUNDARY_COVERAGE
            {
                uf.union(idx, idx + cols);
            }
        }
    }

    let mut cells: Vec<GridCell> = Vec::new();
    let mut cell_of = vec![0usize; rows * cols];
    let mut root_to_cell: BTreeMap<usize, usize> = BTreeMap::new();
    for row in 0..rows {
        for col in 0..cols {
            let idx = row * cols + col;
            let rect = Rect::new(xs[col], ys[row + 1], xs[col + 1], ys[row]);
            let root = uf.find(idx);
            let cell_idx = *root_to_cell.entry(root).or_insert_with(|| {
                cells.push(GridCell { row, col, rect });
                cells.len() - 1
            });
            cells[cell_idx].rect = cells[cell_idx].rect.union(rect);
            cell_of[idx] = cell_idx;
        }
    }
    let bbox = Rect::new(xs[0], ys[rows], xs[cols], ys[0]);
    Some(Grid {
        xs,
        ys,
        cells,
        cell_of,
        bbox,
    })
}

fn contains(outer: Rect, inner: Rect, margin: f32) -> bool {
    inner.x0 >= outer.x0 - margin
        && inner.x1 <= outer.x1 + margin
        && inner.y0 >= outer.y0 - margin
        && inner.y1 <= outer.y1 + margin
}

/// Result of ruled-table extraction.
pub(crate) struct RuledTables<'a> {
    pub groups: Vec<NodeGroup>,
    /// Runs outside every accepted table, in reading order.
    pub leftover_runs: Vec<&'a TextRun>,
    /// Per input path: true when it is a border of an accepted table.
    pub consumed_paths: Vec<bool>,
}

/// Detects ruled tables and assigns text runs (by center) to their cells.
/// A grid is accepted when at least two of its cells contain text.
pub(crate) fn extract_ruled_tables<'a>(
    rules: &Rules,
    runs: Vec<&'a TextRun>,
    paths: &[&PathElement],
) -> RuledTables<'a> {
    let mut consumed_paths = vec![false; paths.len()];
    let grids = detect_grids(rules);
    if grids.is_empty() {
        return RuledTables {
            groups: Vec::new(),
            leftover_runs: runs,
            consumed_paths,
        };
    }

    // Query candidate grids once per run or path. Keep the original
    // first-grid precedence even when components overlap.
    let index = RTree::bulk_load(
        grids
            .iter()
            .enumerate()
            .map(|(node_index, grid)| SpatialNode {
                node_index,
                bbox: grid.bbox,
            })
            .collect(),
    );
    let mut assigned: Vec<Vec<Vec<&'a TextRun>>> = grids
        .iter()
        .map(|grid| vec![Vec::new(); grid.cells.len()])
        .collect();
    let mut leftover_runs = Vec::new();
    for run in runs {
        let cx = (run.bbox.x0 + run.bbox.x1) / 2.0;
        let cy = (run.bbox.y0 + run.bbox.y1) / 2.0;
        let hit = index
            .locate_in_envelope_intersecting(&AABB::from_point([cx, cy]))
            .map(|entry| entry.node_index)
            .min()
            .and_then(|g| grids[g].locate(cx, cy).map(|cell| (g, cell)));
        match hit {
            Some((g, cell)) => assigned[g][cell].push(run),
            None => leftover_runs.push(run),
        }
    }

    let accepted: Vec<bool> = assigned
        .iter()
        .map(|cells| cells.iter().filter(|runs| !runs.is_empty()).take(2).count() == 2)
        .collect();
    let mut borders = vec![Vec::new(); grids.len()];
    for (i, path) in paths.iter().enumerate() {
        let b = path.bbox;
        let region = AABB::from_corners(
            [b.x0 - BORDER_MARGIN, b.y0 - BORDER_MARGIN],
            [b.x1 + BORDER_MARGIN, b.y1 + BORDER_MARGIN],
        );
        let owner = index
            .locate_in_envelope_intersecting(&region)
            .map(|entry| entry.node_index)
            .filter(|&g| accepted[g] && contains(grids[g].bbox, b, BORDER_MARGIN))
            .min();
        if let Some(g) = owner {
            consumed_paths[i] = true;
            if !path.in_form {
                borders[g].push(path.op_index);
            }
        }
    }

    let mut groups = Vec::new();
    for (g, (grid, cell_runs)) in grids.iter().zip(assigned).enumerate() {
        if !accepted[g] {
            leftover_runs.extend(cell_runs.into_iter().flatten());
            continue;
        }
        let mut border_ops = std::mem::take(&mut borders[g]);
        border_ops.sort_unstable();
        border_ops.dedup();
        let cells = grid
            .cells
            .iter()
            .zip(cell_runs)
            .map(|(cell, runs)| CellInput {
                row: cell.row,
                col: cell.col,
                runs,
                rect: Some(cell.rect),
            })
            .collect();
        groups.push(table_group(
            cells,
            grid.rows(),
            grid.cols(),
            grid.bbox,
            border_ops,
        ));
    }
    sort_reading_order(&mut leftover_runs);
    RuledTables {
        groups,
        leftover_runs,
        consumed_paths,
    }
}

// ---------------------------------------------------------------------------
// Whitespace (unruled) tables
// ---------------------------------------------------------------------------

/// Assigns a row line's segments to columns by start X, in order. Returns
/// the column of each segment, or `None` when the line has fewer than two
/// segments or a segment aligns with no remaining column.
fn row_columns(line: &Line, starts: &[f32], tolerance: f32) -> Option<Vec<usize>> {
    if line.segments.len() < 2 {
        return None;
    }
    let mut next = 0usize;
    let mut columns = Vec::with_capacity(line.segments.len());
    for segment in &line.segments {
        let col =
            (next..starts.len()).find(|&idx| (segment.bbox.x0 - starts[idx]).abs() <= tolerance)?;
        columns.push(col);
        next = col + 1;
    }
    Some(columns)
}

/// Columns of a wrapped continuation line: every segment must start inside a
/// column and end before the next column starts.
fn continuation_columns(line: &Line, starts: &[f32], tolerance: f32) -> Option<Vec<usize>> {
    let mut next = 0usize;
    let mut columns = Vec::with_capacity(line.segments.len());
    for segment in &line.segments {
        let col = starts
            .partition_point(|&start| start - tolerance <= segment.bbox.x0)
            .checked_sub(1)?;
        if col < next || starts.get(col + 1).is_some_and(|&s| segment.bbox.x1 >= s) {
            return None;
        }
        columns.push(col);
        next = col + 1;
    }
    Some(columns)
}

/// Two-segment rows split by a clean gutter whose segments are long text
/// lines are column text, not a two-column table.
fn is_column_text_row(row: &Line<'_>, gutter: Option<(f32, f32)>) -> bool {
    let Some((gutter_left, gutter_right)) = gutter else {
        return false;
    };
    let segments = &row.segments;
    segments.len() == 2
        && segments[0].bbox.x1 <= gutter_left
        && segments[1].bbox.x0 >= gutter_right
        && segments.iter().all(|segment| {
            segment.bbox.x1 - segment.bbox.x0 >= 120.0
                || segment.text.split_whitespace().nth(3).is_some()
        })
}

/// One table row: (line index, column of each segment) per member line.
type WsRow = Vec<(usize, Vec<usize>)>;

/// Collects the rows of a candidate table whose first row is `lines[first]`.
fn collect_rows(lines: &[Line<'_>], first: usize, starts: &[f32], tolerance: f32) -> Vec<WsRow> {
    let head = &lines[first];
    let head_columns = (0..head.segments.len()).collect();
    let mut rows: Vec<WsRow> = vec![vec![(first, head_columns)]];
    for j in (first + 1)..lines.len() {
        let (candidate, previous) = (&lines[j], &lines[j - 1]);
        if (candidate.font_size - head.font_size).abs() > 1.0 {
            break;
        }
        let gap = previous.bbox.y0 - candidate.bbox.y1;
        if gap < -candidate.font_size {
            break;
        }
        if gap <= candidate.font_size * 2.5
            && let Some(columns) = row_columns(candidate, starts, tolerance)
        {
            rows.push(vec![(j, columns)]);
        } else if gap <= candidate.font_size * 1.5
            && let Some(columns) = continuation_columns(candidate, starts, tolerance)
            && let Some(row) = rows.last_mut()
        {
            row.push((j, columns));
        } else {
            break;
        }
    }
    // Trailing first-column-only lines are more likely the next paragraph
    // than wrapped cells: drop them, and the whole row when nothing else is
    // left in it so those lines stay in the flow.
    while let Some(row) = rows.last_mut() {
        while row.len() > 1
            && row
                .last()
                .is_some_and(|(_, cols)| cols.iter().all(|&c| c == 0))
        {
            row.pop();
        }
        let only_first_column = row.len() == 1 && row[0].1.iter().all(|&c| c == 0);
        if only_first_column && rows.len() > 1 {
            rows.pop();
        } else {
            break;
        }
    }
    rows
}

fn whitespace_table_group(lines: &[Line<'_>], rows: &[WsRow], column_count: usize) -> NodeGroup {
    let mut cells = Vec::with_capacity(rows.len() * column_count);
    let mut bbox: Option<Rect> = None;
    for (row_idx, row) in rows.iter().enumerate() {
        let mut columns: Vec<Vec<&TextRun>> = vec![Vec::new(); column_count];
        for (line_idx, line_columns) in row {
            let line = &lines[*line_idx];
            bbox = Some(bbox.map_or(line.bbox, |b| b.union(line.bbox)));
            for (segment, &col) in line.segments.iter().zip(line_columns) {
                columns[col].extend_from_slice(&line.runs[segment.runs.clone()]);
            }
        }
        cells.extend(
            columns
                .into_iter()
                .enumerate()
                .map(|(col, runs)| CellInput {
                    row: row_idx,
                    col,
                    runs,
                    rect: None,
                }),
        );
    }
    table_group(
        cells,
        rows.len(),
        column_count,
        bbox.unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0)),
        Vec::new(),
    )
}

/// Detects whitespace-aligned tables: at least two consecutive rows whose
/// segment start X positions align with the columns of the first row.
/// Wrapped cells (continuation lines whose segments stay inside a column)
/// join the row above. Returns table groups and unconsumed lines.
pub(crate) fn extract_whitespace_tables<'a>(
    lines: Vec<Line<'a>>,
    gutter: Option<(f32, f32)>,
) -> (Vec<NodeGroup>, Vec<Line<'a>>) {
    let mut consumed = vec![false; lines.len()];
    let mut groups = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].segments.len() < 2 {
            i += 1;
            continue;
        }
        let starts: Vec<f32> = lines[i].segments.iter().map(|s| s.bbox.x0).collect();
        let tolerance = lines[i].font_size.max(8.0);
        let rows = collect_rows(&lines, i, &starts, tolerance);
        let end = rows
            .last()
            .and_then(|row| row.last())
            .map_or(i + 1, |(idx, _)| idx + 1);
        if rows.len() < 2 {
            i += 1;
            continue;
        }
        if rows.iter().all(|row| is_column_text_row(&lines[row[0].0], gutter)) {
            // A later head with the same starts and font size would collect
            // the same suffix. Avoid rescanning every line of aligned prose.
            let font_size = lines[i].font_size;
            i += 1;
            while i < end
                && lines[i].font_size == font_size
                && lines[i].segments.iter().map(|s| s.bbox.x0).eq(starts.iter().copied())
            {
                i += 1;
            }
            continue;
        }
        groups.push(whitespace_table_group(&lines, &rows, starts.len()));
        consumed[i..end].fill(true);
        i = end;
    }
    let remaining = lines
        .into_iter()
        .zip(consumed)
        .filter(|(_, used)| !used)
        .map(|(line, _)| line)
        .collect();
    (groups, remaining)
}
