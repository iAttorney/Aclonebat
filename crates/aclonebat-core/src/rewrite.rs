//! Physical content-stream rewrites. Every edit — replace, delete, move, and
//! redaction — is a per-operator [`OpEdit`] on the pristine page program, so
//! operator indices never drift between passes.
//!
//! * Text: replacement bytes are encoded through the operator's font. A moved
//!   text operator becomes `Td(a+t) op Td(-(a+t)) [kern] TJ`, where `a` is the
//!   advance already on the line; the trailing kern restores the text
//!   position so later text on the line stays put. A deleted text operator is
//!   emptied and its advance kept the same way.
//! * `Do`: moved as `q 1 0 0 1 tx ty cm Do Q`, deleted by removal.
//! * Paths: construction operands are translated; deletion removes the
//!   operators from construction through paint.

use std::collections::BTreeMap;

use lopdf::content::{Content, Operation};
use lopdf::{Object, StringFormat};
use serde::Serialize;

use crate::content::{Element, Matrix, Origin, PATH_OPS, Program, Shape, State, is_text_show, mul, shown_items};
use crate::{Error, Rect};

/// Edit of one page-level operator. Deletion wins over text and moves.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct OpEdit {
    pub text: Option<String>,
    pub delta: Option<(f32, f32)>,
    pub delete: bool,
}

pub(crate) type OpEdits = BTreeMap<usize, OpEdit>;

/// Re-encodes the page with `edits` applied, copying untouched operators.
pub(crate) fn rewrite(program: &Program, edits: &OpEdits) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    let mut start = 0;
    for (&index, edit) in edits {
        let (Some(op), Some(state)) = (program.ops.get(index), program.states.get(index)) else { continue };
        encode(&mut out, program.ops.get(start..index).unwrap_or_default())?;
        encode(&mut out, &edited(op, state, edit)?)?;
        start = index + 1;
    }
    encode(&mut out, program.ops.get(start..).unwrap_or_default())?;
    Ok(out)
}

fn encode(out: &mut Vec<u8>, operations: &[Operation]) -> Result<(), Error> {
    if !operations.is_empty() {
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.extend(Content { operations }.encode()?);
    }
    Ok(())
}

fn edited(op: &Operation, state: &State, edit: &OpEdit) -> Result<Vec<Operation>, Error> {
    if is_text_show(op) {
        return text_edit(op, state, edit);
    }
    if edit.delete {
        return Ok(Vec::new());
    }
    let Some((dx, dy)) = edit.delta else { return Ok(vec![op.clone()]) };
    let (tx, ty) = to_local(state.ctm, dx, dy);
    let operator = op.operator.as_str();
    if operator == "Do" {
        let cm = Operation::new("cm", [1.0, 0.0, 0.0, 1.0, tx, ty].map(number).to_vec());
        return Ok(vec![Operation::new("q", vec![]), cm, op.clone(), Operation::new("Q", vec![])]);
    }
    if !PATH_OPS.contains(&operator) {
        return Ok(vec![op.clone()]);
    }
    // Rectangle width and height are lengths: only its origin moves.
    let count = if operator == "re" { 2 } else { op.operands.len() };
    let mut moved = op.clone();
    for (operand, offset) in moved.operands.iter_mut().take(count).zip([tx, ty].into_iter().cycle()) {
        *operand = number(operand.as_float()? + offset);
    }
    Ok(vec![moved])
}

fn text_edit(op: &Operation, state: &State, edit: &OpEdit) -> Result<Vec<Operation>, Error> {
    let font = &state.font;
    if edit.delete {
        let emptied = with_text(op, Vec::new(), font.two_byte());
        return Ok([Some(emptied), kern(state, state.shown_advance(op))].into_iter().flatten().collect());
    }
    let shown = match &edit.text {
        Some(text) => with_text(op, font.encode(text)?, font.two_byte()),
        None => op.clone(),
    };
    let Some((dx, dy)) = edit.delta else { return Ok(vec![shown]) };
    let (tx, ty) = to_local(mul(state.text_matrix(), state.ctm), dx, dy);
    // `Td` is relative to the line start; `'` and `"` start a new line first.
    let before = if matches!(op.operator.as_str(), "'" | "\"") { 0.0 } else { state.advance };
    let restore = kern(state, before + state.shown_advance(&shown));
    let ops = [Some(td(before + tx, ty)), Some(shown), Some(td(-(before + tx), -ty)), restore];
    Ok(ops.into_iter().flatten().collect())
}

/// `[n] TJ` that advances the text position by `advance` (text space).
fn kern(state: &State, advance: f32) -> Option<Operation> {
    let scale = state.size * state.h_scale;
    (advance.abs() > 1e-3 && scale.abs() > 1e-6)
        .then(|| Operation::new("TJ", vec![Object::Array(vec![number(-advance * 1000.0 / scale)])]))
}

/// Copy of a text-showing operator with new string bytes.
fn with_text(op: &Operation, bytes: Vec<u8>, hex: bool) -> Operation {
    let format = if hex { StringFormat::Hexadecimal } else { StringFormat::Literal };
    let string = Object::String(bytes, format);
    let mut operands = op.operands.clone();
    match op.operator.as_str() {
        "TJ" => operands = vec![Object::Array(vec![string])],
        "\"" if operands.len() == 3 => operands[2] = string,
        _ => operands = vec![string],
    }
    Operation::new(&op.operator, operands)
}

fn td(tx: f32, ty: f32) -> Operation {
    Operation::new("Td", vec![number(tx), number(ty)])
}

/// PDF number, preferring integers for whole values.
fn number(value: f32) -> Object {
    if value.fract() == 0.0 && value.abs() < 1e9 { Object::Integer(value as i64) } else { Object::Real(value) }
}

/// Solves `linear(m) · (tx, ty) = (dx, dy)`; degenerate matrices keep the page delta.
fn to_local(m: Matrix, dx: f32, dy: f32) -> (f32, f32) {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-6 {
        return (dx, dy);
    }
    ((m[3] * dx - m[2] * dy) / det, (m[0] * dy - m[1] * dx) / det)
}

/// Splits `text` over the text-showing operators among `ops`, in proportion
/// to how many characters each showed, snapping splits to word starts.
pub(crate) fn distribute(program: &Program, ops: &[usize], text: &str) -> Vec<(usize, String)> {
    let targets: Vec<(usize, usize)> = ops
        .iter()
        .filter_map(|&i| {
            let (op, state) = (program.ops.get(i)?, program.states.get(i)?);
            is_text_show(op).then(|| (i, shown_chars(op, state)))
        })
        .collect();
    let chars: Vec<char> = text.chars().collect();
    let total: usize = targets.iter().map(|&(_, w)| w).sum::<usize>().max(1);
    let has_space = chars.iter().any(|c| c.is_whitespace());
    let is_boundary = |i: usize| {
        !has_space || i == chars.len() || (i > 0 && chars[i - 1].is_whitespace() && !chars[i].is_whitespace())
    };
    let mut out = Vec::with_capacity(targets.len());
    let (mut start, mut consumed) = (0, 0);
    for (n, &(index, weight)) in targets.iter().enumerate() {
        consumed += weight;
        let end = if n + 1 == targets.len() {
            chars.len()
        } else {
            let target = chars.len() * consumed / total;
            (start + 1..=chars.len()).filter(|&i| is_boundary(i)).min_by_key(|&i| i.abs_diff(target)).unwrap_or(start)
        };
        out.push((index, chars[start..end].iter().collect()));
        start = end;
    }
    out
}

fn shown_chars(op: &Operation, state: &State) -> usize {
    shown_items(op).iter().filter_map(|o| o.as_str().ok()).map(|b| state.font.decode(b).chars().count()).sum()
}

/// Outcome of a physical redaction.
#[derive(Debug, Clone, Serialize)]
pub struct RedactionReport {
    /// Operators emptied or removed.
    pub removed_ops: usize,
    /// No remaining text matches a pattern or touches a redaction box.
    pub verified_clean: bool,
}

/// Lowercased, non-empty patterns.
pub(crate) struct Patterns(Vec<String>);

impl Patterns {
    pub fn new(patterns: &[String]) -> Self {
        Self(patterns.iter().filter(|p| !p.is_empty()).map(|p| p.to_lowercase()).collect())
    }

    pub fn matches(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.0.iter().any(|p| text.contains(p.as_str()))
    }
}

/// Operators to excise. Text touching a box or matching a pattern is
/// emptied, images touching a box and paths fully inside one are removed,
/// and a Form XObject with any hit inside loses its page-level `Do`.
pub(crate) fn redaction_edits(elements: &[Element], rects: &[Rect], patterns: &Patterns) -> OpEdits {
    let mut edits = OpEdits::new();
    for element in elements {
        let touches = rects.iter().any(|r| r.intersects(element.bbox));
        let hit = match &element.shape {
            Shape::Text { text, .. } => touches || patterns.matches(text),
            Shape::Image => touches,
            Shape::Path { .. } => match element.origin {
                Origin::Form(_) => touches,
                Origin::Page { .. } => rects.iter().any(|r| r.contains(element.bbox, 0.0)),
            },
        };
        if !hit {
            continue;
        }
        let removed = match element.origin {
            Origin::Form(page_do) => page_do..=page_do,
            Origin::Page { first, last } => first..=last,
        };
        for index in removed {
            edits.entry(index).or_default().delete = true;
        }
    }
    edits
}

/// Excises `edits`, then wraps the stream in balanced `q … Q` so the black
/// boxes appended for `rects` are painted in the initial graphics state.
pub(crate) fn redact(program: &Program, edits: &OpEdits, rects: &[Rect]) -> Result<Vec<u8>, Error> {
    let (mut depth, mut lowest) = (0i64, 0i64);
    for op in &program.ops {
        match op.operator.as_str() {
            "q" => depth += 1,
            "Q" => {
                depth -= 1;
                lowest = lowest.min(depth);
            }
            _ => {}
        }
    }
    let prefix = usize::try_from(1 - lowest).unwrap_or(1);
    let suffix = usize::try_from(1 - lowest + depth).unwrap_or(0);
    let mut out = Vec::new();
    encode(&mut out, &vec![Operation::new("q", vec![]); prefix])?;
    let body = rewrite(program, edits)?;
    if !body.is_empty() {
        out.push(b'\n');
        out.extend(body);
    }
    let mut tail = vec![Operation::new("Q", vec![]); suffix];
    for r in rects {
        let re = [r.x0, r.y0, r.width(), r.height()].map(number).to_vec();
        tail.extend([
            Operation::new("q", vec![]),
            Operation::new("g", vec![Object::Integer(0)]),
            Operation::new("re", re),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ]);
    }
    encode(&mut out, &tail)?;
    Ok(out)
}

/// Names of XObjects whose every page-level `Do` is deleted.
pub(crate) fn removed_xobjects(program: &Program, edits: &OpEdits) -> Vec<Vec<u8>> {
    let mut all_deleted: BTreeMap<&[u8], bool> = BTreeMap::new();
    for (i, op) in program.ops.iter().enumerate().filter(|(_, op)| op.operator == "Do") {
        if let Some(name) = op.operands.first().and_then(|o| o.as_name().ok()) {
            let deleted = edits.get(&i).is_some_and(|e| e.delete);
            *all_deleted.entry(name).or_insert(true) &= deleted;
        }
    }
    all_deleted.into_iter().filter(|&(_, all)| all).map(|(name, _)| name.to_vec()).collect()
}
