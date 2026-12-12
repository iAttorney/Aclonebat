use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use lopdf::{Document, IncrementalDocument, Object, ObjectId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CosError {
    #[error("incremental preview requires original PDF bytes")]
    MissingBase,
    #[error("failed to load PDF: {0}")]
    Load(#[from] lopdf::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("page {0} out of range (document has {1} pages)")]
    PageOutOfRange(u32, u32),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocumentInfo {
    pub version: String,
    pub page_count: u32,
    pub encrypted: bool,
    pub tagged: bool,
    pub title: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveMode {
    /// Appends only new/changed objects plus a new xref/trailer (`/Prev`) to
    /// the original file bytes, so untouched content stays byte-identical
    /// (default).
    Incremental,
    /// Full rewrite: compresses streams and prunes unreferenced objects.
    Compact,
}

/// Thin wrapper over `lopdf::Document` for low-level COS access and saving.
///
/// Cloning is cheap for the original file bytes (shared), but deep-copies the
/// object graph.
#[derive(Clone)]
pub struct CosDocument {
    doc: Document,
    /// Exact bytes the document was parsed from; the base of incremental saves.
    original_bytes: Option<Arc<Vec<u8>>>,
}

impl CosDocument {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CosError> {
        let bytes = std::fs::read(path)?;
        let doc = Document::load_mem(&bytes)?;
        Ok(Self {
            doc,
            original_bytes: Some(Arc::new(bytes)),
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CosError> {
        let doc = Document::load_mem(bytes)?;
        Ok(Self {
            doc,
            original_bytes: Some(Arc::new(bytes.to_vec())),
        })
    }

    /// The exact bytes this document was parsed from, if any.
    pub fn original_bytes(&self) -> Option<&Arc<Vec<u8>>> {
        self.original_bytes.as_ref()
    }

    pub fn inner(&self) -> &Document {
        &self.doc
    }

    pub fn inner_mut(&mut self) -> &mut Document {
        &mut self.doc
    }

    pub fn page_count(&self) -> u32 {
        self.doc.get_pages().len() as u32
    }

    pub fn page_id(&self, page_number: u32) -> Result<ObjectId, CosError> {
        let pages = self.doc.get_pages();
        let total = pages.len() as u32;
        pages
            .get(&page_number)
            .copied()
            .ok_or(CosError::PageOutOfRange(page_number, total))
    }

    /// Returns the page MediaBox as `[x0, y0, x1, y1]` in PDF points (defaults to US Letter).
    pub fn page_media_box(&self, page_number: u32) -> Result<[f32; 4], CosError> {
        let page_id = self.page_id(page_number)?;
        Ok(self
            .inherited_rect(page_id, b"MediaBox")
            .unwrap_or([0.0, 0.0, 612.0, 792.0]))
    }

    /// Returns the visible page region: the (inherited) `/CropBox` intersected with
    /// the MediaBox. Defaults to the MediaBox when absent, malformed or disjoint.
    pub fn page_crop_box(&self, page_number: u32) -> Result<[f32; 4], CosError> {
        let media = self.page_media_box(page_number)?;
        let page_id = self.page_id(page_number)?;
        let Some(crop) = self.inherited_rect(page_id, b"CropBox") else {
            return Ok(media);
        };
        let clipped = [
            crop[0].max(media[0]),
            crop[1].max(media[1]),
            crop[2].min(media[2]),
            crop[3].min(media[3]),
        ];
        if clipped[0] < clipped[2] && clipped[1] < clipped[3] {
            Ok(clipped)
        } else {
            Ok(media)
        }
    }

    /// Returns the (inherited) page `/Rotate` normalised to 0, 90, 180 or 270
    /// (clockwise). Values that are not multiples of 90 are treated as 0.
    pub fn page_rotation(&self, page_number: u32) -> Result<u16, CosError> {
        let page_id = self.page_id(page_number)?;
        let rotate = self
            .inherited_attr(page_id, b"Rotate")
            .and_then(|obj| match obj {
                Object::Integer(v) => Some(*v),
                Object::Real(v) => Some(v.round() as i64),
                _ => None,
            })
            .unwrap_or(0);
        let normalised = rotate.rem_euclid(360);
        Ok(if normalised % 90 == 0 {
            normalised as u16
        } else {
            0
        })
    }

    /// Looks up an inheritable page attribute, walking `/Parent` links (with a
    /// depth guard against cycles) and dereferencing indirect values.
    fn inherited_attr(&self, page_id: ObjectId, key: &[u8]) -> Option<&Object> {
        let mut node_id = page_id;
        for _ in 0..64 {
            let dict = self.doc.get_dictionary(node_id).ok()?;
            if let Ok(value) = dict.get(key) {
                return self.doc.dereference(value).ok().map(|(_, obj)| obj);
            }
            node_id = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
        }
        None
    }

    /// Reads an inheritable 4-number rectangle, normalised to `x0 <= x1`, `y0 <= y1`.
    fn inherited_rect(&self, page_id: ObjectId, key: &[u8]) -> Option<[f32; 4]> {
        let Object::Array(arr) = self.inherited_attr(page_id, key)? else {
            return None;
        };
        let nums: Vec<f32> = arr
            .iter()
            .filter_map(|obj| {
                self.doc
                    .dereference(obj)
                    .ok()
                    .and_then(|(_, o)| obj_as_f32(o))
            })
            .collect();
        if arr.len() != 4 || nums.len() != 4 {
            return None;
        }
        Some([
            nums[0].min(nums[2]),
            nums[1].min(nums[3]),
            nums[0].max(nums[2]),
            nums[1].max(nums[3]),
        ])
    }

    pub fn info(&self) -> DocumentInfo {
        let tagged = self
            .doc
            .catalog()
            .ok()
            .and_then(|cat| cat.get(b"StructTreeRoot").ok())
            .is_some();

        let (title, author) = self
            .doc
            .trailer
            .get(b"Info")
            .ok()
            .and_then(|obj| obj.as_reference().ok())
            .and_then(|id| self.doc.get_dictionary(id).ok())
            .map(|dict| (dict_string(dict, b"Title"), dict_string(dict, b"Author")))
            .unwrap_or((None, None));

        DocumentInfo {
            version: self.doc.version.clone(),
            page_count: self.page_count(),
            encrypted: self.doc.is_encrypted(),
            tagged,
            title,
            author,
        }
    }

    /// Writes the document to `output` and returns the mode actually used.
    ///
    /// `Incremental` falls back to `Compact` when there are no original bytes
    /// to append to, or when the document is encrypted (lopdf would append
    /// unencrypted objects to an encrypted file).
    pub fn save(&mut self, output: impl AsRef<Path>, mode: SaveMode) -> Result<SaveMode, CosError> {
        let mut file = std::io::BufWriter::new(std::fs::File::create(output)?);
        let used = self.save_to(&mut file, mode)?;
        file.flush()?;
        Ok(used)
    }

    /// Like [`CosDocument::save`], but writes to an arbitrary target.
    pub fn save_to<W: Write>(&mut self, target: &mut W, mode: SaveMode) -> Result<SaveMode, CosError> {
        match (mode, self.original_bytes.clone()) {
            (SaveMode::Incremental, Some(bytes)) if !self.doc.is_encrypted() => {
                self.write_incremental(&bytes, target)?;
                Ok(SaveMode::Incremental)
            }
            _ => {
                self.doc.prune_objects();
                self.doc.compress();
                self.doc.save_to(target)?;
                Ok(SaveMode::Compact)
            }
        }
    }

    /// Serializes the full object graph without pruning or compressing
    /// (fast; used for in-memory previews).
    pub fn to_bytes(&mut self) -> Result<Vec<u8>, CosError> {
        let mut bytes = Vec::new();
        self.doc.save_to(&mut bytes)?;
        Ok(bytes)
    }

    /// Build a transient single-page preview. Point the page at a fresh
    /// stream because the original Contents may be shared or an array.
    pub fn preview_bytes(&self, page: u32, content: Vec<u8>) -> Result<Vec<u8>, CosError> {
        let original = self.original_bytes.as_ref().ok_or(CosError::MissingBase)?;
        let page_id = self.page_id(page)?;
        let mut dictionary = self.doc.get_dictionary(page_id)?.clone();

        // lopdf needs only previous trailer/xref metadata to append objects.
        let mut previous = Document::new_from_prev(&self.doc);
        previous.xref_start = self.doc.xref_start;
        let mut update = IncrementalDocument::create_from(original.as_ref().clone(), previous);
        let delta = &mut update.new_document;
        delta.version = self.doc.version.clone();
        strip_xref_keys(&mut delta.trailer);
        let stream = delta.add_object(lopdf::Stream::new(lopdf::Dictionary::new(), content));
        dictionary.set("Contents", stream);
        delta.set_object(page_id, dictionary);
        let mut bytes = Vec::with_capacity(original.len());
        update.save_to(&mut bytes)?;
        Ok(bytes)
    }

    /// Appends an incremental update section: every object that is new or
    /// differs from the parse of `original` is written after the original
    /// bytes, followed by a new xref section and a trailer whose `/Prev`
    /// points at the original xref.
    fn write_incremental<W: Write>(&self, original: &[u8], target: &mut W) -> Result<(), CosError> {
        let prev = Document::load_mem(original)?;
        let mut update = IncrementalDocument::create_from(original.to_vec(), prev);

        let changed: Vec<(ObjectId, Object)> = self
            .doc
            .objects
            .iter()
            .filter(|(id, object)| update.get_prev_documents().objects.get(id) != Some(*object))
            .map(|(id, object)| (*id, object.clone()))
            .collect();

        let new_doc = &mut update.new_document;
        new_doc.version = self.doc.version.clone();
        new_doc.max_id = new_doc.max_id.max(self.doc.max_id);
        new_doc.objects.extend(changed);
        for key in [b"Root".as_slice(), b"Info"] {
            if let Ok(value) = self.doc.trailer.get(key) {
                new_doc.trailer.set(key, value.clone());
            }
        }
        strip_xref_keys(&mut new_doc.trailer);
        update.save_to(target)?;
        Ok(())
    }
}

// lopdf regenerates these stream keys for the new cross-reference section.
fn strip_xref_keys(trailer: &mut lopdf::Dictionary) {
    for key in [
        b"Type".as_slice(),
        b"W",
        b"Index",
        b"Length",
        b"Filter",
        b"DecodeParms",
        b"XRefStm",
    ] {
        trailer.remove(key);
    }
}

fn obj_as_f32(obj: &Object) -> Option<f32> {
    match obj {
        Object::Real(v) => Some(*v),
        Object::Integer(v) => Some(*v as f32),
        _ => None,
    }
}

fn dict_string(dict: &lopdf::Dictionary, key: &[u8]) -> Option<String> {
    let bytes = dict.get(key).ok()?.as_str().ok()?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use lopdf::{Dictionary, Document, dictionary};

    use super::*;

    /// One-page document whose `/Pages` node carries `pages_attrs` and whose
    /// page inherits all of them.
    fn doc_with(pages_attrs: Dictionary) -> CosDocument {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
        });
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

    #[test]
    fn inherited_boxes_and_rotation_come_from_the_pages_node() {
        let doc = doc_with(dictionary! {
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "CropBox" => vec![10.into(), 10.into(), 590.into(), 790.into()],
            "Rotate" => 90,
        });
        assert_eq!(
            doc.page_media_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 600.0, 800.0]
        );
        assert_eq!(
            doc.page_crop_box(1).expect("page 1 should exist"),
            [10.0, 10.0, 590.0, 790.0]
        );
        assert_eq!(doc.page_rotation(1).expect("page 1 should exist"), 90);
    }

    #[test]
    fn crop_box_is_clipped_to_the_media_box() {
        let doc = doc_with(dictionary! {
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "CropBox" => vec![(-20).into(), (-20).into(), 700.into(), 900.into()],
        });
        assert_eq!(
            doc.page_crop_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 600.0, 800.0]
        );
    }

    #[test]
    fn malformed_or_disjoint_crop_box_falls_back_to_the_media_box() {
        let malformed = doc_with(dictionary! {
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "CropBox" => vec![10.into(), 10.into(), 590.into()],
        });
        assert_eq!(
            malformed.page_crop_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 600.0, 800.0]
        );

        let elsewhere = doc_with(dictionary! {
            "MediaBox" => vec![0.into(), 0.into(), 600.into(), 800.into()],
            "CropBox" => vec![700.into(), 900.into(), 800.into(), 1000.into()],
        });
        assert_eq!(
            elsewhere.page_crop_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 600.0, 800.0]
        );
    }

    #[test]
    fn missing_boxes_default_to_us_letter() {
        let doc = doc_with(Dictionary::new());
        assert_eq!(
            doc.page_media_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 612.0, 792.0]
        );
        assert_eq!(
            doc.page_crop_box(1).expect("page 1 should exist"),
            [0.0, 0.0, 612.0, 792.0]
        );
        assert_eq!(doc.page_rotation(1).expect("page 1 should exist"), 0);
    }

    #[test]
    fn rotation_is_normalised_to_a_quarter_turn() {
        for (rotate, expected) in [(-90, 270), (450, 90), (180, 180), (45, 0)] {
            let doc = doc_with(dictionary! { "Rotate" => rotate });
            assert_eq!(
                doc.page_rotation(1).expect("page 1 should exist"),
                expected,
                "rotate {rotate}"
            );
        }
    }

    #[test]
    fn page_number_out_of_range_is_an_error() {
        let doc = doc_with(Dictionary::new());
        assert!(doc.page_media_box(2).is_err());
        assert!(doc.page_id(0).is_err());
    }
}

#[cfg(test)]
mod save_tests {
    use lopdf::{Stream, dictionary};

    use super::*;

    fn two_page_pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let mut kids = Vec::new();
        for text in ["(one) Tj", "(two) Tj"] {
            let content_id = doc.add_object(Stream::new(
                dictionary! {},
                format!("BT {text} ET").into_bytes(),
            ));
            kids.push(Object::Reference(doc.add_object(dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content_id,
                "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
            })));
        }
        doc.set_object(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => 2 },
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    #[test]
    fn incremental_save_appends_only_changed_objects() {
        let original = two_page_pdf();
        let mut cos = CosDocument::from_bytes(&original).unwrap();
        let page_id = cos.page_id(1).unwrap();
        cos.inner_mut()
            .change_page_content(page_id, b"BT (edited) Tj ET".to_vec())
            .unwrap();

        let mut out = Vec::new();
        let used = cos.save_to(&mut out, SaveMode::Incremental).unwrap();
        assert_eq!(used, SaveMode::Incremental);
        assert!(out.starts_with(&original), "original bytes must be a prefix");

        let appended = String::from_utf8_lossy(&out[original.len()..]).into_owned();
        assert!(appended.contains("/Prev"));
        assert!(appended.contains("edited"));
        assert!(!appended.contains("two"), "untouched page must not be rewritten");

        let reloaded = CosDocument::from_bytes(&out).unwrap();
        assert_eq!(reloaded.page_count(), 2);
        let content = reloaded
            .inner()
            .get_page_content(reloaded.page_id(1).unwrap())
            .unwrap();
        assert_eq!(content, b"BT (edited) Tj ET");
        let untouched = reloaded
            .inner()
            .get_page_content(reloaded.page_id(2).unwrap())
            .unwrap();
        assert_eq!(untouched, b"BT (two) Tj ET");
    }

    #[test]
    fn compact_save_is_a_full_rewrite() {
        let original = two_page_pdf();
        let mut cos = CosDocument::from_bytes(&original).unwrap();
        let mut out = Vec::new();
        assert_eq!(cos.save_to(&mut out, SaveMode::Compact).unwrap(), SaveMode::Compact);
        assert_eq!(CosDocument::from_bytes(&out).unwrap().page_count(), 2);
    }
}
