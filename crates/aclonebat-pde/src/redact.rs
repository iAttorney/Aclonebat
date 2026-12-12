//! Physical (true) redaction of a page's content stream.
//!
//! Unlike drawing a black box over still-present text, this module excises
//! the sensitive content itself before the stream is re-encoded:
//!
//! - targeted text-showing operators get empty string operands;
//! - `Do` operators painting an image that intersects a redaction rectangle
//!   are removed;
//! - the page-level `Do` of a Form XObject is removed (the whole form,
//!   which is conservative but guarantees nothing inside it survives) when
//!   any element drawn inside it intersects a rectangle or any of its text
//!   matches a redaction pattern;
//! - vector paths lying *fully* inside a redaction rectangle are removed.
//!   Paths that only partially intersect a rectangle are kept on purpose:
//!   the black box covers the intersecting part and the rest is not
//!   sensitive. Clipping paths (`W … n`) are never removed;
//! - inline images (`BI … ID … EI`) intersecting a rectangle are removed
//!   when the content parser exposes them as operations. lopdf 0.34 has no
//!   dedicated inline-image support, so binary inline data usually fails to
//!   decode and the redaction errors out instead of silently leaking.
//!
//! The remaining original operators are then wrapped in a balanced
//! `q … Q` block and black filled rectangles are appended in the restored
//! initial graphics state, purely as the visual marker.
//!
//! Limitation: removing a form's `Do` leaves the Form XObject stream itself
//! in the document (it may be shared with other pages); its bytes only
//! disappear from the file on a save that prunes unreferenced objects.

use std::collections::BTreeSet;

use aclonebat_cos::CosDocument;
use lopdf::Object;
use lopdf::content::{Content, Operation};
use serde::{Deserialize, Serialize};

use crate::{PdeElement, PdeError, PdePageContent, Rect, extract_page_pde};

/// Which page-level operators to physically remove, decided purely from an
/// extracted [`PdePageContent`] (see [`select_excisions`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExcisionSelection {
    /// Top-level text-showing operators whose text matches a pattern; their
    /// operands are emptied.
    pub text_ops: BTreeSet<usize>,
    /// Page-level `Do` operators of images intersecting a rectangle.
    pub image_do_ops: BTreeSet<usize>,
    /// Page-level `Do` operators of Form XObjects to remove whole, because
    /// an element inside intersects a rectangle or form text matches.
    pub form_do_ops: BTreeSet<usize>,
    /// Inclusive `first_op_index..=op_index` ranges of top-level paths that
    /// lie fully inside a redaction rectangle.
    pub path_ranges: Vec<(usize, usize)>,
}

/// Detailed outcome of [`redact_page_content_with_patterns`]. All indices
/// refer to the original (pre-redaction) content stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRedactionOutcome {
    /// Number of text-showing operators whose operands were emptied.
    pub excised_text_ops: usize,
    /// Removed `Do` operators (images and forms).
    pub removed_do_ops: Vec<usize>,
    /// Removed form `Do`s (subset of `removed_do_ops`) selected because of
    /// content drawn inside the form.
    pub removed_form_ops: Vec<usize>,
    /// Every removed path-construction/painting operator.
    pub removed_path_ops: Vec<usize>,
    /// Every removed inline-image operator (`BI` ..= `EI`).
    pub removed_inline_image_ops: Vec<usize>,
    /// Requested or selected operator indices that were out of range (or
    /// formed an invalid range) and were skipped.
    pub skipped_op_indices: Vec<usize>,
}

impl PageRedactionOutcome {
    /// Total number of operators physically excised or removed.
    pub fn total_ops(&self) -> usize {
        self.excised_text_ops
            + self.removed_do_ops.len()
            + self.removed_path_ops.len()
            + self.removed_inline_image_ops.len()
    }
}

/// Decides which operators to remove from `page` for the given redaction
/// `rects` and case-insensitive `patterns` (empty patterns are ignored).
///
/// - a top-level `Image` intersecting a rect selects its `Do`;
/// - any element with `in_form == true` intersecting a rect, or a form text
///   run matching a pattern, selects the page-level `Do` of its form;
/// - a top-level text run matching a pattern selects its text operator;
/// - a top-level path fully inside a rect selects its operator range.
pub fn select_excisions(
    page: &PdePageContent,
    rects: &[Rect],
    patterns: &[String],
) -> ExcisionSelection {
    let lowered: Vec<String> = patterns
        .iter()
        .filter(|p| !p.is_empty())
        .map(|p| p.to_lowercase())
        .collect();
    let hits = |bbox: &Rect| rects.iter().any(|r| intersects(r, bbox));
    let matches = |text: &str| {
        let text = text.to_lowercase();
        lowered.iter().any(|p| text.contains(p.as_str()))
    };

    let mut selection = ExcisionSelection::default();
    for element in &page.elements {
        match element {
            PdeElement::TextRun(run) if run.in_form => {
                if hits(&run.bbox) || matches(&run.text) {
                    selection.form_do_ops.insert(run.op_index);
                }
            }
            PdeElement::TextRun(run) => {
                if matches(&run.text) {
                    selection.text_ops.insert(run.op_index);
                }
            }
            PdeElement::Image(image) if image.in_form => {
                if hits(&image.bbox) {
                    selection.form_do_ops.insert(image.op_index);
                }
            }
            PdeElement::Image(image) => {
                if hits(&image.bbox) {
                    selection.image_do_ops.insert(image.op_index);
                }
            }
            PdeElement::Path(path) if path.in_form => {
                if hits(&path.bbox) {
                    selection.form_do_ops.insert(path.op_index);
                }
            }
            PdeElement::Path(path) => {
                if path.first_op_index <= path.op_index
                    && rects.iter().any(|r| contains(r, &path.bbox))
                {
                    selection
                        .path_ranges
                        .push((path.first_op_index, path.op_index));
                }
            }
        }
    }
    selection
}

/// Physically redacts a page; equivalent to
/// [`redact_page_content_with_patterns`] with no patterns.
///
/// Returns the total number of operators excised or removed
/// ([`PageRedactionOutcome::total_ops`]).
pub fn redact_page_content(
    doc: &mut CosDocument,
    page_number: u32,
    op_indices: &[usize],
    rects: &[Rect],
    label: Option<&str>,
) -> Result<usize, PdeError> {
    redact_page_content_with_patterns(doc, page_number, op_indices, rects, &[], label)
        .map(|outcome| outcome.total_ops())
}

/// Physically redacts a page.
///
/// Decodes the page's `/Contents` stream and:
/// - for every index in `op_indices` that is a text-showing operator
///   (`Tj`, `TJ`, `'` or `"`) replaces its string operands with empty ones
///   (`""`, or `[]` for `TJ`; for `"` the spacing operands are preserved);
///   a targeted `Do` is removed; other targeted operators are ignored;
///   duplicates count once and out-of-range indices are skipped and
///   reported in [`PageRedactionOutcome::skipped_op_indices`];
/// - re-extracts the page PDE and applies [`select_excisions`] for `rects`
///   and `patterns` (images, forms, fully covered paths, matching text);
/// - removes intersecting inline images exposed as `BI`..`EI` operations;
/// - wraps the remaining original operators in a balanced `q … Q` block (so
///   an unbalanced original `q`/`cm` cannot transform the boxes) and appends
///   one `q 0 g x y w h re f Q` sequence per rectangle.
///
/// If nothing is removed and `rects` is empty the stream is left untouched.
///
/// `label` is accepted for caller convenience and intentionally not drawn:
/// no font is guaranteed to be available on the page. Passing `Some(label)`
/// never fails.
pub fn redact_page_content_with_patterns(
    doc: &mut CosDocument,
    page_number: u32,
    op_indices: &[usize],
    rects: &[Rect],
    patterns: &[String],
    label: Option<&str>,
) -> Result<PageRedactionOutcome, PdeError> {
    // Deliberately unused: see the doc comment above.
    let _ = label;

    let page = extract_page_pde(doc, page_number)?;
    let selection = select_excisions(&page, rects, patterns);

    let page_id = doc.page_id(page_number)?;
    let raw_content = doc.inner().get_page_content(page_id)?;
    let content = Content::decode(&raw_content)?;

    let (operations, outcome) = apply_redaction(content.operations, op_indices, &selection, rects);
    if outcome.total_ops() == 0 && rects.is_empty() {
        return Ok(outcome);
    }

    let encoded = Content { operations }.encode()?;
    doc.inner_mut().change_page_content(page_id, encoded)?;
    Ok(outcome)
}

/// Pure core of the redaction: rewrites `operations` according to the
/// requested `op_indices` and `selection`, then isolates the result and
/// appends the black boxes. Never panics on out-of-range indices.
fn apply_redaction(
    mut operations: Vec<Operation>,
    op_indices: &[usize],
    selection: &ExcisionSelection,
    rects: &[Rect],
) -> (Vec<Operation>, PageRedactionOutcome) {
    let op_count = operations.len();
    let mut outcome = PageRedactionOutcome::default();
    let mut skipped: BTreeSet<usize> = BTreeSet::new();
    let mut remove: BTreeSet<usize> = BTreeSet::new();
    let mut text_targets: BTreeSet<usize> = BTreeSet::new();

    for &index in op_indices.iter().chain(&selection.text_ops) {
        match operations.get(index) {
            None => {
                skipped.insert(index);
            }
            Some(op) if op.operator == "Do" => {
                remove.insert(index);
            }
            Some(_) => {
                text_targets.insert(index);
            }
        }
    }
    for &index in &text_targets {
        if empty_text_operands(&mut operations[index]) {
            outcome.excised_text_ops += 1;
        }
    }

    for &index in selection.image_do_ops.iter().chain(&selection.form_do_ops) {
        match operations.get(index) {
            None => {
                skipped.insert(index);
            }
            Some(op) if op.operator == "Do" => {
                remove.insert(index);
            }
            Some(_) => {}
        }
    }

    for &(first, last) in &selection.path_ranges {
        if first > last || last >= op_count {
            skipped.insert(last);
            continue;
        }
        let range = &operations[first..=last];
        let is_painted_path = range.iter().all(|op| is_path_operator(&op.operator))
            && is_painting_operator(&operations[last].operator);
        if is_painted_path {
            for index in first..=last {
                if remove.insert(index) {
                    outcome.removed_path_ops.push(index);
                }
            }
        }
    }

    for (first, last) in inline_images_hit(&operations, rects) {
        for index in first..=last {
            if remove.insert(index) {
                outcome.removed_inline_image_ops.push(index);
            }
        }
    }

    for &index in &remove {
        if operations[index].operator == "Do" {
            outcome.removed_do_ops.push(index);
            if selection.form_do_ops.contains(&index) {
                outcome.removed_form_ops.push(index);
            }
        }
    }
    outcome.skipped_op_indices = skipped.into_iter().collect();

    let kept: Vec<Operation> = operations
        .into_iter()
        .enumerate()
        .filter(|(index, _)| !remove.contains(index))
        .map(|(_, op)| op)
        .collect();

    if outcome.total_ops() == 0 && rects.is_empty() {
        return (kept, outcome);
    }
    (isolate_and_append_boxes(kept, rects), outcome)
}

/// Empties the string operand(s) of a text-showing operator. Returns
/// `false` (and leaves `op` untouched) for any other operator.
fn empty_text_operands(op: &mut Operation) -> bool {
    match op.operator.as_str() {
        "Tj" | "'" => op.operands = vec![Object::string_literal("")],
        "TJ" => op.operands = vec![Object::Array(vec![])],
        "\"" => {
            // `"` takes (word-spacing, char-spacing, string): empty only the
            // string slot so the operator keeps its arity.
            if let Some(last) = op.operands.last_mut() {
                *last = Object::string_literal("");
            } else {
                op.operands.push(Object::string_literal(""));
            }
        }
        _ => return false,
    }
    true
}

/// Wraps `ops` in enough `q`/`Q` to fully isolate them (covering stray `Q`s
/// that would underflow and unclosed trailing `q`s), then appends one black
/// box per rectangle in the restored initial graphics state.
fn isolate_and_append_boxes(ops: Vec<Operation>, rects: &[Rect]) -> Vec<Operation> {
    let mut depth: i64 = 0;
    let mut min_depth: i64 = 0;
    for op in &ops {
        match op.operator.as_str() {
            "q" => depth += 1,
            "Q" => {
                depth -= 1;
                min_depth = min_depth.min(depth);
            }
            _ => {}
        }
    }
    // `prefix` q's guarantee the original stream never pops below our base
    // state; `suffix` Q's return exactly to it.
    let prefix = (1 - min_depth) as usize;
    let suffix = (prefix as i64 + depth) as usize;

    let mut out = Vec::with_capacity(ops.len() + prefix + suffix + rects.len() * 5);
    out.extend((0..prefix).map(|_| Operation::new("q", vec![])));
    out.extend(ops);
    out.extend((0..suffix).map(|_| Operation::new("Q", vec![])));
    for rect in rects {
        push_black_rect(&mut out, rect);
    }
    out
}

/// Appends one `q 0 g x y w h re f Q` sequence painting `rect` black.
fn push_black_rect(ops: &mut Vec<Operation>, rect: &Rect) {
    let x = rect.x0.min(rect.x1);
    let y = rect.y0.min(rect.y1);
    let w = (rect.x1 - rect.x0).abs();
    let h = (rect.y1 - rect.y0).abs();
    ops.push(Operation::new("q", vec![]));
    ops.push(Operation::new("g", vec![Object::Integer(0)]));
    ops.push(Operation::new(
        "re",
        vec![
            number_object(x),
            number_object(y),
            number_object(w),
            number_object(h),
        ],
    ));
    ops.push(Operation::new("f", vec![]));
    ops.push(Operation::new("Q", vec![]));
}

/// Finds `BI` ..= `EI` operation ranges whose unit square under the current
/// transformation matrix intersects any of `rects`.
fn inline_images_hit(operations: &[Operation], rects: &[Rect]) -> Vec<(usize, usize)> {
    const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    if rects.is_empty() {
        return Vec::new();
    }
    let mut ctm = IDENTITY;
    let mut stack: Vec<[f32; 6]> = Vec::new();
    let mut open: Option<(usize, Rect)> = None;
    let mut hits = Vec::new();
    for (index, op) in operations.iter().enumerate() {
        match op.operator.as_str() {
            "q" => stack.push(ctm),
            "Q" => ctm = stack.pop().unwrap_or(IDENTITY),
            "cm" => {
                if let Some(m) = matrix_operands(&op.operands) {
                    ctm = mul_matrix(m, ctm);
                }
            }
            "BI" => open = Some((index, unit_square_bbox(ctm))),
            "EI" => {
                if let Some((start, bbox)) = open.take()
                    && rects.iter().any(|r| intersects(r, &bbox))
                {
                    hits.push((start, index));
                }
            }
            _ => {}
        }
    }
    hits
}

/// Bounding box of the unit square `[0,1]x[0,1]` mapped through `m`.
fn unit_square_bbox(m: [f32; 6]) -> Rect {
    let map = |x: f32, y: f32| (m[0] * x + m[2] * y + m[4], m[1] * x + m[3] * y + m[5]);
    let (ax, ay) = map(0.0, 0.0);
    let (bx, by) = map(1.0, 1.0);
    let (cx, cy) = map(1.0, 0.0);
    let (dx, dy) = map(0.0, 1.0);
    Rect::new(ax, ay, bx, by).union(Rect::new(cx, cy, dx, dy))
}

fn matrix_operands(operands: &[Object]) -> Option<[f32; 6]> {
    if operands.len() != 6 {
        return None;
    }
    let mut m = [0.0f32; 6];
    for (slot, operand) in m.iter_mut().zip(operands) {
        *slot = match operand {
            Object::Integer(v) => *v as f32,
            Object::Real(v) => *v,
            _ => return None,
        };
    }
    Some(m)
}

fn mul_matrix(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

/// Path-construction and painting operators (the only operators allowed
/// inside a path object, plus clipping `W`/`W*`).
fn is_path_operator(operator: &str) -> bool {
    matches!(
        operator,
        "m" | "l" | "c" | "v" | "y" | "h" | "re" | "W" | "W*"
    ) || is_painting_operator(operator)
}

/// Painting operators that put marks on the page (`n`, which only ends a
/// clipping path, is excluded so clips are never removed).
fn is_painting_operator(operator: &str) -> bool {
    matches!(
        operator,
        "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*"
    )
}

/// `true` when the closed rectangles `a` and `b` overlap.
fn intersects(a: &Rect, b: &Rect) -> bool {
    a.x0 <= b.x1 && b.x0 <= a.x1 && a.y0 <= b.y1 && b.y0 <= a.y1
}

/// `true` when `inner` lies entirely inside `outer`.
fn contains(outer: &Rect, inner: &Rect) -> bool {
    outer.x0 <= inner.x0 && outer.y0 <= inner.y0 && inner.x1 <= outer.x1 && inner.y1 <= outer.y1
}

/// Encodes `value` as a PDF number, preferring integers for whole values so
/// re-encoded streams stay compact and readable.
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

#[cfg(test)]
mod tests {
    use lopdf::{Document, Stream, dictionary};

    use super::*;
    use crate::{ImagePlacement, PathElement, TextRun};

    const SECRET: &str = "S3CR3T-VALUE-42";

    /// Builds a one-page in-memory PDF with font `F1` (Type1 Helvetica) and
    /// the given content operations, serializes it and reloads it through
    /// [`CosDocument::from_bytes`] so tests exercise real PDF bytes.
    fn doc_with_ops(operations: Vec<Operation>) -> CosDocument {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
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

    /// Operator indices: 0 BT, 1 Tf, 2 Td, 3 Tj "Public hello",
    /// 4 Tj SECRET, 5 TJ (contains SECRET), 6 `'` SECRET,
    /// 7 `"` (contains SECRET), 8 ET.
    fn secret_doc() -> CosDocument {
        doc_with_ops(vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![100.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("Public hello")]),
            Operation::new("Tj", vec![Object::string_literal(SECRET)]),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal("call "),
                    (-250).into(),
                    Object::string_literal(SECRET),
                ])],
            ),
            Operation::new("'", vec![Object::string_literal(SECRET)]),
            Operation::new(
                "\"",
                vec![2.into(), 3.into(), Object::string_literal(SECRET)],
            ),
            Operation::new("ET", vec![]),
        ])
    }

    fn decoded_content(doc: &CosDocument) -> Content {
        Content::decode(&raw_content_bytes(doc)).expect("content should parse")
    }

    fn raw_content_bytes(doc: &CosDocument) -> Vec<u8> {
        let page_id = doc.page_id(1).expect("page 1 should exist");
        doc.inner()
            .get_page_content(page_id)
            .expect("content should decode")
    }

    fn operators(ops: &[Operation]) -> Vec<&str> {
        ops.iter().map(|op| op.operator.as_str()).collect()
    }

    fn texts(page: &PdePageContent) -> Vec<&str> {
        page.elements
            .iter()
            .filter_map(|e| match e {
                PdeElement::TextRun(run) => Some(run.text.as_str()),
                PdeElement::Image(_) | PdeElement::Path(_) => None,
            })
            .collect()
    }

    fn page_with(elements: Vec<PdeElement>) -> PdePageContent {
        let media_box = Rect::new(0.0, 0.0, 612.0, 792.0);
        PdePageContent {
            page_number: 1,
            media_box,
            crop_box: media_box,
            rotation: 0,
            elements,
        }
    }

    fn run(text: &str, bbox: Rect, op_index: usize, in_form: bool) -> PdeElement {
        PdeElement::TextRun(TextRun {
            text: text.into(),
            font_name: "F1".into(),
            font_size: 12.0,
            bbox,
            op_index,
            in_form,
        })
    }

    fn path(bbox: Rect, first_op_index: usize, op_index: usize, in_form: bool) -> PdeElement {
        PdeElement::Path(PathElement {
            bbox,
            first_op_index,
            op_index,
            stroked: true,
            filled: false,
            segments: vec![],
            in_form,
        })
    }

    /// Replays `q`/`Q`/`cm` and returns the CTM in effect at each operator.
    fn ctm_at_each_op(ops: &[Operation]) -> Vec<[f32; 6]> {
        let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let mut ctm = identity;
        let mut stack = Vec::new();
        let mut out = Vec::new();
        for op in ops {
            out.push(ctm);
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(identity),
                "cm" => ctm = mul_matrix(matrix_operands(&op.operands).unwrap(), ctm),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn redaction_physically_excises_secret_from_pde_and_raw_stream() {
        let mut doc = secret_doc();

        let before = extract_page_pde(&doc, 1).expect("page should extract");
        assert!(texts(&before).iter().any(|t| t.contains(SECRET)));
        assert!(
            raw_content_bytes(&doc)
                .windows(SECRET.len())
                .any(|w| w == SECRET.as_bytes())
        );

        // Indices 4 (Tj), 5 (TJ), 6 ('), 7 (") carry the secret; the
        // trailing duplicate 4 must count only once.
        let excised = redact_page_content(
            &mut doc,
            1,
            &[4, 5, 6, 7, 4],
            &[Rect::new(90.0, 690.0, 300.0, 720.0)],
            Some("REDACTED"),
        )
        .expect("redaction should succeed");
        assert_eq!(excised, 4);

        let after = extract_page_pde(&doc, 1).expect("page should extract");
        assert_eq!(texts(&after), vec!["Public hello"]);
        assert!(!format!("{after:?}").contains(SECRET));

        let raw = raw_content_bytes(&doc);
        assert!(raw.windows(SECRET.len()).all(|w| w != SECRET.as_bytes()));
        assert!(raw.windows(6).any(|w| w == b"Public"));

        // Original ops are shifted by the single isolating `q`.
        let content = decoded_content(&doc);
        let ops = &content.operations;
        assert_eq!(ops[0].operator, "q");
        assert_eq!(ops[5].operands, vec![Object::string_literal("")]);
        assert_eq!(ops[6].operands, vec![Object::Array(vec![])]);
        assert_eq!(ops[7].operands, vec![Object::string_literal("")]);
        assert_eq!(ops[8].operands.len(), 3);
        assert_eq!(ops[8].operands[2], Object::string_literal(""));

        // Closing `Q`, then exactly one black rectangle: q, 0 g, re, f, Q.
        let tail: Vec<&str> = operators(&ops[ops.len() - 6..]);
        assert_eq!(tail, vec!["Q", "q", "g", "re", "f", "Q"]);
        let re = &ops[ops.len() - 3];
        assert_eq!(
            re.operands,
            vec![
                Object::Integer(90),
                Object::Integer(690),
                Object::Integer(210),
                Object::Integer(30),
            ]
        );
        assert_eq!(ops[ops.len() - 4].operands, vec![Object::Integer(0)]);
    }

    #[test]
    fn redact_with_no_matching_text_op_still_draws_rect_and_reports_bad_index() {
        let mut doc = secret_doc();
        // 0 is `BT` and 999 is out of range: nothing excised, no panic, but
        // the rectangle is still painted.
        let outcome = redact_page_content_with_patterns(
            &mut doc,
            1,
            &[0, 999],
            &[Rect::new(0.0, 0.0, 612.0, 792.0)],
            &[],
            Some("REDACTED"),
        )
        .expect("redaction should succeed");
        assert_eq!(outcome.total_ops(), 0);
        assert_eq!(outcome.skipped_op_indices, vec![999]);

        let content = decoded_content(&doc);
        assert_eq!(
            content
                .operations
                .iter()
                .filter(|op| op.operator == "re")
                .count(),
            1
        );
        let page = extract_page_pde(&doc, 1).expect("page should extract");
        assert!(format!("{page:?}").contains("Public hello"));
    }

    #[test]
    fn redact_with_no_matches_and_no_rects_leaves_stream_untouched() {
        let mut doc = secret_doc();
        let ops_before = decoded_content(&doc).operations.len();
        let excised = redact_page_content(&mut doc, 1, &[0, 999], &[], None)
            .expect("redaction should succeed");
        assert_eq!(excised, 0);
        assert_eq!(decoded_content(&doc).operations.len(), ops_before);
    }

    #[test]
    fn patterns_excise_matching_top_level_text_without_op_indices() {
        let mut doc = secret_doc();
        let outcome =
            redact_page_content_with_patterns(&mut doc, 1, &[], &[], &["s3cr3t".into()], None)
                .expect("redaction should succeed");
        assert_eq!(outcome.excised_text_ops, 4);
        let after = extract_page_pde(&doc, 1).expect("page should extract");
        assert_eq!(texts(&after), vec!["Public hello"]);
    }

    #[test]
    fn image_under_rect_is_removed_and_others_kept() {
        // 0 q, 1 cm, 2 Do Im1 (50..150), 3 Q, 4 q, 5 cm, 6 Do Im2 (400..450), 7 Q
        let mut doc = doc_with_ops(vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    100.into(),
                    0.into(),
                    0.into(),
                    100.into(),
                    50.into(),
                    50.into(),
                ],
            ),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    50.into(),
                    0.into(),
                    0.into(),
                    50.into(),
                    400.into(),
                    400.into(),
                ],
            ),
            Operation::new("Do", vec!["Im2".into()]),
            Operation::new("Q", vec![]),
        ]);
        let outcome = redact_page_content_with_patterns(
            &mut doc,
            1,
            &[],
            &[Rect::new(100.0, 100.0, 120.0, 120.0)],
            &[],
            None,
        )
        .expect("redaction should succeed");
        assert_eq!(outcome.removed_do_ops, vec![2]);
        assert!(outcome.removed_form_ops.is_empty());

        let ops = decoded_content(&doc).operations;
        let dos: Vec<&Object> = ops
            .iter()
            .filter(|op| op.operator == "Do")
            .map(|op| &op.operands[0])
            .collect();
        assert_eq!(dos, vec![&Object::Name(b"Im2".to_vec())]);
    }

    #[test]
    fn targeted_do_index_is_removed() {
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new("Do", vec!["Im1".into()]),
            Operation::new("Q", vec![]),
        ];
        let (out, outcome) = apply_redaction(ops, &[1], &ExcisionSelection::default(), &[]);
        assert_eq!(outcome.removed_do_ops, vec![1]);
        assert!(!operators(&out).contains(&"Do"));
    }

    #[test]
    fn form_with_matching_or_covered_content_selects_its_do() {
        let far = Rect::new(500.0, 500.0, 510.0, 510.0);
        let page = page_with(vec![
            // Form at Do index 7 draws secret text far from any rect.
            run("form SECRET text", far, 7, true),
            // Form at Do index 9 draws a path under the rect.
            path(Rect::new(10.0, 10.0, 300.0, 300.0), 9, 9, true),
            // Form at Do index 11 has nothing relevant.
            run("harmless", far, 11, true),
            PdeElement::Image(ImagePlacement {
                xobject_name: "ImInForm".into(),
                bbox: Rect::new(20.0, 20.0, 30.0, 30.0),
                op_index: 13,
                in_form: true,
            }),
        ]);
        let rect = Rect::new(0.0, 0.0, 50.0, 50.0);
        let selection = select_excisions(&page, &[rect], &["secret".into()]);
        assert_eq!(selection.form_do_ops, BTreeSet::from([7, 9, 13]));
        assert!(selection.text_ops.is_empty());
        assert!(selection.image_do_ops.is_empty());

        // Applying the selection removes the form `Do`s and reports them.
        let mut ops: Vec<Operation> = (0..14).map(|_| Operation::new("n", vec![])).collect();
        for index in [7, 9, 11, 13] {
            ops[index] = Operation::new("Do", vec![format!("Fm{index}").as_str().into()]);
        }
        let (out, outcome) = apply_redaction(ops, &[], &selection, &[rect]);
        assert_eq!(outcome.removed_form_ops, vec![7, 9, 13]);
        assert_eq!(outcome.removed_do_ops, vec![7, 9, 13]);
        assert_eq!(out.iter().filter(|op| op.operator == "Do").count(), 1);
    }

    #[test]
    fn boxes_are_isolated_from_unbalanced_original_state() {
        let mut doc = doc_with_ops(vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into()],
            ),
            Operation::new("BT", vec![]),
            Operation::new("ET", vec![]),
        ]);
        redact_page_content(&mut doc, 1, &[], &[Rect::new(10.0, 10.0, 20.0, 20.0)], None)
            .expect("redaction should succeed");
        let ops = decoded_content(&doc).operations;
        assert_eq!(
            operators(&ops),
            vec![
                "q", "q", "cm", "BT", "ET", "Q", "Q", "q", "g", "re", "f", "Q"
            ]
        );
        let ctms = ctm_at_each_op(&ops);
        let re_index = ops.iter().position(|op| op.operator == "re").unwrap();
        assert_eq!(ctms[re_index], [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn boxes_are_isolated_from_stray_restore_in_original() {
        // A stray `Q` would pop a single wrapping `q`; the scale after it
        // must still not reach the boxes.
        let ops = vec![
            Operation::new("Q", vec![]),
            Operation::new(
                "cm",
                vec![3.into(), 0.into(), 0.into(), 3.into(), 0.into(), 0.into()],
            ),
        ];
        let rect = Rect::new(1.0, 1.0, 2.0, 2.0);
        let (out, _) = apply_redaction(ops, &[], &ExcisionSelection::default(), &[rect]);
        assert_eq!(
            operators(&out),
            vec!["q", "q", "Q", "cm", "Q", "q", "g", "re", "f", "Q"]
        );
        let ctms = ctm_at_each_op(&out);
        let re_index = out.iter().position(|op| op.operator == "re").unwrap();
        assert_eq!(ctms[re_index], [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
    }

    #[test]
    fn path_fully_inside_rect_is_removed_partial_path_kept() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let page = page_with(vec![
            // 0 m, 1 l, 2 S: inside.
            path(Rect::new(10.0, 10.0, 20.0, 20.0), 0, 2, false),
            // 3 re, 4 f: partially outside.
            path(Rect::new(50.0, 50.0, 200.0, 200.0), 3, 4, false),
        ]);
        let selection = select_excisions(&page, &[rect], &[]);
        assert_eq!(selection.path_ranges, vec![(0, 2)]);

        let ops = vec![
            Operation::new("m", vec![10.into(), 10.into()]),
            Operation::new("l", vec![20.into(), 20.into()]),
            Operation::new("S", vec![]),
            Operation::new("re", vec![50.into(), 50.into(), 150.into(), 150.into()]),
            Operation::new("f", vec![]),
        ];
        let (out, outcome) = apply_redaction(ops, &[], &selection, &[rect]);
        assert_eq!(outcome.removed_path_ops, vec![0, 1, 2]);
        assert_eq!(
            operators(&out),
            vec!["q", "re", "f", "Q", "q", "g", "re", "f", "Q"]
        );
    }

    #[test]
    fn clipping_path_inside_rect_is_not_removed() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let page = page_with(vec![path(Rect::new(10.0, 10.0, 20.0, 20.0), 0, 2, false)]);
        let selection = select_excisions(&page, &[rect], &[]);
        let ops = vec![
            Operation::new("re", vec![10.into(), 10.into(), 10.into(), 10.into()]),
            Operation::new("W", vec![]),
            Operation::new("n", vec![]),
        ];
        let (out, outcome) = apply_redaction(ops, &[], &selection, &[rect]);
        assert!(outcome.removed_path_ops.is_empty());
        assert!(operators(&out).contains(&"W"));
    }

    #[test]
    fn inline_image_under_rect_is_removed() {
        let ops = vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![10.into(), 0.into(), 0.into(), 10.into(), 5.into(), 5.into()],
            ),
            Operation::new("BI", vec![]),
            Operation::new("ID", vec![]),
            Operation::new("EI", vec![]),
            Operation::new("Q", vec![]),
        ];
        let rect = Rect::new(0.0, 0.0, 8.0, 8.0);
        let (out, outcome) = apply_redaction(ops, &[], &ExcisionSelection::default(), &[rect]);
        assert_eq!(outcome.removed_inline_image_ops, vec![2, 3, 4]);
        assert!(!operators(&out).contains(&"BI"));
    }

    #[test]
    fn bad_indices_never_panic_and_are_reported() {
        let ops = vec![Operation::new("BT", vec![]), Operation::new("ET", vec![])];
        let selection = ExcisionSelection {
            text_ops: BTreeSet::from([50]),
            image_do_ops: BTreeSet::from([60]),
            form_do_ops: BTreeSet::from([70]),
            path_ranges: vec![(1, 0), (0, 80)],
        };
        let (out, outcome) = apply_redaction(ops, &[usize::MAX, 40], &selection, &[]);
        assert_eq!(outcome.total_ops(), 0);
        assert_eq!(
            outcome.skipped_op_indices,
            vec![0, 40, 50, 60, 70, 80, usize::MAX]
        );
        assert_eq!(operators(&out), vec!["BT", "ET"]);
    }
}
