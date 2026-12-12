//! Physical (true) movement of a page's content-stream elements.
//!
//! Dragging a box in Move Mode must move the bytes that place the text or
//! image, not merely paint something on top. This module rewrites the page's
//! decoded content stream so the targeted operators land at a new position:
//!
//! * A targeted text-showing operator (`Tj`, `TJ`, `'`, `"`) inside `BT..ET`
//!   is wrapped as `Td(delta) op Td(-delta)`. The trailing `Td` restores the
//!   text/line matrix so every following operator in the same `BT..ET` block
//!   keeps its original coordinates.
//! * A targeted `Do` (image/Form XObject) outside `BT..ET` is wrapped as
//!   `q 1 0 0 1 delta cm Do Q`.
//!
//! Because the operator indices reported by [`crate::extract_page_pde`] refer
//! to the *original* stream, this rewrite must run after all operator-count
//! preserving rewrites (such as [`crate::rewrite_page_text_ops`]).

use std::collections::BTreeMap;

use aclonebat_cos::CosDocument;
use lopdf::Object;
use lopdf::content::{Content, Operation};

use crate::{PdeError, mul_matrix, obj_as_f32};

const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

/// Deltas (in PDF user space units) at or below this size are treated as no-ops.
const MIN_DELTA: f32 = 0.01;

/// Graphics/text state needed to convert a page-space delta into the local
/// space of the operator being moved.
#[derive(Debug, Clone, Copy)]
struct MoveState {
    ctm: [f32; 6],
    text_matrix: [f32; 6],
    line_matrix: [f32; 6],
    leading: f32,
    in_text: bool,
}

impl Default for MoveState {
    fn default() -> Self {
        Self {
            ctm: IDENTITY,
            text_matrix: IDENTITY,
            line_matrix: IDENTITY,
            leading: 0.0,
            in_text: false,
        }
    }
}

impl MoveState {
    /// Updates the state for one operator of the original stream.
    ///
    /// Text-showing advances (which only translate the text matrix) are not
    /// tracked: the delta conversion below depends on the matrix' linear part
    /// alone.
    fn apply(&mut self, op: &Operation) {
        match op.operator.as_str() {
            "cm" => {
                if let Some(m) = operands_as_matrix(&op.operands) {
                    self.ctm = mul_matrix(m, self.ctm);
                }
            }
            "BT" => {
                self.in_text = true;
                self.text_matrix = IDENTITY;
                self.line_matrix = IDENTITY;
            }
            "ET" => self.in_text = false,
            "TL" => {
                if let Some(leading) = op.operands.first().and_then(obj_as_f32) {
                    self.leading = leading;
                }
            }
            "Tm" => {
                if let Some(m) = operands_as_matrix(&op.operands) {
                    self.text_matrix = m;
                    self.line_matrix = m;
                }
            }
            "Td" | "TD" => {
                let Some((tx, ty)) = operands_as_pair(&op.operands) else {
                    return;
                };
                if op.operator == "TD" {
                    self.leading = -ty;
                }
                self.line_matrix = mul_matrix(translation(tx, ty), self.line_matrix);
                self.text_matrix = self.line_matrix;
            }
            "T*" => self.next_line(),
            "'" | "\"" => self.next_line(),
            _ => {}
        }
    }

    /// Applies the leading-driven line advance performed by `T*`, `'` and `"`.
    fn next_line(&mut self) {
        self.line_matrix = mul_matrix(translation(0.0, -self.leading), self.line_matrix);
        self.text_matrix = self.line_matrix;
    }
}

/// Moves operators of one page by fixed page-space deltas.
///
/// `moves` pairs content-stream operator indices — as reported in
/// [`crate::TextRun::op_index`] / [`crate::ImagePlacement::op_index`] — with a
/// translation in PDF user space. All indices of one entry share that delta;
/// an index listed twice keeps its last delta. Entries whose delta is below
/// [`MIN_DELTA`] on both axes are skipped, as are indices that do not identify
/// a text-showing operator inside `BT..ET` or a `Do` operator outside it. If no
/// operator is moved the content stream is not rewritten.
///
/// Returns the number of moved operators.
pub fn move_page_ops(
    doc: &mut CosDocument,
    page_number: u32,
    moves: &[(Vec<usize>, f32, f32)],
) -> Result<usize, PdeError> {
    let mut targets: BTreeMap<usize, (f32, f32)> = BTreeMap::new();
    for (op_indices, dx, dy) in moves {
        if dx.abs() < MIN_DELTA && dy.abs() < MIN_DELTA {
            continue;
        }
        for &op_index in op_indices {
            targets.insert(op_index, (*dx, *dy));
        }
    }
    if targets.is_empty() {
        return Ok(0);
    }

    let page_id = doc.page_id(page_number)?;
    let raw_content = doc.inner().get_page_content(page_id)?;
    let content = Content::decode(&raw_content)?;

    let mut state = MoveState::default();
    let mut stack: Vec<MoveState> = Vec::new();
    let mut operations = Vec::with_capacity(content.operations.len() + targets.len() * 2);
    let mut moved = 0usize;

    for (op_index, op) in content.operations.iter().enumerate() {
        match op.operator.as_str() {
            "q" => stack.push(state),
            "Q" => state = stack.pop().unwrap_or_default(),
            _ => state.apply(op),
        }

        let Some(&(dx, dy)) = targets.get(&op_index) else {
            operations.push(op.clone());
            continue;
        };

        if state.in_text && is_text_show(op.operator.as_str()) {
            // Convert the page-space delta into the text space of this
            // operator so `Td` shifts by exactly (dx, dy) on the page.
            let (tx, ty) = to_local_delta(mul_matrix(state.text_matrix, state.ctm), dx, dy);
            operations.push(td_op(tx, ty));
            operations.push(op.clone());
            operations.push(td_op(-tx, -ty));
            moved += 1;
        } else if !state.in_text && op.operator == "Do" {
            let (tx, ty) = to_local_delta(state.ctm, dx, dy);
            operations.push(Operation::new("q", vec![]));
            operations.push(cm_op(tx, ty));
            operations.push(op.clone());
            operations.push(Operation::new("Q", vec![]));
            moved += 1;
        } else {
            operations.push(op.clone());
        }
    }

    if moved == 0 {
        return Ok(0);
    }
    let encoded = Content { operations }.encode()?;
    doc.inner_mut().change_page_content(page_id, encoded)?;
    Ok(moved)
}

fn is_text_show(operator: &str) -> bool {
    matches!(operator, "Tj" | "TJ" | "'" | "\"")
}

/// Builds a `tx ty Td` text-positioning operator.
fn td_op(tx: f32, ty: f32) -> Operation {
    Operation::new("Td", vec![Object::Real(tx), Object::Real(ty)])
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
            Object::Real(tx),
            Object::Real(ty),
        ],
    )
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

fn translation(tx: f32, ty: f32) -> [f32; 6] {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

fn operands_as_matrix(ops: &[Object]) -> Option<[f32; 6]> {
    if ops.len() < 6 {
        return None;
    }
    Some([
        obj_as_f32(&ops[0])?,
        obj_as_f32(&ops[1])?,
        obj_as_f32(&ops[2])?,
        obj_as_f32(&ops[3])?,
        obj_as_f32(&ops[4])?,
        obj_as_f32(&ops[5])?,
    ])
}

fn operands_as_pair(ops: &[Object]) -> Option<(f32, f32)> {
    Some((obj_as_f32(ops.first()?)?, obj_as_f32(ops.get(1)?)?))
}

#[cfg(test)]
mod tests {
    use lopdf::content::Operation;
    use lopdf::{Document, Stream, dictionary};

    use super::*;
    use crate::{PdeElement, PdePageContent, Rect, extract_page_pde};

    /// Serializes a one-page document with font `F1` and reloads it through
    /// [`CosDocument::from_bytes`] so tests exercise real PDF bytes.
    fn sample_doc(operations: Vec<Operation>) -> CosDocument {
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

    /// Operator indices: 0 BT, 1 Tf, 2 Td, 3 Tj "Hello", 4 Td, 5 Tj "World", 6 ET.
    fn two_run_doc() -> CosDocument {
        sample_doc(vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![100.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("Hello")]),
            Operation::new("Td", vec![0.into(), (-100).into()]),
            Operation::new("Tj", vec![Object::string_literal("World")]),
            Operation::new("ET", vec![]),
        ])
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

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.01,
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
    fn moving_an_image_do_shifts_its_placement() {
        // Operator indices: 0 q, 1 cm, 2 Do, 3 Q. The placement CTM scales the
        // image by 120x90, so the wrapper must express the page-space delta in
        // that local space.
        let mut doc = sample_doc(vec![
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
        ]);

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

        let page_id = doc.page_id(1).expect("page 1 should exist");
        let raw_content = doc
            .inner()
            .get_page_content(page_id)
            .expect("content should decode");
        let content = Content::decode(&raw_content).expect("content should decode");
        let operators: Vec<&str> = content
            .operations
            .iter()
            .map(|op| op.operator.as_str())
            .collect();
        assert_eq!(operators, vec!["BT", "Tf", "Td", "Tj", "Td", "Tj", "ET"]);
    }
}
