use std::collections::BTreeMap;

use aclonebat_cos::{CosDocument, CosError};
use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod font;
mod interp;
pub mod move_ops;
pub mod redact;

pub use move_ops::{PageOpEdits, apply_page_op_edits, move_page_ops};

#[derive(Debug, Error)]
pub enum PdeError {
    #[error("COS error: {0}")]
    Cos(#[from] CosError),
    #[error("failed to decode page content stream: {0}")]
    ContentDecode(#[from] lopdf::Error),
    /// The replacement text contains a character the operator's font cannot show.
    #[error("font {font} cannot encode character {ch:?}")]
    Unencodable { font: String, ch: char },
}

/// Axis-aligned bounding box in PDF user space (`[x0, y0, x1, y1]`, origin bottom-left).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self {
            x0: x0.min(x1),
            y0: y0.min(y1),
            x1: x0.max(x1),
            y1: y0.max(y1),
        }
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TextRun {
    pub text: String,
    pub font_name: String,
    pub font_size: f32,
    pub bbox: Rect,
    /// Index of the originating operator in the decoded content stream.
    /// For runs drawn inside a Form XObject this is the page-level `Do` index.
    pub op_index: usize,
    /// True when the run was drawn inside a Form XObject (read-only via page ops).
    #[serde(default)]
    pub in_form: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePlacement {
    pub xobject_name: String,
    pub bbox: Rect,
    /// Page-level `Do` operator index (also for images nested in Form XObjects).
    pub op_index: usize,
    /// True when the image was drawn inside a Form XObject.
    #[serde(default)]
    pub in_form: bool,
}

/// A painted vector path (stroke and/or fill) in PDF user space.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PathElement {
    /// Bounding box of the path in user space (after CTM).
    pub bbox: Rect,
    /// Index of the first path-construction operator (`m`, `re`, ...).
    pub first_op_index: usize,
    /// Index of the painting operator (`S`, `f`, `B`, `n`, ...).
    /// For paths drawn inside a Form XObject both indices are the page-level `Do`.
    pub op_index: usize,
    pub stroked: bool,
    pub filled: bool,
    /// Straight segments `[x0, y0, x1, y1]` in user space; rectangles are
    /// expanded to their four edges and curves approximated by chords.
    pub segments: Vec<[f32; 4]>,
    #[serde(default)]
    pub in_form: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PdeElement {
    TextRun(TextRun),
    Image(ImagePlacement),
    Path(PathElement),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdePageContent {
    pub page_number: u32,
    pub media_box: Rect,
    /// Visible region: CropBox intersected with MediaBox (what PDFium renders).
    pub crop_box: Rect,
    /// Page `/Rotate` normalised to 0, 90, 180 or 270 (clockwise).
    pub rotation: u16,
    pub elements: Vec<PdeElement>,
}

/// Extracts typed PDE elements (text runs, painted paths, images — including
/// those nested in Form XObjects) from a page's content stream.
pub fn extract_page_pde(doc: &CosDocument, page_number: u32) -> Result<PdePageContent, PdeError> {
    let (page, _, _) = analyze_page(doc, page_number)?;
    Ok(page)
}

/// Interprets a page and returns its elements, the page-level operator trace
/// and the decoded page-level operators.
pub(crate) fn analyze_page(
    doc: &CosDocument,
    page_number: u32,
) -> Result<(PdePageContent, interp::PageTrace, Vec<Operation>), PdeError> {
    let page_id = doc.page_id(page_number)?;
    let media_box = rect_from(doc.page_media_box(page_number)?);
    let crop_box = rect_from(doc.page_crop_box(page_number)?);
    let rotation = doc.page_rotation(page_number)?;

    let raw_content = doc.inner().get_page_content(page_id)?;
    let content = Content::decode(&raw_content)?;
    let resources = page_resources(doc.inner(), page_id);

    let mut interpreter = interp::Interpreter::new(doc.inner());
    interpreter.run_page(&content.operations, resources);
    let (elements, trace) = interpreter.finish();

    let page = PdePageContent {
        page_number,
        media_box,
        crop_box,
        rotation,
        elements,
    };
    Ok((page, trace, content.operations))
}

/// Replaces the text of selected text-showing operators (one operator per
/// entry). Thin wrapper over [`apply_page_op_edits`], which should be
/// preferred; returns the number of replaced operators.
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
    let outcome = move_ops::apply_edits(doc, page_number, &edits)?;
    Ok(outcome.replaced)
}

fn rect_from(b: [f32; 4]) -> Rect {
    Rect::new(b[0], b[1], b[2], b[3])
}

/// Resolves the page's (possibly inherited, possibly indirect) `/Resources`.
fn page_resources(doc: &Document, page_id: ObjectId) -> Option<&Dictionary> {
    let mut node_id = page_id;
    for _ in 0..64 {
        let dict = doc.get_dictionary(node_id).ok()?;
        if let Ok(resources) = dict.get(b"Resources") {
            return doc
                .dereference(resources)
                .ok()
                .and_then(|(_, obj)| obj.as_dict().ok());
        }
        node_id = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
    }
    None
}

pub(crate) const IDENTITY: [f32; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

pub(crate) fn translation(tx: f32, ty: f32) -> [f32; 6] {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

/// Maps a point through a PDF matrix (row-vector convention).
pub(crate) fn transform_point(m: [f32; 6], x: f32, y: f32) -> (f32, f32) {
    (x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5])
}

pub(crate) fn operands_as_matrix(ops: &[Object]) -> Option<[f32; 6]> {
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

/// Matrix product `a × b` (apply `a` first, then `b`).
pub(crate) fn mul_matrix(a: [f32; 6], b: [f32; 6]) -> [f32; 6] {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

pub(crate) fn obj_as_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(v) => Some(*v),
        Object::Integer(v) => Some(*v as f32),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use lopdf::content::Operation;
    use lopdf::{Document, Stream, StringFormat, dictionary};

    use super::*;

    /// Builds a one-page in-memory PDF whose page uses font `F1`, created by
    /// `make_font`. The document is serialized with `save_to` and reloaded
    /// through [`CosDocument::from_bytes`] so tests exercise real PDF bytes.
    fn sample_doc(
        operations: Vec<Operation>,
        make_font: impl FnOnce(&mut Document) -> ObjectId,
    ) -> CosDocument {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = make_font(&mut doc);
        let resources_id = doc.add_object(dictionary! {
            "Font" => dictionary! {
                "F1" => font_id,
            },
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

    /// Operator indices: 0 BT, 1 Tf, 2 Td, 3 Tj, 4 TJ, 5 `'`, 6 ET.
    fn simple_text_operations() -> Vec<Operation> {
        vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![100.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("Hello")]),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal("TJ"),
                    (-250).into(),
                    Object::string_literal("text"),
                ])],
            ),
            Operation::new("'", vec![Object::string_literal("Later")]),
            Operation::new("ET", vec![]),
        ]
    }

    fn simple_doc() -> CosDocument {
        sample_doc(simple_text_operations(), |doc| {
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
                "Encoding" => "WinAnsiEncoding",
            })
        })
    }

    fn text_runs(page: &PdePageContent) -> Vec<&TextRun> {
        page.elements
            .iter()
            .filter_map(|element| match element {
                PdeElement::TextRun(run) => Some(run),
                PdeElement::Image(_) | PdeElement::Path(_) => None,
            })
            .collect()
    }

    #[test]
    fn extract_decodes_tj_tj_and_quote_strings() {
        let doc = simple_doc();
        let page = extract_page_pde(&doc, 1).expect("page should extract");
        assert_eq!(page.page_number, 1);
        assert_eq!(page.media_box, Rect::new(0.0, 0.0, 612.0, 792.0));

        let runs = text_runs(&page);
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "Hello");
        assert_eq!(runs[0].op_index, 3);
        assert_eq!(runs[0].font_name, "F1");
        assert_eq!(runs[0].font_size, 12.0);
        assert_eq!(runs[1].text, "TJ text");
        assert_eq!(runs[1].op_index, 4);
        assert_eq!(runs[2].text, "Later");
        assert_eq!(runs[2].op_index, 5);
    }

    #[test]
    fn extract_decodes_identity_h_via_to_unicode() {
        // CID bytes <0001> <0002> map through the ToUnicode CMap below to
        // 'A' (U+0041) and 'é' (U+00E9); raw lossy UTF-8 would not produce
        // this text, so a passing assertion proves CMap decoding ran.
        let cmap: &[u8] = b"/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CIDSystemInfo
<< /Registry (Adobe)
/Ordering (UCS)
/Supplement 0
>> def
/CMapName /Adobe-Identity-UCS def
/CMapType 2 def
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
2 beginbfchar
<0001> <0041>
<0002> <00E9>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end
end";
        let operations = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![100.into(), 700.into()]),
            Operation::new(
                "Tj",
                vec![Object::String(
                    vec![0x00, 0x01, 0x00, 0x02],
                    StringFormat::Hexadecimal,
                )],
            ),
            Operation::new("ET", vec![]),
        ];
        let doc = sample_doc(operations, |doc| {
            let cmap_id = doc.add_object(Stream::new(dictionary! {}, cmap.to_vec()));
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type0",
                "BaseFont" => "AdobeIdentity",
                "Encoding" => "Identity-H",
                "ToUnicode" => Object::Reference(cmap_id),
            })
        });

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "Aé");
        assert_eq!(runs[0].op_index, 3);
    }

    #[test]
    fn rewrite_round_trip_updates_tj_and_tj_only() {
        let mut doc = simple_doc();
        let replaced = rewrite_page_text_ops(
            &mut doc,
            1,
            &[(3, "Replaced".to_owned()), (4, "New TJ".to_owned())],
        )
        .expect("rewrite should succeed");
        assert_eq!(replaced, 2);

        // Re-extraction sees the new Tj/TJ text and the untouched `'` text.
        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, vec!["Replaced", "New TJ", "Later"]);

        // The decoded content stream keeps every other operator verbatim.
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
        assert_eq!(operators, vec!["BT", "Tf", "Td", "Tj", "TJ", "'", "ET"]);
        assert_eq!(
            content.operations[1].operands[0].as_name().ok(),
            Some(b"F1".as_slice())
        );
        assert_eq!(obj_as_f32(&content.operations[1].operands[1]), Some(12.0));
        assert_eq!(obj_as_f32(&content.operations[2].operands[0]), Some(100.0));
        assert_eq!(obj_as_f32(&content.operations[2].operands[1]), Some(700.0));
        assert_eq!(
            content.operations[3].operands,
            vec![Object::string_literal("Replaced")]
        );
        assert_eq!(
            content.operations[4].operands,
            vec![Object::Array(vec![Object::string_literal("New TJ")])]
        );
        assert_eq!(
            content.operations[5].operands,
            vec![Object::string_literal("Later")]
        );
    }

    #[test]
    fn rewrite_returns_zero_when_no_index_matches_a_text_show_op() {
        let mut doc = simple_doc();
        // Index 0 is `BT` and index 999 is out of range: neither is replaced.
        let replaced = rewrite_page_text_ops(
            &mut doc,
            1,
            &[(0, "Nope".to_owned()), (999, "Nope".to_owned())],
        )
        .expect("rewrite should succeed");
        assert_eq!(replaced, 0);

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        let texts: Vec<&str> = runs.iter().map(|run| run.text.as_str()).collect();
        assert_eq!(texts, vec!["Hello", "TJ text", "Later"]);
    }
}
