//! Physical (true) redaction of a page's content stream.
//!
//! Unlike drawing a black box over still-present text, this module excises
//! the sensitive bytes themselves: every targeted text-showing operator has
//! its string operands replaced with empty operands before the stream is
//! re-encoded, so the original text no longer exists anywhere in the PDF.
//! Black filled rectangles are then appended purely as the visual marker.

use std::collections::BTreeSet;

use aclonebat_cos::CosDocument;
use lopdf::Object;
use lopdf::content::{Content, Operation};

use crate::{PdeError, Rect};

/// Physically redacts selected text operators on a page and paints black
/// rectangles over `rects`.
///
/// Decodes the page's `/Contents` stream, replaces the operands of every
/// operator whose index is in `op_indices` and which is a text-showing
/// operator (`Tj`, `TJ`, `'` or `"`) with empty operands
/// (`Object::string_literal("")`, or `Object::Array(vec![])` for `TJ`;
/// for `"` the word/character-spacing operands are preserved and only the
/// final string operand is emptied), appends a black filled-rectangle
/// sequence (`q`, `0 0 0 rg`, `x y w h re`, `f`, `Q`) for each rectangle in
/// `rects`, re-encodes the stream and writes it back with
/// `change_page_content`. Duplicate indices count once; indices that do not
/// identify a text-showing operator are ignored. If nothing is excised and
/// `rects` is empty the content stream is left untouched.
///
/// `label` is accepted for caller convenience and intentionally not drawn:
/// no font is guaranteed to be available on the page, and inventing one
/// would require embedding/subsetting a font. Callers who need a visible
/// label can render it with [`crate::rewrite_page_text_ops`] or a font
/// they know exists. Passing `Some(label)` never fails.
///
/// Returns the number of text operators physically excised.
pub fn redact_page_content(
    doc: &mut CosDocument,
    page_number: u32,
    op_indices: &[usize],
    rects: &[Rect],
    label: Option<&str>,
) -> Result<usize, PdeError> {
    // Deliberately unused: see the doc comment above.
    let _ = label;

    let page_id = doc.page_id(page_number)?;
    let raw_content = doc.inner().get_page_content(page_id)?;
    let mut content = Content::decode(&raw_content)?;

    let targets: BTreeSet<usize> = op_indices.iter().copied().collect();
    let mut excised = 0usize;

    for (op_index, op) in content.operations.iter_mut().enumerate() {
        if !targets.contains(&op_index) {
            continue;
        }
        match op.operator.as_str() {
            "Tj" | "'" => {
                op.operands = vec![Object::string_literal("")];
                excised += 1;
            }
            "TJ" => {
                op.operands = vec![Object::Array(vec![])];
                excised += 1;
            }
            "\"" => {
                // `"` takes (word-spacing, char-spacing, string). Empty only
                // the string operand (the last one) so the operator keeps
                // its arity; for a malformed shorter operand list this
                // still replaces the string slot.
                if let Some(last) = op.operands.last_mut() {
                    *last = Object::string_literal("");
                } else {
                    op.operands.push(Object::string_literal(""));
                }
                excised += 1;
            }
            _ => {}
        }
    }

    if excised == 0 && rects.is_empty() {
        return Ok(0);
    }

    for rect in rects {
        append_black_rect(&mut content, rect);
    }

    let encoded = content.encode()?;
    doc.inner_mut().change_page_content(page_id, encoded)?;
    Ok(excised)
}

/// Appends one `q 0 0 0 rg x y w h re f Q` sequence painting `rect` black.
fn append_black_rect(content: &mut Content, rect: &Rect) {
    let x = rect.x0.min(rect.x1);
    let y = rect.y0.min(rect.y1);
    let w = (rect.x1 - rect.x0).abs();
    let h = (rect.y1 - rect.y0).abs();
    content.operations.push(Operation::new("q", vec![]));
    content.operations.push(Operation::new(
        "rg",
        vec![Object::Integer(0), Object::Integer(0), Object::Integer(0)],
    ));
    content.operations.push(Operation::new(
        "re",
        vec![
            number_object(x),
            number_object(y),
            number_object(w),
            number_object(h),
        ],
    ));
    content.operations.push(Operation::new("f", vec![]));
    content.operations.push(Operation::new("Q", vec![]));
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
    use crate::{PdeElement, extract_page_pde};

    const SECRET: &str = "S3CR3T-VALUE-42";

    /// Builds a one-page in-memory PDF with font `F1` (Type1 Helvetica),
    /// serializes it and reloads it through [`CosDocument::from_bytes`] so
    /// tests exercise real PDF bytes.
    ///
    /// Operator indices: 0 BT, 1 Tf, 2 Td, 3 Tj "Public hello",
    /// 4 Tj SECRET, 5 TJ (contains SECRET), 6 `'` SECRET,
    /// 7 `"` (contains SECRET), 8 ET.
    fn secret_doc() -> CosDocument {
        let operations = vec![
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
        ];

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

    fn decoded_content(doc: &CosDocument) -> Content {
        let page_id = doc.page_id(1).expect("page 1 should exist");
        let raw = doc
            .inner()
            .get_page_content(page_id)
            .expect("content should decode");
        Content::decode(&raw).expect("content should parse")
    }

    fn raw_content_bytes(doc: &CosDocument) -> Vec<u8> {
        let page_id = doc.page_id(1).expect("page 1 should exist");
        doc.inner()
            .get_page_content(page_id)
            .expect("content should decode")
    }

    #[test]
    fn redaction_physically_excises_secret_from_pde_and_raw_stream() {
        let mut doc = secret_doc();

        // Sanity: the secret really is present before redaction, both in
        // the extracted PDE and in the raw decoded stream bytes.
        let before = extract_page_pde(&doc, 1).expect("page should extract");
        let before_text: Vec<&str> = before
            .elements
            .iter()
            .filter_map(|e| match e {
                PdeElement::TextRun(run) => Some(run.text.as_str()),
                PdeElement::Image(_) | PdeElement::Path(_) => None,
            })
            .collect();
        assert!(
            before_text.iter().any(|t| t.contains(SECRET)),
            "{before_text:?}"
        );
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

        // Re-extraction: only the public text survives.
        let after = extract_page_pde(&doc, 1).expect("page should extract");
        let after_text: Vec<&str> = after
            .elements
            .iter()
            .filter_map(|e| match e {
                PdeElement::TextRun(run) => Some(run.text.as_str()),
                PdeElement::Image(_) | PdeElement::Path(_) => None,
            })
            .collect();
        assert_eq!(after_text, vec!["Public hello"]);
        assert!(!format!("{after:?}").contains(SECRET));

        // The secret bytes are gone from the raw decoded content stream.
        let raw = raw_content_bytes(&doc);
        assert!(raw.windows(SECRET.len()).all(|w| w != SECRET.as_bytes()));
        assert!(!String::from_utf8_lossy(&raw).contains(SECRET));
        // (Sanity that the byte search above is meaningful.)
        assert!(raw.windows(6).any(|w| w == b"Public"));

        // The excised operands are empty, with `TJ` emptied to an empty
        // array and `"` keeping its spacing operands.
        let content = decoded_content(&doc);
        assert_eq!(
            content.operations[4].operands,
            vec![Object::string_literal("")]
        );
        assert_eq!(content.operations[5].operands, vec![Object::Array(vec![])]);
        assert_eq!(
            content.operations[6].operands,
            vec![Object::string_literal("")]
        );
        assert_eq!(content.operations[7].operands.len(), 3);
        assert_eq!(
            content.operations[7].operands[2],
            Object::string_literal("")
        );

        // Exactly one black rectangle was appended at the end:
        // q, 0 0 0 rg, x y w h re, f, Q.
        let tail: Vec<&str> = content
            .operations
            .iter()
            .rev()
            .take(5)
            .map(|op| op.operator.as_str())
            .collect();
        assert_eq!(tail, vec!["Q", "f", "re", "rg", "q"]);
        let re = &content.operations[content.operations.len() - 3];
        assert_eq!(re.operator, "re");
        assert_eq!(
            re.operands,
            vec![
                Object::Integer(90),
                Object::Integer(690),
                Object::Integer(210),
                Object::Integer(30),
            ]
        );
        let rg = &content.operations[content.operations.len() - 4];
        assert_eq!(
            rg.operands,
            vec![Object::Integer(0), Object::Integer(0), Object::Integer(0)]
        );
    }

    #[test]
    fn redact_with_no_matching_text_op_still_draws_rect_and_label_is_free() {
        let mut doc = secret_doc();
        // 0 is `BT` and 999 is out of range: nothing excised, but the
        // rectangle is still painted and a label must not cause a crash.
        let excised = redact_page_content(
            &mut doc,
            1,
            &[0, 999],
            &[Rect::new(0.0, 0.0, 612.0, 792.0)],
            Some("REDACTED"),
        )
        .expect("redaction should succeed");
        assert_eq!(excised, 0);

        let content = decoded_content(&doc);
        assert_eq!(
            content
                .operations
                .iter()
                .filter(|op| op.operator == "re")
                .count(),
            1
        );
        // Untouched text is still extractable (nothing was excised).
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
}
