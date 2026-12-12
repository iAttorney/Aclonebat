use std::collections::BTreeMap;

use aclonebat_cos::{CosDocument, CosError};
use lopdf::content::Content;
use lopdf::{Document, Encoding, Object, ObjectId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod move_ops;
pub mod redact;

pub use move_ops::move_page_ops;

#[derive(Debug, Error)]
pub enum PdeError {
    #[error("COS error: {0}")]
    Cos(#[from] CosError),
    #[error("failed to decode page content stream: {0}")]
    ContentDecode(#[from] lopdf::Error),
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

#[derive(Debug, Clone)]
struct GraphicsState {
    font_name: String,
    font_size: f32,
    ctm: [f32; 6],
    text_matrix: [f32; 6],
    line_matrix: [f32; 6],
    leading: f32,
}

impl Default for GraphicsState {
    fn default() -> Self {
        Self {
            font_name: String::new(),
            font_size: 12.0,
            ctm: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            text_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            line_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            leading: 0.0,
        }
    }
}

/// Extracts typed PDE elements from a page's PDF content stream using `lopdf`.
pub fn extract_page_pde(doc: &CosDocument, page_number: u32) -> Result<PdePageContent, PdeError> {
    let page_id = doc.page_id(page_number)?;
    let mb = doc.page_media_box(page_number)?;
    let media_box = Rect::new(mb[0], mb[1], mb[2], mb[3]);

    let raw_content = doc.inner().get_page_content(page_id)?;
    let content = Content::decode(&raw_content)?;
    let encodings = font_encodings(doc.inner(), page_id);

    let mut stack: Vec<GraphicsState> = Vec::new();
    let mut gs = GraphicsState::default();
    let mut elements = Vec::new();

    for (op_index, op) in content.operations.iter().enumerate() {
        match op.operator.as_str() {
            "q" => stack.push(gs.clone()),
            "Q" => {
                if let Some(prev) = stack.pop() {
                    gs = prev;
                }
            }
            "cm" if op.operands.len() == 6 => {
                if let Some(m) = operands_as_matrix(&op.operands) {
                    gs.ctm = mul_matrix(m, gs.ctm);
                }
            }
            "BT" => {
                gs.text_matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
                gs.line_matrix = gs.text_matrix;
            }
            "Tf" if op.operands.len() >= 2 => {
                if let Ok(name) = op.operands[0].as_name() {
                    gs.font_name = String::from_utf8_lossy(name).into_owned();
                }
                if let Some(size) = obj_as_f32(&op.operands[1]) {
                    gs.font_size = size;
                }
            }
            "TL" if !op.operands.is_empty() => {
                if let Some(leading) = obj_as_f32(&op.operands[0]) {
                    gs.leading = leading;
                }
            }
            "Tm" if op.operands.len() == 6 => {
                if let Some(m) = operands_as_matrix(&op.operands) {
                    gs.text_matrix = m;
                    gs.line_matrix = m;
                }
            }
            "Td" | "TD" if op.operands.len() >= 2 => {
                let tx = obj_as_f32(&op.operands[0]).unwrap_or(0.0);
                let ty = obj_as_f32(&op.operands[1]).unwrap_or(0.0);
                if op.operator == "TD" {
                    gs.leading = -ty;
                }
                let t = [1.0, 0.0, 0.0, 1.0, tx, ty];
                gs.line_matrix = mul_matrix(t, gs.line_matrix);
                gs.text_matrix = gs.line_matrix;
            }
            "T*" => {
                let t = [1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading];
                gs.line_matrix = mul_matrix(t, gs.line_matrix);
                gs.text_matrix = gs.line_matrix;
            }
            "Tj" | "'" | "\"" => {
                if op.operator == "'" || op.operator == "\"" {
                    let t = [1.0, 0.0, 0.0, 1.0, 0.0, -gs.leading];
                    gs.line_matrix = mul_matrix(t, gs.line_matrix);
                    gs.text_matrix = gs.line_matrix;
                }
                if let Some(text) = op
                    .operands
                    .last()
                    .and_then(|operand| decode_pdf_string(operand, &encodings, &gs.font_name))
                    && !text.is_empty()
                {
                    let (x, y, effective_size) = text_origin(&gs);
                    let est_width = (text.chars().count() as f32) * effective_size * 0.55;
                    elements.push(PdeElement::TextRun(TextRun {
                        text,
                        font_name: gs.font_name.clone(),
                        font_size: effective_size,
                        bbox: Rect::new(x, y, x + est_width, y + effective_size),
                        op_index,
                        in_form: false,
                    }));
                    advance_text_x(&mut gs, est_width);
                }
            }
            "TJ" => {
                if let Some(Object::Array(items)) = op.operands.first() {
                    let mut combined = String::new();
                    let mut extra_kern_pt = 0.0f32;
                    for item in items {
                        if let Some(s) = decode_pdf_string(item, &encodings, &gs.font_name) {
                            combined.push_str(&s);
                        } else if let Some(kern) = obj_as_f32(item) {
                            extra_kern_pt += -kern / 1000.0 * gs.font_size;
                            if kern < -180.0 {
                                combined.push(' ');
                            }
                        }
                    }
                    if !combined.is_empty() {
                        let (x, y, effective_size) = text_origin(&gs);
                        let est_width = ((combined.chars().count() as f32) * effective_size * 0.55
                            + extra_kern_pt)
                            .max(effective_size * 0.3);
                        elements.push(PdeElement::TextRun(TextRun {
                            text: combined,
                            font_name: gs.font_name.clone(),
                            font_size: effective_size,
                            bbox: Rect::new(x, y, x + est_width, y + effective_size),
                            op_index,
                            in_form: false,
                        }));
                        advance_text_x(&mut gs, est_width);
                    }
                }
            }
            "Do" if !op.operands.is_empty() => {
                if let Ok(name) = op.operands[0].as_name() {
                    let x0 = gs.ctm[4];
                    let y0 = gs.ctm[5];
                    let x1 = x0 + gs.ctm[0];
                    let y1 = y0 + gs.ctm[3];
                    elements.push(PdeElement::Image(ImagePlacement {
                        xobject_name: String::from_utf8_lossy(name).into_owned(),
                        bbox: Rect::new(x0, y0, x1, y1),
                        op_index,
                        in_form: false,
                    }));
                }
            }
            _ => {}
        }
    }

    Ok(PdePageContent {
        page_number,
        media_box,
        crop_box: media_box,
        rotation: 0,
        elements,
    })
}

/// Replaces the text operands of selected operators in a page's content stream.
///
/// `replacements` maps a content-stream operator index (as reported in
/// [`TextRun::op_index`]) to the new text. Only `Tj` and `TJ` operators are
/// replaced: a `Tj` operand becomes a single
/// `Object::string_literal(new_text)` and a `TJ` operand becomes
/// `Object::Array(vec![Object::string_literal(new_text)])`. Every other
/// operator — and any index that does not identify a `Tj`/`TJ` operator — is
/// left untouched and is not counted. If nothing is replaced the content
/// stream is not rewritten.
///
/// The new text is stored verbatim as literal-string bytes, so callers must
/// supply text already encodable in the active font's encoding (for example
/// ASCII/WinAnsi text for a simple font). Returns the number of replaced
/// operators.
pub fn rewrite_page_text_ops(
    doc: &mut CosDocument,
    page_number: u32,
    replacements: &[(usize, String)],
) -> Result<usize, PdeError> {
    let page_id = doc.page_id(page_number)?;
    let raw_content = doc.inner().get_page_content(page_id)?;
    let mut content = Content::decode(&raw_content)?;

    // If an index appears more than once, the last replacement wins.
    let replacement_map: BTreeMap<usize, &String> = replacements
        .iter()
        .map(|(op_index, text)| (*op_index, text))
        .collect();

    let mut replaced = 0;
    for (op_index, op) in content.operations.iter_mut().enumerate() {
        let Some(new_text) = replacement_map.get(&op_index) else {
            continue;
        };
        match op.operator.as_str() {
            "Tj" => {
                op.operands = vec![Object::string_literal(new_text.as_str())];
                replaced += 1;
            }
            "TJ" => {
                op.operands = vec![Object::Array(vec![Object::string_literal(
                    new_text.as_str(),
                )])];
                replaced += 1;
            }
            _ => {}
        }
    }

    if replaced == 0 {
        return Ok(0);
    }
    let encoded = content.encode()?;
    doc.inner_mut().change_page_content(page_id, encoded)?;
    Ok(replaced)
}

fn text_origin(gs: &GraphicsState) -> (f32, f32, f32) {
    let m = mul_matrix(gs.text_matrix, gs.ctm);
    let scale_y = (m[2] * m[2] + m[3] * m[3]).sqrt().max(0.01);
    (m[4], m[5], (gs.font_size * scale_y).abs())
}

fn advance_text_x(gs: &mut GraphicsState, width_user_space: f32) {
    let m = mul_matrix(gs.text_matrix, gs.ctm);
    let scale_x = (m[0] * m[0] + m[1] * m[1]).sqrt().max(0.01);
    gs.text_matrix[4] += width_user_space / scale_x;
}

fn operands_as_matrix(ops: &[Object]) -> Option<[f32; 6]> {
    Some([
        obj_as_f32(&ops[0])?,
        obj_as_f32(&ops[1])?,
        obj_as_f32(&ops[2])?,
        obj_as_f32(&ops[3])?,
        obj_as_f32(&ops[4])?,
        obj_as_f32(&ops[5])?,
    ])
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

fn obj_as_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(v) => Some(*v),
        Object::Integer(v) => Some(*v as f32),
        _ => None,
    }
}

/// Builds the font-name -> encoding cache for a page.
///
/// Fonts whose encoding cannot be determined are simply absent from the
/// cache; [`decode_pdf_string`] falls back to lossy UTF-8 for those.
fn font_encodings<'a>(doc: &'a Document, page_id: ObjectId) -> BTreeMap<Vec<u8>, Encoding<'a>> {
    let mut encodings = BTreeMap::new();
    if let Ok(fonts) = doc.get_page_fonts(page_id) {
        for (name, font_dict) in fonts {
            if let Ok(encoding) = font_dict.get_font_encoding(doc) {
                encodings.insert(name, encoding);
            }
        }
    }
    encodings
}

fn decode_pdf_string(
    obj: &Object,
    encodings: &BTreeMap<Vec<u8>, Encoding<'_>>,
    font_name: &str,
) -> Option<String> {
    let bytes = obj.as_str().ok()?;
    Some(
        encodings
            .get(font_name.as_bytes())
            .and_then(|encoding| Document::decode_text(encoding, bytes).ok())
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned()),
    )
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
