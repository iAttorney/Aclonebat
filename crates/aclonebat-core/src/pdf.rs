//! Loading, page geometry and saving (lopdf).

use std::sync::Arc;

use lopdf::{Dictionary, Document, IncrementalDocument, Object, ObjectId, Stream};
use serde::{Deserialize, Serialize};

use crate::{Error, Rect};

const US_LETTER: Rect = Rect { x0: 0.0, y0: 0.0, x1: 612.0, y1: 792.0 };
/// Guards `/Parent` walks against cyclic page trees.
const MAX_TREE_DEPTH: usize = 64;

#[derive(Debug, Clone, Serialize)]
pub struct DocumentInfo {
    pub version: String,
    pub page_count: u32,
    pub encrypted: bool,
    pub tagged: bool,
    pub title: Option<String>,
    pub author: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SaveMode {
    /// Append changed page streams after the original bytes (`/Prev` xref).
    #[default]
    Incremental,
    /// Full rewrite with unreferenced objects pruned and streams compressed.
    Compact,
}

/// Where a page lives and what part of it is visible.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PageGeometry {
    pub id: ObjectId,
    /// CropBox ∩ MediaBox: the region PDFium renders.
    pub view_box: Rect,
    /// `/Rotate` normalized to 0, 90, 180 or 270 (clockwise).
    pub rotation: u16,
}

/// A parsed document plus the exact bytes it came from.
#[derive(Debug, Clone)]
pub(crate) struct Pdf {
    pub doc: Document,
    pub bytes: Arc<Vec<u8>>,
}

/// One page's replacement content stream.
pub(crate) type PageContent<'a> = (ObjectId, &'a [u8]);

impl Pdf {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let doc = Document::load_mem(&bytes)?;
        Ok(Self { doc, bytes: Arc::new(bytes) })
    }

    pub fn page_count(&self) -> u32 {
        u32::try_from(self.doc.get_pages().len()).unwrap_or(u32::MAX)
    }

    pub fn page(&self, page: u32) -> Result<PageGeometry, Error> {
        let id = *self.doc.get_pages().get(&page).ok_or(Error::PageOutOfRange { page, count: self.page_count() })?;
        let media = self.inherited_rect(id, b"MediaBox").unwrap_or(US_LETTER);
        let view_box = self
            .inherited_rect(id, b"CropBox")
            .map(|crop| crop.clamp(media))
            .filter(|view| view.area() > 0.0)
            .unwrap_or(media);
        let rotate = self.inherited(id, b"Rotate").and_then(|r| r.as_float().ok());
        let rotate = (rotate.unwrap_or(0.0).round() as i64).rem_euclid(360);
        let rotation = if rotate % 90 == 0 { rotate as u16 } else { 0 };
        Ok(PageGeometry { id, view_box, rotation })
    }

    /// Inheritable page attribute, walking `/Parent` links.
    pub fn inherited(&self, page_id: ObjectId, key: &[u8]) -> Option<&Object> {
        let mut node = page_id;
        for _ in 0..MAX_TREE_DEPTH {
            let dict = self.doc.get_dictionary(node).ok()?;
            if let Ok(value) = dict.get(key) {
                return Some(self.deref(value));
            }
            node = dict.get(b"Parent").and_then(Object::as_reference).ok()?;
        }
        None
    }

    pub fn deref<'a>(&'a self, object: &'a Object) -> &'a Object {
        self.doc.dereference(object).map_or(object, |(_, o)| o)
    }

    fn inherited_rect(&self, page_id: ObjectId, key: &[u8]) -> Option<Rect> {
        let items = self.inherited(page_id, key)?.as_array().ok()?;
        let nums: Vec<f32> = items.iter().filter_map(|o| self.deref(o).as_float().ok()).collect();
        match nums.as_slice() {
            &[x0, y0, x1, y1] => Some(Rect::new(x0, y0, x1, y1)),
            _ => None,
        }
    }

    pub fn info(&self) -> DocumentInfo {
        let tagged = self.doc.catalog().is_ok_and(|c| c.has(b"StructTreeRoot"));
        let info = self.doc.trailer.get(b"Info").ok().map(|o| self.deref(o)).and_then(|o| o.as_dict().ok());
        let field = |key: &[u8]| {
            let bytes = info?.get(key).ok()?.as_str().ok()?;
            Some(String::from_utf8_lossy(bytes).into_owned())
        };
        DocumentInfo {
            version: self.doc.version.clone(),
            page_count: self.page_count(),
            encrypted: self.doc.is_encrypted(),
            tagged,
            title: field(b"Title"),
            author: field(b"Author"),
        }
    }

    /// Points a page at a fresh content stream. The old stream may be shared
    /// with other pages, so it is never modified in place.
    pub fn set_content(&mut self, page_id: ObjectId, content: Vec<u8>) -> Result<(), Error> {
        let stream = self.doc.add_object(Stream::new(Dictionary::new(), content));
        self.doc.get_dictionary_mut(page_id)?.set("Contents", stream);
        Ok(())
    }

    /// Gives the page its own resources without the named XObjects, so a
    /// compact save prunes them when no other page uses them.
    pub fn drop_xobjects(&mut self, page_id: ObjectId, names: &[Vec<u8>]) -> Result<(), Error> {
        if names.is_empty() {
            return Ok(());
        }
        let resources = self.inherited(page_id, b"Resources").and_then(|o| o.as_dict().ok());
        let mut resources = resources.cloned().unwrap_or_default();
        let xobjects = resources.get(b"XObject").ok().map(|o| self.deref(o)).and_then(|o| o.as_dict().ok());
        let mut xobjects = xobjects.cloned().unwrap_or_default();
        for name in names {
            xobjects.remove(name);
        }
        resources.set("XObject", xobjects);
        self.doc.get_dictionary_mut(page_id)?.set("Resources", resources);
        Ok(())
    }

    /// Original bytes followed by an incremental update that holds only the
    /// new page streams and page dictionaries.
    pub fn append(&self, pages: &[PageContent]) -> Result<Vec<u8>, Error> {
        let mut prev = Document::new_from_prev(&self.doc);
        prev.xref_start = self.doc.xref_start;
        let mut update = IncrementalDocument::create_from(self.bytes.to_vec(), prev);
        let delta = &mut update.new_document;
        delta.version.clone_from(&self.doc.version);
        // lopdf regenerates these keys for the new cross-reference section.
        for key in [&b"Type"[..], b"W", b"Index", b"Length", b"Filter", b"DecodeParms", b"XRefStm"] {
            delta.trailer.remove(key);
        }
        for &(page_id, content) in pages {
            let mut page = self.doc.get_dictionary(page_id)?.clone();
            let stream = delta.add_object(Stream::new(Dictionary::new(), content.to_vec()));
            page.set("Contents", stream);
            delta.set_object(page_id, page);
        }
        let mut out = Vec::with_capacity(self.bytes.len() + 4096);
        update.save_to(&mut out)?;
        Ok(out)
    }

    /// Full rewrite of the document with the given page streams.
    pub fn rewrite(&self, pages: &[PageContent], mode: SaveMode) -> Result<Vec<u8>, Error> {
        let mut copy = self.clone();
        for &(page_id, content) in pages {
            copy.set_content(page_id, content.to_vec())?;
        }
        if mode == SaveMode::Compact {
            copy.doc.prune_objects();
            copy.doc.compress();
        }
        let mut out = Vec::new();
        copy.doc.save_to(&mut out)?;
        Ok(out)
    }
}
