//! Table detection: ruled grids from rules, and whitespace-aligned tables
//! from line segments. Both emit a `Table` node followed by one `TableCell`
//! per non-empty cell.

use std::collections::BTreeMap;

use super::lines::{self, Gutter, Line};
use super::rules::{Rule, Rules};
use super::{Content, DomNode, Group, PathRef, Run, Text, UnionFind};
use crate::Rect;

/// Rule ends this close (pt) to another rule connect.
const CONNECT_TOLERANCE: f32 = 2.0;
/// Rule positions this close (pt) form one grid line.
const GRID_TOLERANCE: f32 = 3.0;
/// Paths this close (pt) to a grid's box are its borders.
const BORDER_MARGIN: f32 = 2.0;

struct Cell<'a> {
    row: usize,
    col: usize,
    runs: Vec<&'a Run<'a>>,
    /// Ruled rectangle; whitespace cells use their text extent.
    rect: Option<Rect>,
}

/// Builds the table node and its non-empty cells (row-major input).
fn table(cells: Vec<Cell>, rows: usize, cols: usize, bbox: Rect, border_ops: Vec<usize>) -> Group {
    let mut children = Vec::new();
    let mut ops = Vec::new();
    for mut cell in cells {
        if cell.runs.is_empty() {
            continue;
        }
        lines::sort_reading_order(&mut cell.runs);
        // A cell's rectangle is its boundary, so rules never split its text.
        let cell_lines = lines::group(&cell.runs, &Rules::default());
        let text: Vec<&str> = cell_lines.iter().map(|l| l.text.as_str()).collect();
        let cell_ops: Vec<usize> = cell_lines.iter().flat_map(|l| l.ops.iter().copied()).collect();
        let dominant = lines::dominant(&cell.runs);
        let text = Text {
            text: text.join("\n"),
            font: dominant.map_or_else(String::new, |r| r.font.to_owned()),
            size: dominant.map_or(12.0, |r| r.size),
        };
        ops.extend_from_slice(&cell_ops);
        let bbox = cell.rect.unwrap_or_else(|| lines::union(&cell.runs));
        let content = Content::TableCell { row: cell.row, col: cell.col, text };
        // Prefixed with the table id once ids are assigned.
        children.push(DomNode::new(format!("r{}c{}", cell.row, cell.col), bbox, cell_ops, content));
    }
    ops.extend(border_ops);
    ops.sort_unstable();
    ops.dedup();
    Group { node: DomNode::new(String::new(), bbox, ops, Content::Table { rows, cols }), children }
}

/// A ruled grid: `xs` ascending, `ys` descending (row 0 on top).
struct Grid {
    xs: Vec<f32>,
    ys: Vec<f32>,
    /// `(row, col, rect)` of each (possibly spanning) cell.
    cells: Vec<(usize, usize, Rect)>,
    /// Elementary row-major cell -> index into `cells`.
    cell_of: Vec<usize>,
    bbox: Rect,
}

impl Grid {
    fn locate(&self, (x, y): (f32, f32)) -> Option<usize> {
        if !self.bbox.contains(Rect::new(x, y, x, y), 0.0) {
            return None;
        }
        let (rows, cols) = (self.ys.len() - 1, self.xs.len() - 1);
        let col = self.xs.partition_point(|&g| g <= x).saturating_sub(1).min(cols - 1);
        let row = self.ys.partition_point(|&g| g >= y).saturating_sub(1).min(rows - 1);
        self.cell_of.get(row * cols + col).copied()
    }
}

/// Clusters sorted positions within `GRID_TOLERANCE` into their means.
fn cluster(sorted: &[f32]) -> Vec<f32> {
    let mut out = Vec::new();
    let mut rest = sorted;
    while let Some(&first) = rest.first() {
        let n = rest.iter().position(|&v| v - first > GRID_TOLERANCE).unwrap_or(rest.len());
        let (members, tail) = rest.split_at(n);
        out.push(members.iter().sum::<f32>() / members.len() as f32);
        rest = tail;
    }
    out
}

fn nearest(sorted: &[f32], value: f32) -> usize {
    (0..sorted.len()).min_by(|&a, &b| (sorted[a] - value).abs().total_cmp(&(sorted[b] - value).abs())).unwrap_or(0)
}

/// Connected rule components forming a grid of at least 2×2 cells.
fn detect_grids(rules: &Rules) -> Vec<Grid> {
    let (h, v) = (&rules.horizontal, &rules.vertical);
    if h.len() < 3 || v.len() < 3 {
        return Vec::new();
    }
    let mut uf = UnionFind::new(h.len() + v.len());
    for (hi, hr) in h.iter().enumerate() {
        for (vi, vr) in v.iter().enumerate() {
            let touches = vr.pos >= hr.lo - CONNECT_TOLERANCE
                && vr.pos <= hr.hi + CONNECT_TOLERANCE
                && hr.pos >= vr.lo - CONNECT_TOLERANCE
                && hr.pos <= vr.hi + CONNECT_TOLERANCE;
            if touches {
                uf.union(hi, h.len() + vi);
            }
        }
    }
    let mut components: BTreeMap<usize, (Vec<Rule>, Vec<Rule>)> = BTreeMap::new();
    for (i, rule) in h.iter().enumerate() {
        components.entry(uf.find(i)).or_default().0.push(*rule);
    }
    for (i, rule) in v.iter().enumerate() {
        components.entry(uf.find(h.len() + i)).or_default().1.push(*rule);
    }
    components.into_values().filter_map(|(hs, vs)| build_grid(&hs, &vs)).collect()
}

/// Adjacent elementary cells merge (spans) when rules cover less than half
/// of the edge between them.
fn build_grid(hs: &[Rule], vs: &[Rule]) -> Option<Grid> {
    let xs = cluster(&vs.iter().map(|r| r.pos).collect::<Vec<_>>());
    let ys_up = cluster(&hs.iter().map(|r| r.pos).collect::<Vec<_>>());
    if xs.len() < 3 || ys_up.len() < 3 {
        return None;
    }
    let ys: Vec<f32> = ys_up.iter().rev().copied().collect();
    let (rows, cols) = (ys.len() - 1, xs.len() - 1);
    let mut v_at = vec![Vec::new(); xs.len()];
    for r in vs {
        v_at[nearest(&xs, r.pos)].push(*r);
    }
    let mut h_at = vec![Vec::new(); ys.len()];
    for r in hs {
        h_at[nearest(&ys, r.pos)].push(*r);
    }
    let open = |at: &[Rule], lo: f32, hi: f32| at.iter().map(|r| r.overlap(lo, hi)).sum::<f32>() < (hi - lo) * 0.5;
    let mut uf = UnionFind::new(rows * cols);
    for row in 0..rows {
        for col in 0..cols {
            let i = row * cols + col;
            if col + 1 < cols && open(&v_at[col + 1], ys[row + 1], ys[row]) {
                uf.union(i, i + 1);
            }
            if row + 1 < rows && open(&h_at[row + 1], xs[col], xs[col + 1]) {
                uf.union(i, i + cols);
            }
        }
    }
    let mut cells: Vec<(usize, usize, Rect)> = Vec::new();
    let mut cell_of = vec![0; rows * cols];
    let mut by_root = BTreeMap::new();
    for row in 0..rows {
        for col in 0..cols {
            let rect = Rect::new(xs[col], ys[row + 1], xs[col + 1], ys[row]);
            let root = uf.find(row * cols + col);
            let index = *by_root.entry(root).or_insert_with(|| {
                cells.push((row, col, rect));
                cells.len() - 1
            });
            cells[index].2 = cells[index].2.union(rect);
            cell_of[row * cols + col] = index;
        }
    }
    let bbox = Rect::new(xs[0], ys[rows], xs[cols], ys[0]);
    Some(Grid { xs, ys, cells, cell_of, bbox })
}

pub(crate) struct Ruled<'a> {
    pub groups: Vec<Group>,
    /// Runs outside every accepted table, in reading order.
    pub leftover: Vec<&'a Run<'a>>,
    /// Per input path: it borders an accepted table.
    pub consumed: Vec<bool>,
}

/// Assigns runs (by center) to ruled grids; a grid with text in at least two
/// cells becomes a table and claims the paths inside it.
pub(crate) fn ruled<'a>(rules: &Rules, runs: Vec<&'a Run<'a>>, paths: &[PathRef]) -> Ruled<'a> {
    let grids = detect_grids(rules);
    let mut assigned: Vec<Vec<Vec<&Run>>> = grids.iter().map(|g| vec![Vec::new(); g.cells.len()]).collect();
    let mut leftover = Vec::new();
    for run in runs {
        let hit = grids.iter().enumerate().find_map(|(g, grid)| grid.locate(run.bbox.center()).map(|c| (g, c)));
        match hit.and_then(|(g, c)| assigned.get_mut(g)?.get_mut(c)) {
            Some(cell) => cell.push(run),
            None => leftover.push(run),
        }
    }
    let accepted: Vec<bool> =
        assigned.iter().map(|cells| cells.iter().filter(|r| !r.is_empty()).count() >= 2).collect();
    let mut consumed = vec![false; paths.len()];
    let mut borders = vec![Vec::new(); grids.len()];
    for (i, path) in paths.iter().enumerate() {
        let owner = (0..grids.len()).find(|&g| accepted[g] && grids[g].bbox.contains(path.bbox, BORDER_MARGIN));
        if let Some(g) = owner {
            consumed[i] = true;
            borders[g].extend_from_slice(&path.ops);
        }
    }
    let mut groups = Vec::new();
    for ((grid, cell_runs), (ok, border_ops)) in grids.iter().zip(assigned).zip(accepted.into_iter().zip(borders)) {
        if !ok {
            leftover.extend(cell_runs.into_iter().flatten());
            continue;
        }
        let cells = grid
            .cells
            .iter()
            .zip(cell_runs)
            .map(|(&(row, col, rect), runs)| Cell { row, col, runs, rect: Some(rect) })
            .collect();
        groups.push(table(cells, grid.ys.len() - 1, grid.xs.len() - 1, grid.bbox, border_ops));
    }
    lines::sort_reading_order(&mut leftover);
    Ruled { groups, leftover, consumed }
}

/// Columns of a row line's segments, matched in order by start x.
fn row_columns(line: &Line, starts: &[f32], tolerance: f32) -> Option<Vec<usize>> {
    if line.segments.len() < 2 {
        return None;
    }
    let mut next = 0;
    let mut columns = Vec::new();
    for segment in &line.segments {
        let col = (next..starts.len()).find(|&i| (segment.bbox.x0 - starts[i]).abs() <= tolerance)?;
        columns.push(col);
        next = col + 1;
    }
    Some(columns)
}

/// Columns of a wrapped continuation line: each segment starts inside a
/// column and ends before the next one starts.
fn continuation_columns(line: &Line, starts: &[f32], tolerance: f32) -> Option<Vec<usize>> {
    let mut next = 0;
    let mut columns = Vec::new();
    for segment in &line.segments {
        let col = starts.partition_point(|&s| s - tolerance <= segment.bbox.x0).checked_sub(1)?;
        if col < next || starts.get(col + 1).is_some_and(|&s| segment.bbox.x1 >= s) {
            return None;
        }
        columns.push(col);
        next = col + 1;
    }
    Some(columns)
}

/// Two long segments split by a clean gutter are column text, not a table.
fn is_column_text(line: &Line, gutter: Option<Gutter>) -> bool {
    let (Some((left, right)), [a, b]) = (gutter, line.segments.as_slice()) else { return false };
    a.bbox.x1 <= left
        && b.bbox.x0 >= right
        && [a, b].iter().all(|s| s.bbox.width() >= 120.0 || s.text.split_whitespace().nth(3).is_some())
}

/// One table row: `(line index, column of each segment)` per member line.
type Row = Vec<(usize, Vec<usize>)>;

fn collect_rows(lines: &[Line], first: usize, starts: &[f32], tolerance: f32) -> Vec<Row> {
    let head = &lines[first];
    let mut rows: Vec<Row> = vec![vec![(first, (0..head.segments.len()).collect())]];
    for (j, pair) in lines.windows(2).enumerate().skip(first) {
        let (previous, line) = (&pair[0], &pair[1]);
        let gap = previous.bbox.y0 - line.bbox.y1;
        if (line.size - head.size).abs() > 1.0 || gap < -line.size {
            break;
        }
        if gap <= line.size * 2.5
            && let Some(columns) = row_columns(line, starts, tolerance)
        {
            rows.push(vec![(j + 1, columns)]);
        } else if gap <= line.size * 1.5
            && let Some(columns) = continuation_columns(line, starts, tolerance)
            && let Some(row) = rows.last_mut()
        {
            row.push((j + 1, columns));
        } else {
            break;
        }
    }
    // Trailing first-column-only lines are more likely the next paragraph.
    let first_column_only = |(_, cols): &(usize, Vec<usize>)| cols.iter().all(|&c| c == 0);
    while let Some(row) = rows.last_mut() {
        while row.len() > 1 && row.last().is_some_and(first_column_only) {
            row.pop();
        }
        if rows.len() > 1 && rows.last().is_some_and(|r| r.len() == 1 && first_column_only(&r[0])) {
            rows.pop();
        } else {
            break;
        }
    }
    rows
}

fn whitespace_table(lines: &[Line], rows: &[Row], cols: usize) -> Group {
    let mut cells = Vec::new();
    let mut bbox: Option<Rect> = None;
    for (row, members) in rows.iter().enumerate() {
        let mut columns: Vec<Vec<&Run>> = vec![Vec::new(); cols];
        for (index, line_columns) in members {
            let line = &lines[*index];
            bbox = Some(bbox.map_or(line.bbox, |b| b.union(line.bbox)));
            for (segment, &col) in line.segments.iter().zip(line_columns) {
                columns[col].extend_from_slice(line.runs.get(segment.runs.clone()).unwrap_or_default());
            }
        }
        cells.extend(columns.into_iter().enumerate().map(|(col, runs)| Cell { row, col, runs, rect: None }));
    }
    table(cells, rows.len(), cols, bbox.unwrap_or_default(), Vec::new())
}

/// At least two consecutive rows whose segment starts align with the first
/// row's columns; wrapped cells join the row above.
pub(crate) fn whitespace<'a>(lines: Vec<Line<'a>>, gutter: Option<Gutter>) -> (Vec<Group>, Vec<Line<'a>>) {
    let mut consumed = vec![false; lines.len()];
    let mut groups = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let head = &lines[i];
        let starts: Vec<f32> = head.segments.iter().map(|s| s.bbox.x0).collect();
        let rows = if starts.len() < 2 { Vec::new() } else { collect_rows(&lines, i, &starts, head.size.max(8.0)) };
        if rows.len() < 2 {
            i += 1;
            continue;
        }
        let end = rows.last().and_then(|r| r.last()).map_or(i + 1, |(last, _)| last + 1);
        if rows.iter().all(|row| is_column_text(&lines[row[0].0], gutter)) {
            // Later heads with the same starts would collect the same suffix.
            let size = head.size;
            i += 1;
            while i < end
                && lines[i].size == size
                && lines[i].segments.iter().map(|s| s.bbox.x0).eq(starts.iter().copied())
            {
                i += 1;
            }
            continue;
        }
        groups.push(whitespace_table(&lines, &rows, starts.len()));
        consumed[i..end].fill(true);
        i = end;
    }
    let rest = lines.into_iter().zip(consumed).filter(|(_, used)| !used).map(|(line, _)| line).collect();
    (groups, rest)
}
