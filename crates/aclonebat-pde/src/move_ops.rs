//! Physical (true) edits of a page's content stream: replace, delete and move
//! operators in one rewrite pass.
//!
//! Dragging a box in Move Mode must move the bytes that place the text or
//! image, not merely paint something on top. This module decodes the page's
//! content stream once, collects the graphics/text state in front of every
//! operator, and then rewrites the stream with all requested edits applied.
//! All operator indices refer to the *original* decoded stream, so
//! replacements, deletions and moves can be mixed freely instead of being
//! applied in several rewriting passes whose indices would drift.
//!
//! * A targeted text-showing operator is wrapped as
//!   `Td(delta) op Td(-delta) [kern] TJ`. The trailing `Td` restores the line
//!   matrix, and the `TJ` adjustment re-applies the operator's glyph advance
//!   so following text on the same line keeps its position.
//! * A targeted `Do` (image/Form XObject) is wrapped as
//!   `q 1 0 0 1 delta cm Do Q`.
//! * A painted path moves by translating its construction coordinates.
//! * A deleted text-showing operator is emptied (keeping its advance) so the
//!   glyphs disappear without reflowing the rest of the line. Deleting any
//!   other operator removes it, and deleting a painting operator also drops
//!   its path-construction operators.
//!
//! Replacement text is encoded through the operator's font `/Encoding` and
//! `/ToUnicode`; text the font cannot show fails with
//! [`PdeError::Unencodable`] instead of writing garbage bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use aclonebat_cos::CosDocument;
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Object, StringFormat};

use crate::font::{FontInfo, FontResolver, kern_advance, string_advance};
use crate::{
    IDENTITY, PdeError, mul_matrix, obj_as_f32, operands_as_matrix, page_resources, translation,
};

/// Deltas (in PDF user space units) at or below this size are no-ops.
const MIN_DELTA: f32 = 0.01;

/// Advances below this size (in text space) need no restoring operator.
const MIN_ADVANCE: f32 = 0.001;

/// One batch of content-stream edits for a single page.
///
/// Every operator index refers to the original decoded content stream, as
/// reported in [`crate::TextRun::op_index`], [`crate::ImagePlacement::op_index`]
/// and [`crate::PathElement::op_index`]. A deletion wins over a replacement and
/// over a move of the same operator; a replacement and a move are applied
/// together.
#[derive(Debug, Clone, Default)]
pub struct PageOpEdits {
    /// `(operator indices, new text)`. One entry describes one line: the text
    /// is distributed over the listed operators in proportion to the amount
    /// of text each of them showed originally, snapping splits to word
    /// boundaries. A single-index entry replaces that operator's text outright.
    pub replacements: Vec<(Vec<usize>, String)>,
    /// Operators to remove. Text-showing operators are emptied instead of
    /// erased so the rest of their line does not reflow.
    pub deletions: Vec<usize>,
    /// `(operator indices, dx, dy)` translations in PDF user space.
    pub moves: Vec<(Vec<usize>, f32, f32)>,
}

/// Result of one rewrite pass.
#[derive(Debug)]
pub(crate) struct EditOutcome {
    pub(crate) replaced: usize,
    pub(crate) moved: usize,
    /// Human-readable notes about requested edits that could not be applied.
    pub(crate) diagnostics: Vec<String>,
}

/// Snapshot of the graphics/text state in front of one operator.
#[derive(Debug, Clone)]
struct OpState {
    in_text: bool,
    font: Option<Arc<FontInfo>>,
    font_name: String,
    font_size: f32,
    h_scale: f32,
    char_spacing: f32,
    word_spacing: f32,
    /// CTM before the operator.
    ctm: [f32; 6],
    /// Text matrix before the operator.
    text_matrix: [f32; 6],
    /// First path-construction operator of the path pending before this
    /// operator, used to delete whole paths.
    first_path_op: Option<usize>,
}

impl OpState {
    fn font(&self) -> Arc<FontInfo> {
        self.font
            .clone()
            .unwrap_or_else(|| Arc::new(FontInfo::unknown(&self.font_name)))
    }
}

/// Mutable state used to walk the original stream while collecting
/// [`OpState`]s.
#[derive(Debug, Clone)]
struct PageState {
    ctm: [f32; 6],
    text_matrix: [f32; 6],
    line_matrix: [f32; 6],
    font: Option<Arc<FontInfo>>,
    font_name: String,
    font_size: f32,
    leading: f32,
    char_spacing: f32,
    word_spacing: f32,
    h_scale: f32,
    in_text: bool,
    first_path_op: Option<usize>,
}

impl PageState {
    fn new() -> Self {
        Self {
            ctm: IDENTITY,
            text_matrix: IDENTITY,
            line_matrix: IDENTITY,
            font: None,
            font_name: String::new(),
            font_size: 12.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            in_text: false,
            first_path_op: None,
        }
    }

    fn snapshot(&self) -> OpState {
        OpState {
            in_text: self.in_text,
            font: self.font.clone(),
            font_name: self.font_name.clone(),
            font_size: self.font_size,
            h_scale: self.h_scale,
            char_spacing: self.char_spacing,
            word_spacing: self.word_spacing,
            ctm: self.ctm,
            text_matrix: self.text_matrix,
            first_path_op: self.first_path_op,
        }
    }

    /// Restores the graphics state saved by `q`. Text and line matrices are
    /// not part of the graphics state and must survive.
    fn restore(&mut self, saved: PageState) {
        let first_path_op = self.first_path_op;
        let text_matrix = self.text_matrix;
        let line_matrix = self.line_matrix;
        *self = saved;
        self.first_path_op = first_path_op;
        self.text_matrix = text_matrix;
        self.line_matrix = line_matrix;
    }

    fn set_line(&mut self, m: [f32; 6]) {
        self.line_matrix = m;
        self.text_matrix = m;
    }

    fn next_line(&mut self) {
        self.set_line(mul_matrix(translation(0.0, -self.leading), self.line_matrix));
    }

    fn apply<'a>(
        &mut self,
        index: usize,
        op: &Operation,
        resources: Option<&'a Dictionary>,
        fonts: &mut FontResolver<'a>,
    ) {
        let operands = op.operands.as_slice();
        let num = |i: usize| operands.get(i).and_then(obj_as_f32);
        match op.operator.as_str() {
            "cm" => {
                if let Some(m) = operands_as_matrix(operands) {
                    self.ctm = mul_matrix(m, self.ctm);
                }
            }
            "BT" => {
                self.in_text = true;
                self.set_line(IDENTITY);
            }
            "ET" => self.in_text = false,
            "Tf" => {
                if let Some(Ok(name)) = operands.first().map(Object::as_name) {
                    self.font_name = String::from_utf8_lossy(name).into_owned();
                    self.font = fonts.resolve(resources, name);
                }
                if let Some(size) = num(1) {
                    self.font_size = size;
                }
            }
            "TL" => self.leading = num(0).unwrap_or(self.leading),
            "Tc" => self.char_spacing = num(0).unwrap_or(self.char_spacing),
            "Tw" => self.word_spacing = num(0).unwrap_or(self.word_spacing),
            "Tz" => self.h_scale = num(0).map_or(self.h_scale, |tz| tz / 100.0),
            "Tm" => {
                if let Some(m) = operands_as_matrix(operands) {
                    self.set_line(m);
                }
            }
            "Td" | "TD" => {
                if let (Some(tx), Some(ty)) = (num(0), num(1)) {
                    if op.operator == "TD" {
                        self.leading = -ty;
                    }
                    self.set_line(mul_matrix(translation(tx, ty), self.line_matrix));
                }
            }
            "T*" => self.next_line(),
            "'" | "\"" => {
                if op.operator == "\"" {
                    self.word_spacing = num(0).unwrap_or(self.word_spacing);
                    self.char_spacing = num(1).unwrap_or(self.char_spacing);
                }
                self.next_line();
            }
            "m" | "l" | "c" | "v" | "y" | "h" | "re" => {
                self.first_path_op.get_or_insert(index);
            }
            "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" => {
                self.first_path_op = None;
            }
            _ => {}
        }
    }
}

fn is_text_show(operator: &str) -> bool {
    matches!(operator, "Tj" | "TJ" | "'" | "\"")
}

fn is_path_paint(operator: &str) -> bool {
    matches!(
        operator,
        "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n"
    )
}

/// Applies replacements, deletions and moves to one page in a single rewrite
/// pass and returns notes about the edits that could not be applied (an empty
/// list means everything was applied).
///
/// The content stream is only rewritten when at least one edit takes effect.
/// Text that the target font cannot encode aborts the whole batch with
/// [`PdeError::Unencodable`] before anything is written.
pub fn apply_page_op_edits(
    doc: &mut CosDocument,
    page_number: u32,
    edits: &PageOpEdits,
) -> Result<Vec<String>, PdeError> {
    Ok(apply_edits(doc, page_number, edits)?.diagnostics)
}

/// Moves operators of one page by fixed page-space deltas.
///
/// `moves` pairs content-stream operator indices — as reported in
/// [`crate::TextRun::op_index`] / [`crate::ImagePlacement::op_index`] — with a
/// translation in PDF user space. All indices of one entry share that delta;
/// an index listed twice keeps its last delta. Entries whose delta is
/// negligible on both axes are skipped, as are indices that do not identify
/// a text-showing operator, a painted path or a `Do` operator. If no
/// operator is moved the content stream is not rewritten.
///
/// Returns the number of moved operators.
pub fn move_page_ops(
    doc: &mut CosDocument,
    page_number: u32,
    moves: &[(Vec<usize>, f32, f32)],
) -> Result<usize, PdeError> {
    let edits = PageOpEdits {
        moves: moves.to_vec(),
        ..PageOpEdits::default()
    };
    Ok(apply_edits(doc, page_number, &edits)?.moved)
}

/// Replaces the text of selected text-showing operators (one operator per
/// entry), encoding the new text through the operator's font.
///
/// `replacements` maps a content-stream operator index (as reported in
/// [`crate::TextRun::op_index`]) to the new text. A `Tj` operand becomes a
/// single string, a `TJ` operand a one-element array (dropping its kerning)
/// and a `"` keeps its word/character-spacing operands. Every other operator —
/// and any index that does not identify a text-showing operator — is left
/// untouched and is not counted. If an index appears more than once the last
/// replacement wins. Returns the number of replaced operators.
pub fn rewrite_page_text_ops(
    doc: &mut CosDocument,
    page_number: u32,
    replacements: &[(usize, String)],
) -> Result<usize, PdeError> {
    // If an index appears more than once, the last replacement wins.
    let by_index: BTreeMap<usize, &String> = replacements
        .iter()
        .map(|(op_index, text)| (*op_index, text))
        .collect();
    let edits = PageOpEdits {
        replacements: by_index
            .into_iter()
            .map(|(op_index, text)| (vec![op_index], text.clone()))
            .collect(),
        ..PageOpEdits::default()
    };
    Ok(apply_edits(doc, page_number, &edits)?.replaced)
}

/// Runs the edits and reports what was applied.
pub(crate) fn apply_edits(
    doc: &mut CosDocument,
    page_number: u32,
    edits: &PageOpEdits,
) -> Result<EditOutcome, PdeError> {
    let prepared = PreparedPage::load(doc, page_number)?;
    let (outcome, content) = prepared.rewrite(edits)?;
    if let Some(encoded) = content {
        let page_id = doc.page_id(page_number)?;
        doc.inner_mut().change_page_content(page_id, encoded)?;
    }
    Ok(outcome)
}

/// Original operations and their graphics state, shared by previews of
/// successive edits. Every edit still addresses the pristine stream.
pub struct PreparedPage {
    operations: Vec<Operation>,
    states: Vec<OpState>,
}

impl PreparedPage {
    pub fn load(doc: &CosDocument, page_number: u32) -> Result<Self, PdeError> {
        let page_id = doc.page_id(page_number)?;
        let raw_content = doc.inner().get_page_content(page_id)?;
        let operations = Content::decode(&raw_content)?.operations;
        Ok(Self::new(
            doc,
            page_id,
            operations,
            &mut crate::FontCache::default(),
        ))
    }

    pub(crate) fn new(
        doc: &CosDocument,
        page_id: lopdf::ObjectId,
        operations: Vec<Operation>,
        cache: &mut crate::FontCache,
    ) -> Self {
        // Collect the state in front of every operator of the original stream.
        let states = {
            let resources = page_resources(doc.inner(), page_id);
            let mut fonts = FontResolver::new(doc.inner(), cache);
            let mut state = PageState::new();
            let mut stack: Vec<PageState> = Vec::new();
            let mut states = Vec::with_capacity(operations.len());
            for (index, op) in operations.iter().enumerate() {
                states.push(state.snapshot());
                match op.operator.as_str() {
                    "q" => stack.push(state.clone()),
                    "Q" => {
                        if let Some(saved) = stack.pop() {
                            state.restore(saved);
                        }
                    }
                    _ => state.apply(index, op, resources, &mut fonts),
                }
            }
            states
        };

        Self { operations, states }
    }

    /// Use the same per-operator text distribution as write-back. A mixed
    /// font block can contain a character unavailable in its target run.
    pub fn validate_replacements(&self, edits: &PageOpEdits) -> Result<(), PdeError> {
        let replacements =
            resolve_replacements(&self.operations, &self.states, edits, &mut Vec::new());
        for (index, text) in replacements {
            encode_text(&self.states[index].font(), &text)?;
        }
        Ok(())
    }

    pub fn preview_content(&self, edits: &PageOpEdits) -> Result<Option<Vec<u8>>, PdeError> {
        Ok(self.rewrite(edits)?.1)
    }

    fn rewrite(&self, edits: &PageOpEdits) -> Result<(EditOutcome, Option<Vec<u8>>), PdeError> {
        let Self { operations, states } = self;
        let mut diagnostics = Vec::new();
        let mut replacement_text =
            resolve_replacements(operations, states, edits, &mut diagnostics);
        let deletions = resolve_deletions(operations, states, edits, &mut diagnostics);
        let moves = resolve_moves(operations, states, edits, &mut diagnostics);

        let mut encoded = Vec::new();
        let mut unchanged = 0;
        let mut output = Vec::new();
        let mut replaced = 0usize;
        let mut moved = 0usize;

        for (index, original) in operations.iter().enumerate() {
            if !moves.contains_key(&index)
                && !replacement_text.contains_key(&index)
                && !deletions.skip.contains(&index)
                && !deletions.text.contains(&index)
            {
                continue;
            }
            // Encode untouched slices directly, without cloning every operand.
            append_operations(&mut encoded, &output)?;
            output.clear();
            append_operations(&mut encoded, &operations[unchanged..index])?;
            unchanged = index + 1;
            let mut op = original.clone();
            if deletions.skip.contains(&index) {
                continue;
            }
            let state = &states[index];
            let delta = moves.get(&index).copied();
            if is_text_show(&op.operator) {
                // A deletion wins: the replacement is reported as ignored below.
                let emitted = if deletions.text.contains(&index) {
                    with_text(&op, Vec::new(), false)
                } else if let Some(text) = replacement_text.remove(&index) {
                    let font = state.font();
                    let encoded = encode_text(&font, &text)?;
                    replaced += 1;
                    with_text(&op, encoded, font.is_two_byte())
                } else {
                    op
                };
                match delta {
                    Some((dx, dy)) => {
                        let (tx, ty) =
                            to_local_delta(mul_matrix(state.text_matrix, state.ctm), dx, dy);
                        let advance = shown_advance(&emitted, state);
                        output.push(td_op(tx, ty));
                        output.push(emitted);
                        append_restore(
                            &mut output,
                            advance,
                            tx,
                            ty,
                            state.font_size,
                            state.h_scale,
                        );
                        moved += 1;
                    }
                    None => output.push(emitted),
                }
                continue;
            }
            match delta {
                Some((dx, dy)) if op.operator == "Do" => {
                    let (tx, ty) = to_local_delta(state.ctm, dx, dy);
                    output.push(Operation::new("q", vec![]));
                    output.push(cm_op(tx, ty));
                    output.push(op);
                    output.push(Operation::new("Q", vec![]));
                    moved += 1;
                }
                Some((dx, dy)) => {
                    // Translate construction points in their own CTM. Rectangle
                    // width and height are lengths, so only move its origin.
                    let (tx, ty) = to_local_delta(state.ctm, dx, dy);
                    let count = if op.operator == "re" {
                        2
                    } else {
                        op.operands.len()
                    };
                    let offsets = [tx, ty].into_iter().cycle();
                    for (operand, delta) in op.operands.iter_mut().take(count).zip(offsets) {
                        *operand = Object::Real(operand.as_float()? + delta);
                    }
                    output.push(op);
                    moved += 1;
                }
                None => output.push(op),
            }
        }

        // Anything left over targeted an operator that was deleted.
        for index in replacement_text.keys() {
            diagnostics.push(format!(
                "replacement ignored: operator {index} was deleted and cannot be replaced"
            ));
        }

        let content = if replaced > 0 || moved > 0 || deletions.applied > 0 {
            append_operations(&mut encoded, &output)?;
            append_operations(&mut encoded, &operations[unchanged..])?;
            Some(encoded)
        } else {
            None
        };
        Ok((
            EditOutcome {
                replaced,
                moved,
                diagnostics,
            },
            content,
        ))
    }
}

fn append_operations(bytes: &mut Vec<u8>, operations: &[Operation]) -> Result<(), PdeError> {
    if !operations.is_empty() {
        if !bytes.is_empty() {
            bytes.push(b'\n');
        }
        bytes.extend(Content { operations }.encode()?);
    }
    Ok(())
}

/// Deletion targets: whole operator indices to skip, text-showing operators
/// to empty, and how many deletions took effect.
#[derive(Debug, Default)]
struct Deletions {
    skip: BTreeSet<usize>,
    text: BTreeSet<usize>,
    applied: usize,
}

fn resolve_replacements(
    operations: &[Operation],
    states: &[OpState],
    edits: &PageOpEdits,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<usize, String> {
    let mut replacement_text = BTreeMap::new();
    for (indices, text) in &edits.replacements {
        let targets: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|index| {
                operations
                    .get(*index)
                    .is_some_and(|op| is_text_show(&op.operator))
            })
            .collect();
        let ignored = indices.len() - targets.len();
        if ignored > 0 {
            diagnostics.push(format!(
                "replacement ignored {ignored} operator(s): not text-showing"
            ));
        }
        if targets.is_empty() {
            continue;
        }
        let weights: Vec<usize> = targets
            .iter()
            .map(|index| shown_len(&operations[*index], &states[*index].font()))
            .collect();
        let chunks = distribute_text(text, &weights);
        for (index, chunk) in targets.into_iter().zip(chunks) {
            replacement_text.insert(index, chunk);
        }
    }
    replacement_text
}

fn resolve_deletions(
    operations: &[Operation],
    states: &[OpState],
    edits: &PageOpEdits,
    diagnostics: &mut Vec<String>,
) -> Deletions {
    let mut deletions = Deletions::default();
    for &index in &edits.deletions {
        match operations.get(index) {
            None => diagnostics.push(format!("deletion ignored: operator {index} out of range")),
            Some(op) if is_text_show(&op.operator) => {
                deletions.text.insert(index);
                deletions.applied += 1;
            }
            Some(op) if is_path_paint(&op.operator) => {
                let first = states[index].first_path_op.unwrap_or(index);
                for target in first..=index {
                    deletions.skip.insert(target);
                }
                deletions.applied += 1;
            }
            Some(_) => {
                deletions.skip.insert(index);
                deletions.applied += 1;
            }
        }
    }
    deletions
}

fn resolve_moves(
    operations: &[Operation],
    states: &[OpState],
    edits: &PageOpEdits,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<usize, (f32, f32)> {
    let mut moves = BTreeMap::new();
    for (indices, dx, dy) in &edits.moves {
        if dx.abs() < MIN_DELTA && dy.abs() < MIN_DELTA {
            continue;
        }
        for &index in indices {
            let Some(op) = operations.get(index) else {
                diagnostics.push(format!("move ignored: operator {index} out of range"));
                continue;
            };
            let state = &states[index];
            if is_path_paint(&op.operator)
                && op.operator != "n"
                && let Some(first) = state.first_path_op
            {
                for (offset, part) in operations[first..index].iter().enumerate() {
                    if matches!(part.operator.as_str(), "m" | "l" | "c" | "v" | "y" | "re") {
                        moves.insert(first + offset, (*dx, *dy));
                    }
                }
                continue;
            }
            let movable = if state.in_text {
                is_text_show(&op.operator)
            } else {
                op.operator == "Do"
            };
            if movable {
                moves.insert(index, (*dx, *dy));
            } else {
                diagnostics.push(format!(
                    "move ignored: operator {index} is not a movable text, path or Do operator"
                ));
            }
        }
    }
    moves
}

/// Builds a copy of a text-showing operator with new string bytes.
fn with_text(op: &Operation, bytes: Vec<u8>, hex: bool) -> Operation {
    let string = if hex {
        Object::String(bytes, StringFormat::Hexadecimal)
    } else {
        Object::String(bytes, StringFormat::Literal)
    };
    let mut operands = op.operands.clone();
    match op.operator.as_str() {
        "Tj" | "'" => operands = vec![string],
        "TJ" => operands = vec![Object::Array(vec![string])],
        "\"" => match operands.last_mut() {
            Some(last) => *last = string,
            None => operands.push(string),
        },
        _ => {}
    }
    Operation::new(op.operator.as_str(), operands)
}

fn encode_text(font: &FontInfo, text: &str) -> Result<Vec<u8>, PdeError> {
    font.encode(text)
        .map_err(|ch| PdeError::Unencodable {
            font: font.name.clone(),
            ch,
        })
}

/// Number of characters the operator showed, used to weight the distribution
/// of replacement text over several operators.
fn shown_len(op: &Operation, font: &FontInfo) -> usize {
    let mut len = 0;
    match op.operator.as_str() {
        "TJ" => {
            if let Some(Object::Array(items)) = op.operands.last() {
                for item in items {
                    if let Ok(bytes) = item.as_str() {
                        len += font.decode(bytes).chars().count();
                    }
                }
            }
        }
        _ => {
            if let Some(bytes) = op.operands.last().and_then(|o| o.as_str().ok()) {
                len += font.decode(bytes).chars().count();
            }
        }
    }
    len
}

/// Horizontal text-space advance the operator performs when it is shown.
fn shown_advance(op: &Operation, state: &OpState) -> f32 {
    let font = state.font();
    let advance_of = |bytes: &[u8]| {
        string_advance(
            &font,
            bytes,
            state.font_size,
            state.char_spacing,
            state.word_spacing,
            state.h_scale,
        )
    };
    let mut advance = 0.0;
    match op.operator.as_str() {
        "TJ" => {
            if let Some(Object::Array(items)) = op.operands.last() {
                for item in items {
                    match item {
                        Object::String(bytes, _) => advance += advance_of(bytes),
                        other => {
                            if let Some(kern) = obj_as_f32(other) {
                                advance += kern_advance(kern, state.font_size, state.h_scale);
                            }
                        }
                    }
                }
            }
        }
        _ => {
            if let Some(Object::String(bytes, _)) = op.operands.last() {
                advance += advance_of(bytes);
            }
        }
    }
    advance
}

/// Splits `text` into `weights.len()` chunks proportional to `weights`
/// (the original text length of each operator).
///
/// Splits snap to word boundaries — the position right after a run of
/// whitespace — so no word is cut in half. When the text has no whitespace at
/// all, the proportional character position is used. Concatenating the chunks
/// always reproduces `text`.
fn distribute_text(text: &str, weights: &[usize]) -> Vec<String> {
    match weights.len() {
        0 => return Vec::new(),
        1 => return vec![text.to_owned()],
        _ => {}
    }
    let chars: Vec<char> = text.chars().collect();
    let total: usize = weights.iter().sum();
    if total == 0 {
        // Nothing to scale by: keep the text in the first operator.
        let mut chunks = vec![String::new(); weights.len()];
        chunks[0] = text.to_owned();
        return chunks;
    }
    let boundaries = word_boundaries(&chars);
    let mut chunks = Vec::with_capacity(weights.len());
    let mut start = 0usize;
    let mut cursor = 0usize;
    let mut consumed = 0usize;
    for (position, &weight) in weights.iter().enumerate() {
        consumed += weight;
        if position + 1 == weights.len() {
            chunks.push(chars[start..].iter().collect());
            break;
        }
        let target = chars.len() * consumed / total;
        let mut best = start;
        let mut best_distance = usize::MAX;
        for (index, &boundary) in boundaries.iter().enumerate().skip(cursor) {
            if boundary <= start {
                continue;
            }
            let distance = boundary.abs_diff(target);
            if distance < best_distance {
                best_distance = distance;
                best = boundary;
                cursor = index;
            } else if boundary > target {
                break;
            }
        }
        chunks.push(chars[start..best].iter().collect());
        start = best;
    }
    chunks
}

/// Candidate split positions: the start, the end, and every position right
/// after a run of whitespace. Text without whitespace can be split anywhere.
fn word_boundaries(chars: &[char]) -> Vec<usize> {
    if !chars.iter().any(|c| c.is_whitespace()) {
        return (0..=chars.len()).collect();
    }
    let mut boundaries: Vec<usize> = std::iter::once(0)
        .chain(
            (1..chars.len())
                .filter(|&index| chars[index - 1].is_whitespace() && !chars[index].is_whitespace()),
        )
        .chain(std::iter::once(chars.len()))
        .collect();
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
}

/// Appends the operators that restore the text state after a moved
/// text-showing operator.
///
/// `Td(-tx, -ty)` puts the line matrix back where it was, which also resets
/// the text matrix and would drop the glyph advance. A `TJ` adjustment adds
/// that advance back, so following text on the same line keeps its position.
fn append_restore(
    output: &mut Vec<Operation>,
    advance: f32,
    tx: f32,
    ty: f32,
    font_size: f32,
    h_scale: f32,
) {
    let scale = font_size * h_scale;
    let needs_advance = advance.abs() >= MIN_ADVANCE;
    if needs_advance && scale.abs() < 1e-6 {
        // No font size or horizontal scale to express a TJ adjustment: fold
        // the advance into the restore instead.
        output.push(td_op(advance - tx, -ty));
        return;
    }
    output.push(td_op(-tx, -ty));
    if needs_advance {
        output.push(Operation::new(
            "TJ",
            vec![Object::Array(vec![Object::Real(
                -advance * 1000.0 / scale,
            )])],
        ));
    }
}

/// Builds a `tx ty Td` text-positioning operator.
fn td_op(tx: f32, ty: f32) -> Operation {
    Operation::new("Td", vec![number_object(tx), number_object(ty)])
}

/// Builds a `1 0 0 1 tx ty cm` translation operator.
fn cm_op(tx: f32, ty: f32) -> Operation {
    Operation::new(
        "cm",
        vec![
            Object::Integer(1),
            Object::Integer(0),
            Object::Integer(0),
            Object::Integer(1),
            number_object(tx),
            number_object(ty),
        ],
    )
}

/// Encodes a number, preferring integers for whole values.
fn number_object(value: f32) -> Object {
    if value.is_finite()
        && value.fract() == 0.0
        && value >= i32::MIN as f32
        && value <= i32::MAX as f32
    {
        Object::Integer(value as i64)
    } else {
        Object::Real(value)
    }
}

/// Expresses the page-space translation `(dx, dy)` in the space that `m`
/// maps from, i.e. solves `linear(m) * (tx, ty) = (dx, dy)`.
///
/// Falls back to the page-space delta for degenerate (non-invertible) matrices.
fn to_local_delta(m: [f32; 6], dx: f32, dy: f32) -> (f32, f32) {
    let det = m[0] * m[3] - m[1] * m[2];
    if det.abs() < 1e-6 {
        return (dx, dy);
    }
    ((m[3] * dx - m[2] * dy) / det, (m[0] * dy - m[1] * dx) / det)
}

#[cfg(test)]
mod tests {
    use lopdf::content::Operation;
    use lopdf::{Document, Stream, dictionary};

    use super::*;
    use crate::{PdeElement, PdePageContent, Rect, extract_page_pde};

    /// Serializes a one-page document with font `F1` and reloads it through
    /// [`CosDocument::from_bytes`] so tests exercise real PDF bytes.
    fn sample_doc(operations: Vec<Operation>, make_font: impl FnOnce() -> Dictionary) -> CosDocument {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(make_font());
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! { "F1" => font_id },
        });
        let content = Content { operations };
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            content.encode().expect("content should encode"),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        let pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        };
        doc.set_object(pages_id, pages);
        let catalog_id = doc.add_object(dictionary! {
            "Type" => "Catalog",
            "Pages" => pages_id,
        });
        doc.trailer.set("Root", catalog_id);

        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).expect("document should save");
        CosDocument::from_bytes(&bytes).expect("document should reload")
    }

    fn basic_font() -> Dictionary {
        dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        }
    }

    /// Helvetica-metric font that only declares widths for `A` and `B`.
    fn font_with_ab_widths() -> Dictionary {
        dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
            "FirstChar" => 65,
            "Widths" => vec![667.into(), 667.into()],
        }
    }

    /// Operator indices: 0 BT, 1 Tf, 2 Td, 3 Tj "Hello", 4 Td, 5 Tj "World", 6 ET.
    fn two_run_doc() -> CosDocument {
        sample_doc(
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello")]),
                Operation::new("Td", vec![0.into(), (-100).into()]),
                Operation::new("Tj", vec![Object::string_literal("World")]),
                Operation::new("ET", vec![]),
            ],
            basic_font,
        )
    }

    fn text_runs(page: &PdePageContent) -> Vec<crate::TextRun> {
        page.elements
            .iter()
            .filter_map(|element| match element {
                PdeElement::TextRun(run) => Some(run.clone()),
                PdeElement::Image(_) | PdeElement::Path(_) => None,
            })
            .collect()
    }

    fn decoded_operations(doc: &CosDocument) -> Vec<Operation> {
        let page_id = doc.page_id(1).expect("page 1 should exist");
        let raw = doc
            .inner()
            .get_page_content(page_id)
            .expect("content should decode");
        Content::decode(&raw).expect("content should decode").operations
    }

    fn operator_names(doc: &CosDocument) -> Vec<String> {
        decoded_operations(doc)
            .iter()
            .map(|op| op.operator.clone())
            .collect()
    }

    fn raw_content(doc: &CosDocument) -> Vec<u8> {
        let page_id = doc.page_id(1).expect("page 1 should exist");
        doc.inner()
            .get_page_content(page_id)
            .expect("content should decode")
    }

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.05,
            "expected {expected}, got {actual}"
        );
    }

    #[test]
    fn moving_one_text_op_shifts_only_that_run() {
        let mut doc = two_run_doc();
        let before = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&before);
        assert_eq!(runs.len(), 2);
        assert_close(runs[0].bbox.x0, 100.0);
        assert_close(runs[0].bbox.y0, 700.0);
        assert_close(runs[1].bbox.x0, 100.0);
        assert_close(runs[1].bbox.y0, 600.0);

        let moved =
            move_page_ops(&mut doc, 1, &[(vec![3], 50.0, -30.0)]).expect("move should succeed");
        assert_eq!(moved, 1);

        let after = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&after);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].text, "Hello");
        assert_close(runs[0].bbox.x0, 150.0);
        assert_close(runs[0].bbox.y0, 670.0);
        // The trailing `Td` restore keeps the second run exactly in place.
        assert_eq!(runs[1].text, "World");
        assert_close(runs[1].bbox.x0, 100.0);
        assert_close(runs[1].bbox.y0, 600.0);
    }

    #[test]
    fn moving_a_run_keeps_the_advance_of_the_next_run_on_the_line() {
        // 0 BT, 1 Tf, 2 Td, 3 Tj "AB", 4 Tj "CD", 5 ET — both runs share a line.
        let mut doc = sample_doc(
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("AB")]),
                Operation::new("Tj", vec![Object::string_literal("CD")]),
                Operation::new("ET", vec![]),
            ],
            font_with_ab_widths,
        );
        // Helvetica: "AB" is 0.667 + 0.667 em at 12pt = 16.0pt.
        let before = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        assert_close(before[1].bbox.x0, 116.0);

        move_page_ops(&mut doc, 1, &[(vec![3], 50.0, -30.0)]).expect("move should succeed");

        let after = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        assert_close(after[0].bbox.x0, 150.0);
        assert_close(after[0].bbox.y0, 670.0);
        // The second run keeps its own position, but its origin must still be
        // one "AB" width after the line origin: the restore may not reset the
        // text matrix onto it.
        assert_close(after[1].bbox.x0, 116.0);
        // The restore is a `Td` followed by a `TJ` adjustment, not a reset.
        assert_eq!(
            operator_names(&doc),
            vec!["BT", "Tf", "Td", "Td", "Tj", "Td", "TJ", "Tj", "ET"]
        );
    }

    #[test]
    fn moving_an_image_do_shifts_its_placement() {
        // Operator indices: 0 q, 1 cm, 2 Do, 3 Q. The placement CTM scales the
        // image by 120x90, so the wrapper must express the page-space delta in
        // that local space.
        let mut doc = sample_doc(
            vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "cm",
                    vec![
                        120.into(),
                        0.into(),
                        0.into(),
                        90.into(),
                        400.into(),
                        300.into(),
                    ],
                ),
                Operation::new("Do", vec!["Im1".into()]),
                Operation::new("Q", vec![]),
            ],
            basic_font,
        );

        let before = extract_page_pde(&doc, 1).expect("page should extract");
        let placement = match before.elements.as_slice() {
            [PdeElement::Image(placement)] => placement.clone(),
            other => panic!("expected exactly one image, got {other:?}"),
        };
        assert_eq!(placement.bbox, Rect::new(400.0, 300.0, 520.0, 390.0));

        let moved =
            move_page_ops(&mut doc, 1, &[(vec![2], 25.0, 40.0)]).expect("move should succeed");
        assert_eq!(moved, 1);

        let after = extract_page_pde(&doc, 1).expect("page should extract");
        let placement = match after.elements.as_slice() {
            [PdeElement::Image(placement)] => placement,
            other => panic!("expected exactly one image, got {other:?}"),
        };
        assert_close(placement.bbox.x0, 425.0);
        assert_close(placement.bbox.y0, 340.0);
    }

    #[test]
    fn untouched_or_unsupported_operators_are_not_rewritten() {
        let mut doc = two_run_doc();
        let replaced = move_page_ops(
            &mut doc,
            1,
            &[
                (vec![3], 0.0, 0.0),      // below MIN_DELTA
                (vec![2], 50.0, -30.0),   // Td is not a text-show operator
                (vec![6], 50.0, -30.0),   // ET is outside the supported set
                (vec![999], 50.0, -30.0), // out of range
            ],
        )
        .expect("move should succeed");
        assert_eq!(replaced, 0);

        assert_eq!(operator_names(&doc), vec!["BT", "Tf", "Td", "Tj", "Td", "Tj", "ET"]);
    }

    #[test]
    fn replacements_are_distributed_over_a_line_at_word_boundaries() {
        // 0 BT, 1 Tf, 2 Td, 3 Tj "Hello", 4 Tj "World", 5 ET.
        let mut doc = sample_doc(
            vec![
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Hello")]),
                Operation::new("Tj", vec![Object::string_literal("World")]),
                Operation::new("ET", vec![]),
            ],
            basic_font,
        );
        let diagnostics = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                replacements: vec![(vec![3, 4], "Hello brave new world".to_owned())],
                ..PageOpEdits::default()
            },
        )
        .expect("replacement should succeed");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let runs = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts.concat(), "Hello brave new world");
        assert_eq!(texts, vec!["Hello brave ", "new world"]);
    }

    #[test]
    fn deleting_text_empties_the_operator_without_reflowing_the_line() {
        let mut doc = two_run_doc();
        let before = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        let second_x = before[1].bbox.x0;

        let diagnostics = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                deletions: vec![3],
                ..PageOpEdits::default()
            },
        )
        .expect("deletion should succeed");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let after = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        let texts: Vec<&str> = after.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, vec!["World"]);
        assert_close(after[0].bbox.x0, second_x);
    }

    #[test]
    fn deleting_a_filled_rectangle_drops_its_construction_operators() {
        // 0 q, 1 re, 2 f, 3 Q, 4 BT, 5 Tf, 6 Td, 7 Tj, 8 ET.
        let mut doc = sample_doc(
            vec![
                Operation::new("q", vec![]),
                Operation::new(
                    "re",
                    vec![10.into(), 10.into(), 100.into(), 50.into()],
                ),
                Operation::new("f", vec![]),
                Operation::new("Q", vec![]),
                Operation::new("BT", vec![]),
                Operation::new("Tf", vec!["F1".into(), 12.into()]),
                Operation::new("Td", vec![100.into(), 700.into()]),
                Operation::new("Tj", vec![Object::string_literal("Keep")]),
                Operation::new("ET", vec![]),
            ],
            basic_font,
        );
        apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                deletions: vec![2],
                ..PageOpEdits::default()
            },
        )
        .expect("deletion should succeed");

        assert_eq!(operator_names(&doc), vec!["q", "Q", "BT", "Tf", "Td", "Tj", "ET"]);
        let page = extract_page_pde(&doc, 1).expect("page should extract");
        assert!(
            !page
                .elements
                .iter()
                .any(|e| matches!(e, PdeElement::Path(_)))
        );
    }

    #[test]
    fn a_deletion_wins_over_a_replacement_of_the_same_operator() {
        let mut doc = two_run_doc();
        let diagnostics = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                replacements: vec![(vec![3], "Gone".to_owned())],
                deletions: vec![3],
                moves: Vec::new(),
            },
        )
        .expect("edits should succeed");
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].contains("cannot be replaced"), "{diagnostics:?}");

        let runs = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, vec!["World"]);
    }

    #[test]
    fn mixed_edits_use_original_operator_indices() {
        let mut doc = two_run_doc();
        // Move the later run first in the batch: the earlier replacement must
        // not shift indices.
        let diagnostics = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                replacements: vec![(vec![3], "Hi".to_owned())],
                moves: vec![(vec![5], 20.0, 0.0)],
                ..PageOpEdits::default()
            },
        )
        .expect("edits should succeed");
        assert!(diagnostics.is_empty(), "{diagnostics:?}");

        let runs = text_runs(&extract_page_pde(&doc, 1).expect("page should extract"));
        assert_eq!(runs[0].text, "Hi");
        assert_close(runs[0].bbox.x0, 100.0);
        assert_eq!(runs[1].text, "World");
        assert_close(runs[1].bbox.x0, 120.0);
    }

    #[test]
    fn unencodable_replacement_is_reported_and_changes_nothing() {
        let mut doc = two_run_doc();
        let before = raw_content(&doc);
        let error = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                replacements: vec![(vec![3], "中".to_owned())],
                ..PageOpEdits::default()
            },
        )
        .expect_err("the WinAnsi font cannot encode CJK");
        assert!(matches!(error, PdeError::Unencodable { ref font, ch: '中' } if font == "F1"));
        assert_eq!(raw_content(&doc), before);
    }

    #[test]
    fn diagnostics_report_edits_that_target_the_wrong_operators() {
        let mut doc = two_run_doc();
        let diagnostics = apply_page_op_edits(
            &mut doc,
            1,
            &PageOpEdits {
                replacements: vec![(vec![2], "nope".to_owned())],
                deletions: vec![999],
                moves: vec![(vec![1], 10.0, 10.0)],
            },
        )
        .expect("edits should be reported, not applied");
        assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
        assert!(diagnostics.iter().any(|d| d.contains("deletion ignored")));
        assert!(diagnostics.iter().any(|d| d.contains("move ignored")));
    }

    #[test]
    fn distribute_text_preserves_the_text_and_respects_weights() {
        assert_eq!(distribute_text("abcdef", &[3, 3]), vec!["abc", "def"]);
        assert_eq!(distribute_text("", &[3, 3]), vec!["", ""]);
        assert_eq!(distribute_text("only", &[0]), vec!["only"]);
        assert_eq!(distribute_text("only", &[0, 0]), vec!["only", ""]);
        assert_eq!(
            distribute_text("one two three", &[1, 1, 1]),
            vec!["one ", "two ", "three"]
        );
        assert_eq!(
            distribute_text("Hello brave new world", &[5, 5]),
            vec!["Hello brave ", "new world"]
        );
        let chunks = distribute_text("a b c d", &[2, 1, 1]);
        assert_eq!(chunks.concat(), "a b c d");
    }
}
