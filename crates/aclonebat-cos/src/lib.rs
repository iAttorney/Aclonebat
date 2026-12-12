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
