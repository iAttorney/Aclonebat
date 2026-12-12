use aclonebat_cos::{CosDocument, CosError};
use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod font;
mod interp;
pub mod move_ops;
pub mod redact;

pub use font::FontCache;

pub use move_ops::{
    PageOpEdits, apply_page_op_edits, move_page_ops, rewrite_page_text_ops,
};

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
    extract_page_with_fonts(doc, page_number, &mut FontCache::default())
}

/// Interprets one page: geometry from the (inherited) boxes plus every element
/// painted by the page content stream.
pub fn extract_page_with_fonts(
    doc: &CosDocument,
    page_number: u32,
    cache: &mut FontCache,
) -> Result<PdePageContent, PdeError> {
    Ok(extract_page_program(doc, page_number, cache)?.0)
}

/// Retain the decoded stream when the caller intends to edit this page.
pub fn extract_page_program(
    doc: &CosDocument,
    page_number: u32,
    cache: &mut FontCache,
) -> Result<(PdePageContent, DecodedPage), PdeError> {
    let page_id = doc.page_id(page_number)?;
    let media_box = rect_from(doc.page_media_box(page_number)?);
    let crop_box = rect_from(doc.page_crop_box(page_number)?);
    let rotation = doc.page_rotation(page_number)?;

    let raw_content = doc.inner().get_page_content(page_id)?;
    let content = Content::decode(&raw_content)?;
    let resources = page_resources(doc.inner(), page_id);

    let mut interpreter = interp::Interpreter::new(doc.inner(), cache);
    interpreter.run_page(&content.operations, resources);
    let elements = interpreter.finish();

    let page = PdePageContent {
        page_number,
        media_box,
        crop_box,
        rotation,
        elements,
    };
    Ok((page, DecodedPage { page_id, content }))
}

pub struct DecodedPage {
    page_id: ObjectId,
    content: Content,
}

impl DecodedPage {
    pub fn prepare(self, doc: &CosDocument, cache: &mut FontCache) -> move_ops::PreparedPage {
        move_ops::PreparedPage::new(doc, self.page_id, self.content.operations, cache)
    }
}

fn rect_from(b: [f32; 4]) -> Rect {
    Rect::new(b[0], b[1], b[2], b[3])
}

/// Resolves the page's (possibly inherited, possibly indirect) `/Resources`.
pub(crate) fn page_resources(doc: &Document, page_id: ObjectId) -> Option<&Dictionary> {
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
        build_doc(
            operations,
            Dictionary::new(),
            dictionary! {
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            },
            |doc| {
                let font_id = make_font(doc);
                dictionary! {
                    "Font" => dictionary! { "F1" => font_id },
                }
            },
        )
    }

    /// Builds a one-page PDF with full control over the page inheritance chain:
    /// `pages_attrs` live on the `/Pages` node, `page_attrs` on the page, and
    /// `make_resources` builds the page `/Resources` (and may add objects).
    fn build_doc(
        operations: Vec<Operation>,
        pages_attrs: Dictionary,
        page_attrs: Dictionary,
        make_resources: impl FnOnce(&mut Document) -> Dictionary,
    ) -> CosDocument {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let resources = make_resources(&mut doc);
        let resources_id = doc.add_object(resources);
        let content = Content { operations };
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            content.encode().expect("content should encode"),
        ));
        let mut page = dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
        };
        for (key, value) in page_attrs.iter() {
            page.set(key.clone(), value.clone());
        }
        let page_id = doc.add_object(page);
        let mut pages = dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        };
        for (key, value) in pages_attrs.iter() {
            pages.set(key.clone(), value.clone());
        }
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

    /// Creates a Type0/Identity-H font whose ToUnicode CMap maps code
    /// `<0001>` to `ch`, so tests can tell which font a run was decoded with.
    fn identity_font(doc: &mut Document, ch: char) -> ObjectId {
        let cmap = format!(
            "/CIDInit /ProcSet findresource begin\n\
             12 dict begin\n\
             begincmap\n\
             1 begincodespacerange\n\
             <0000> <FFFF>\n\
             endcodespacerange\n\
             1 beginbfchar\n\
             <0001> <{:04X}>\n\
             endbfchar\n\
             endcmap\n\
             CMapName currentdict /CMap defineresource pop\n\
             end\n\
             end",
            u32::from(ch)
        );
        let cmap_id = doc.add_object(Stream::new(dictionary! {}, cmap.into_bytes()));
        doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type0",
            "BaseFont" => "AdobeIdentity",
            "Encoding" => "Identity-H",
            "ToUnicode" => Object::Reference(cmap_id),
        })
    }

    fn identity_hex_code() -> Object {
        Object::String(vec![0x00, 0x01], StringFormat::Hexadecimal)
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

    fn paths_of(page: &PdePageContent) -> Vec<&PathElement> {
        page.elements
            .iter()
            .filter_map(|element| match element {
                PdeElement::Path(path) => Some(path),
                PdeElement::TextRun(_) | PdeElement::Image(_) => None,
            })
            .collect()
    }

    fn images_of(page: &PdePageContent) -> Vec<&ImagePlacement> {
        page.elements
            .iter()
            .filter_map(|element| match element {
                PdeElement::Image(image) => Some(image),
                PdeElement::TextRun(_) | PdeElement::Path(_) => None,
            })
            .collect()
    }

    #[test]
    fn paths_follow_the_q_q_cm_stack_and_skip_clip_only_paths() {
        let operations = vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    2.into(),
                    0.into(),
                    0.into(),
                    2.into(),
                    10.into(),
                    20.into(),
                ],
            ),
            Operation::new("m", vec![0.into(), 0.into()]),
            Operation::new("l", vec![10.into(), 0.into()]),
            Operation::new("l", vec![10.into(), 5.into()]),
            Operation::new("h", vec![]),
            Operation::new("S", vec![]),
            Operation::new("Q", vec![]),
            Operation::new("re", vec![0.into(), 0.into(), 100.into(), 100.into()]),
            Operation::new("W", vec![]),
            Operation::new("n", vec![]),
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    1.into(),
                    0.into(),
                    0.into(),
                    1.into(),
                    5.into(),
                    5.into(),
                ],
            ),
            Operation::new("re", vec![0.into(), 0.into(), 10.into(), 10.into()]),
            Operation::new("f", vec![]),
            Operation::new("Q", vec![]),
        ];
        let doc = sample_doc(operations, |doc| {
            doc.add_object(dictionary! { "Type" => "Font", "Subtype" => "Type1" })
        });

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let paths = paths_of(&page);
        assert_eq!(paths.len(), 2, "{paths:?}");

        // Stroked triangle in the scaled/translated space: (0,0) (10,0) (10,5)
        // becomes (10,20) (30,20) (30,30).
        assert_eq!(paths[0].bbox, Rect::new(10.0, 20.0, 30.0, 30.0));
        assert!(paths[0].stroked);
        assert!(!paths[0].filled);
        assert_eq!(paths[0].first_op_index, 2);
        assert_eq!(paths[0].op_index, 6);
        assert_eq!(paths[0].segments.len(), 3);
        assert_eq!(paths[0].segments[0], [10.0, 20.0, 30.0, 20.0]);
        assert!(!paths[0].in_form);

        // The `W n` clip paints nothing and must not appear; the filled square
        // is painted in the restored identity space.
        assert_eq!(paths[1].bbox, Rect::new(5.0, 5.0, 15.0, 15.0));
        assert!(paths[1].filled);
        assert!(!paths[1].stroked);
        assert_eq!(paths[1].first_op_index, 13);
        assert_eq!(paths[1].op_index, 14);
    }

    #[test]
    fn form_xobjects_are_recursed_with_their_own_matrix_and_resources() {
        let page_operations = vec![
            Operation::new("q", vec![]),
            Operation::new(
                "cm",
                vec![
                    1.into(),
                    0.into(),
                    0.into(),
                    1.into(),
                    100.into(),
                    50.into(),
                ],
            ),
            Operation::new("Do", vec!["Fm1".into()]),
            Operation::new("Q", vec![]),
        ];
        let doc = build_doc(
            page_operations,
            Dictionary::new(),
            dictionary! {
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            },
            |doc| {
                // The page font maps code 1 to 'P'; the form's own font maps it
                // to 'F', so the decoded text proves which resources were used.
                let page_font = identity_font(doc, 'P');
                let form_font = identity_font(doc, 'F');
                let image_id = doc.add_object(Stream::new(
                    dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Image",
                        "Width" => 1,
                        "Height" => 1,
                    },
                    vec![0u8, 0, 0],
                ));
                let form_content = Content {
                    operations: vec![
                        Operation::new("BT", vec![]),
                        Operation::new("Tf", vec!["F1".into(), 10.into()]),
                        Operation::new("Td", vec![30.into(), 40.into()]),
                        Operation::new("Tj", vec![identity_hex_code()]),
                        Operation::new("ET", vec![]),
                        Operation::new("Do", vec!["Im1".into()]),
                    ],
                }
                .encode()
                .expect("form content should encode");
                let form_id = doc.add_object(Stream::new(
                    dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Form",
                        "Matrix" => vec![
                            2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into(),
                        ],
                        "Resources" => dictionary! {
                            "Font" => dictionary! { "F1" => form_font },
                            "XObject" => dictionary! { "Im1" => image_id },
                        },
                    },
                    form_content,
                ));
                dictionary! {
                    "Font" => dictionary! { "F1" => page_font },
                    "XObject" => dictionary! { "Fm1" => form_id },
                }
            },
        );

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "F");
        assert!(runs[0].in_form);
        assert_eq!(runs[0].op_index, 2);
        assert_eq!(runs[0].font_name, "F1");
        // Tm (30,40) x form Matrix (2x) x page CTM (+100,+50).
        assert_eq!(runs[0].bbox.x0, 160.0);
        assert_eq!(runs[0].bbox.y0, 130.0);
        assert_eq!(runs[0].font_size, 20.0);
        // A CID font without /W uses the DW default of 1000: one full em at
        // 10pt, scaled by the form matrix of 2.
        assert_eq!(runs[0].bbox.x1, 180.0);

        let images = images_of(&page);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].xobject_name, "Im1");
        assert!(images[0].in_form);
        assert_eq!(images[0].op_index, 2);
        // The unit square at the form origin, taken through the form matrix
        // (2x) and the page CTM (+100, +50).
        assert_eq!(images[0].bbox, Rect::new(100.0, 50.0, 102.0, 52.0));
    }

    #[test]
    fn self_referencing_form_is_guarded_against_cycles() {
        let operations = vec![Operation::new("Do", vec!["Fm1".into()])];
        let doc = build_doc(
            operations,
            Dictionary::new(),
            dictionary! {
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            },
            |doc| {
                let form_id = doc.new_object_id();
                // The form draws itself; the interpreter must stop at the
                // cycle guard instead of recursing until the stack dies.
                let form_content = Content {
                    operations: vec![Operation::new("Do", vec!["Fm1".into()])],
                }
                .encode()
                .expect("form content should encode");
                doc.set_object(
                    form_id,
                    Stream::new(
                        dictionary! {
                            "Type" => "XObject",
                            "Subtype" => "Form",
                            "Resources" => dictionary! {
                                "XObject" => dictionary! { "Fm1" => form_id },
                            },
                        },
                        form_content,
                    ),
                );
                dictionary! {
                    "XObject" => dictionary! { "Fm1" => form_id },
                }
            },
        );

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        // The cycle is skipped outright: nothing nested is painted.
        assert!(page.elements.is_empty(), "{:?}", page.elements);
    }

    #[test]
    fn text_bbox_uses_font_widths_and_the_text_state_parameters() {
        let operations = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 10.into()]),
            Operation::new("Tc", vec![2.into()]),
            Operation::new("Tw", vec![5.into()]),
            Operation::new("Tz", vec![50.into()]),
            Operation::new("Ts", vec![3.into()]),
            Operation::new(
                "Tm",
                vec![
                    1.into(),
                    0.into(),
                    0.into(),
                    1.into(),
                    100.into(),
                    200.into(),
                ],
            ),
            Operation::new("Tj", vec![Object::string_literal("A B")]),
            Operation::new("ET", vec![]),
        ];
        let doc = sample_doc(operations, |doc| {
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
                "Encoding" => "WinAnsiEncoding",
                "FirstChar" => 65,
                "Widths" => vec![500.into(), 250.into()],
            })
        });

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        assert_eq!(runs.len(), 1);
        // A: 0.5 em + Tc 2 = 7; space: MissingWidth 0 + Tc 2 + Tw 5 = 7;
        // B: 0.25 em + Tc 2 = 4.5. Total 18.5, halved by Tz 50% = 9.25.
        assert_eq!(runs[0].bbox.x0, 100.0);
        assert!(
            (runs[0].bbox.x1 - 109.25).abs() < 0.001,
            "{:?}",
            runs[0].bbox
        );
        // Rise 3 lifts the run off the baseline; the box is one em tall.
        assert_eq!(runs[0].bbox.y0, 203.0);
        assert_eq!(runs[0].bbox.y1, 213.0);
        assert_eq!(runs[0].font_size, 10.0);
    }

    #[test]
    fn tj_kerning_scales_with_font_size_and_horizontal_scale() {
        let operations = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 10.into()]),
            Operation::new("Tz", vec![50.into()]),
            Operation::new(
                "Tm",
                vec![
                    1.into(),
                    0.into(),
                    0.into(),
                    1.into(),
                    0.into(),
                    0.into(),
                ],
            ),
            Operation::new(
                "TJ",
                vec![Object::Array(vec![
                    Object::string_literal("A"),
                    (-100).into(),
                    Object::string_literal("A"),
                ])],
            ),
            Operation::new("ET", vec![]),
        ];
        let doc = sample_doc(operations, |doc| {
            doc.add_object(dictionary! {
                "Type" => "Font",
                "Subtype" => "Type1",
                "BaseFont" => "Helvetica",
                "Encoding" => "WinAnsiEncoding",
                "FirstChar" => 65,
                "Widths" => vec![500.into()],
            })
        });

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        let runs = text_runs(&page);
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "AA");
        // Two 0.5 em glyphs (5 units at Tz 50%) plus 0.1 em of kerning
        // (0.5 units) -> 5.5 user-space points.
        assert!((runs[0].bbox.x1 - runs[0].bbox.x0 - 5.5).abs() < 0.001);
    }

    #[test]
    fn inherited_page_geometry_is_reported() {
        let doc = build_doc(
            vec![],
            dictionary! {
                "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
                "CropBox" => vec![10.into(), 10.into(), 590.into(), 790.into()],
                "Rotate" => 90,
            },
            Dictionary::new(),
            |_doc| Dictionary::new(),
        );

        let page = extract_page_pde(&doc, 1).expect("page should extract");
        assert_eq!(page.media_box, Rect::new(0.0, 0.0, 600.0, 800.0));
        assert_eq!(page.crop_box, Rect::new(10.0, 10.0, 590.0, 790.0));
        assert_eq!(page.rotation, 90);
        assert!(page.elements.is_empty());
    }

}
