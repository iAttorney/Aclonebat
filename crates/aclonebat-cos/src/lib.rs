use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use lopdf::{Document, IncrementalDocument, Object, ObjectId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CosError {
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
        if let Ok(page_dict) = self.doc.get_dictionary(page_id)
            && let Ok(Object::Array(arr)) = page_dict.get(b"MediaBox")
            && arr.len() == 4
        {
            let nums: Vec<f32> = arr.iter().filter_map(obj_as_f32).collect();
            if nums.len() == 4 {
                return Ok([nums[0], nums[1], nums[2], nums[3]]);
            }
        }
        Ok([0.0, 0.0, 612.0, 792.0])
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
        // A cross-reference-stream trailer carries stream keys from the
        // original xref stream; lopdf regenerates the ones it needs.
        for key in [
            b"Type".as_slice(),
            b"W",
            b"Index",
            b"Length",
            b"Filter",
            b"DecodeParms",
            b"XRefStm",
        ] {
            new_doc.trailer.remove(key);
        }

        update.save_to(target)?;
        Ok(())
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
