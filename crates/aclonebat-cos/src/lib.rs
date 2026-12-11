use std::path::Path;

use lopdf::{Document, Object, ObjectId};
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

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum SaveMode {
    /// Preserves existing structure where possible (default).
    Incremental,
    /// Rewrites and compresses streams, pruning unused objects.
    Compact,
}

/// Thin wrapper over `lopdf::Document` for low-level COS access and saving.
pub struct CosDocument {
    doc: Document,
}

impl CosDocument {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CosError> {
        let doc = Document::load(path)?;
        Ok(Self { doc })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CosError> {
        let doc = Document::load_mem(bytes)?;
        Ok(Self { doc })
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

    pub fn save(&mut self, output: impl AsRef<Path>, mode: SaveMode) -> Result<(), CosError> {
        if matches!(mode, SaveMode::Compact) {
            self.doc.prune_objects();
            self.doc.compress();
        }
        self.doc.save(output)?;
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
