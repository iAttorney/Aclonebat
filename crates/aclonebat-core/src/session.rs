//! One open document: page DOMs, transactional edits with undo, physical
//! redaction, previews and saving. Shared by the desktop app, CLI and MCP.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lopdf::ObjectId;
use serde::{Deserialize, Serialize};

use crate::content::{self, Program, Shape};
use crate::dissect::{self, DomNode, PageDom};
use crate::pdf::{DocumentInfo, Pdf, SaveMode};
use crate::rewrite::{self, OpEdits, Patterns, RedactionReport};
use crate::{Error, Rect};

const MAX_UNDO: usize = 100;
/// Bbox shifts at or below this (pt) are not moves.
const MOVE_EPSILON: f32 = 0.01;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    ReplaceText { node_id: String, text: String },
    DeleteNode { node_id: String },
    MoveNode { node_id: String, dx: f32, dy: f32 },
}

#[derive(Debug, Clone, Serialize)]
pub struct EditWarning {
    pub node_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditReport {
    pub applied: usize,
    pub dry_run: bool,
    pub warnings: Vec<EditWarning>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub page_number: u32,
    pub node_id: String,
    pub bbox: Rect,
    pub snippet: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SaveReport {
    pub mode_used: SaveMode,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanAnalysis {
    /// No text, and images cover at least half of the page.
    pub is_scanned: bool,
    pub text_runs: usize,
    pub images: usize,
    pub image_coverage: f32,
}

/// A dissected page and its edit state.
#[derive(Debug, Clone)]
struct Page {
    id: ObjectId,
    program: Program,
    /// DOM of the unedited page; edits are diffs against it.
    base: PageDom,
    dom: PageDom,
    undo: Vec<PageDom>,
    /// Rewritten content stream, when `dom` differs from `base`.
    content: Option<Vec<u8>>,
}

impl Page {
    fn load(pdf: &Pdf, number: u32) -> Result<Self, Error> {
        let geometry = pdf.page(number)?;
        let (program, elements) = content::interpret(pdf, geometry.id)?;
        let base = dissect::dissect(number, geometry.view_box, geometry.rotation, &elements);
        Ok(Self { id: geometry.id, program, dom: base.clone(), base, undo: Vec::new(), content: None })
    }

    /// The content stream for `dom`, or `None` when it equals the base.
    /// Fails if a replacement cannot be encoded by its font.
    fn rewrite(&self, dom: &PageDom) -> Result<Option<Vec<u8>>, Error> {
        let edits = self.op_edits(dom);
        if edits.is_empty() { Ok(None) } else { rewrite::rewrite(&self.program, &edits).map(Some) }
    }

    /// Per-operator edits from the difference between `base` and `dom`.
    fn op_edits(&self, dom: &PageDom) -> OpEdits {
        let current: HashMap<&str, &DomNode> = dom.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
        let mut edits = OpEdits::new();
        for old in &self.base.nodes {
            let Some(new) = current.get(old.id.as_str()) else {
                for &i in &old.ops {
                    edits.entry(i).or_default().delete = true;
                }
                continue;
            };
            if let (Some(before), Some(after)) = (old.content.text(), new.content.text())
                && before.text != after.text
            {
                for (i, text) in rewrite::distribute(&self.program, &old.ops, &after.text) {
                    edits.entry(i).or_default().text = Some(text);
                }
            }
            // Measured on the top-left corner.
            let (dx, dy) = (new.bbox.x0 - old.bbox.x0, new.bbox.y1 - old.bbox.y1);
            if dx.abs() > MOVE_EPSILON || dy.abs() > MOVE_EPSILON {
                for &i in &old.ops {
                    edits.entry(i).or_default().delta = Some((dx, dy));
                }
            }
        }
        edits
    }
}

/// Input for dissecting a page without holding the session.
#[derive(Debug)]
pub struct PendingPage {
    pdf: Arc<Pdf>,
    number: u32,
}

impl PendingPage {
    pub fn load(self) -> Result<LoadedPage, Error> {
        let page = Page::load(&self.pdf, self.number)?;
        Ok(LoadedPage { pdf: self.pdf, number: self.number, page })
    }
}

#[derive(Debug)]
pub struct LoadedPage {
    pdf: Arc<Pdf>,
    number: u32,
    page: Page,
}

#[derive(Debug)]
pub struct Session {
    source: Option<PathBuf>,
    pdf: Arc<Pdf>,
    pages: HashMap<u32, Page>,
    redacted: bool,
    /// Edited document bytes, valid until the next change.
    edited: Option<Arc<Vec<u8>>>,
}

impl Session {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let path = path.as_ref();
        let mut session = Self::from_bytes(std::fs::read(path)?)?;
        session.source = Some(path.to_path_buf());
        Ok(session)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, Error> {
        let pdf = Arc::new(Pdf::from_bytes(bytes)?);
        Ok(Self { source: None, pdf, pages: HashMap::new(), redacted: false, edited: None })
    }

    pub fn info(&self) -> DocumentInfo {
        self.pdf.info()
    }

    /// Work needed to dissect `number`, or `None` when it is already loaded.
    pub fn pending(&self, number: u32) -> Option<PendingPage> {
        (!self.pages.contains_key(&number)).then(|| PendingPage { pdf: Arc::clone(&self.pdf), number })
    }

    /// Accepts a background result unless the document changed meanwhile.
    pub fn adopt(&mut self, loaded: LoadedPage) {
        if Arc::ptr_eq(&self.pdf, &loaded.pdf) {
            self.pages.entry(loaded.number).or_insert(loaded.page);
        }
    }

    fn load(&mut self, number: u32) -> Result<&mut Page, Error> {
        if !self.pages.contains_key(&number) {
            let page = Page::load(&self.pdf, number)?;
            self.pages.insert(number, page);
        }
        self.pages.get_mut(&number).ok_or(Error::PageOutOfRange { page: number, count: self.pdf.page_count() })
    }

    /// The current (edited) DOM of a page.
    pub fn page(&mut self, number: u32) -> Result<&PageDom, Error> {
        Ok(&self.load(number)?.dom)
    }

    pub fn undo_depth(&self, number: u32) -> usize {
        self.pages.get(&number).map_or(0, |p| p.undo.len())
    }

    /// Applies `ops` as one transaction. A dry run validates (including
    /// font encoding) and reports warnings without changing anything.
    pub fn apply(&mut self, number: u32, ops: &[EditOp], dry_run: bool) -> Result<EditReport, Error> {
        let page = self.load(number)?;
        let mut dom = page.dom.clone();
        let mut warnings = Vec::new();
        for op in ops {
            warnings.extend(apply_op(&mut dom, &page.base, op)?);
        }
        let content = page.rewrite(&dom)?;
        if !dry_run {
            page.undo.push(std::mem::replace(&mut page.dom, dom));
            if page.undo.len() > MAX_UNDO {
                page.undo.remove(0);
            }
            page.content = content;
            self.edited = None;
        }
        Ok(EditReport { applied: ops.len(), dry_run, warnings })
    }

    pub fn undo(&mut self, number: u32) -> Result<(), Error> {
        let page = self.load(number)?;
        let previous = page.undo.pop().ok_or(Error::NothingToUndo(number))?;
        page.content = page.rewrite(&previous)?;
        page.dom = previous;
        self.edited = None;
        Ok(())
    }

    pub fn search(&mut self, query: &str) -> Result<Vec<SearchHit>, Error> {
        let needle = query.to_lowercase();
        let mut hits = Vec::new();
        for number in 1..=self.pdf.page_count() {
            for node in &self.page(number)?.nodes {
                if let Some(text) = node.content.text().filter(|t| t.text.to_lowercase().contains(&needle)) {
                    let snippet = text.text.clone();
                    hits.push(SearchHit { page_number: number, node_id: node.id.clone(), bbox: node.bbox, snippet });
                }
            }
        }
        Ok(hits)
    }

    pub fn detect_scan(&self, number: u32) -> Result<ScanAnalysis, Error> {
        let geometry = self.pdf.page(number)?;
        let (_, elements) = content::interpret(&self.pdf, geometry.id)?;
        let text_runs = elements.iter().filter(|e| matches!(e.shape, Shape::Text { .. })).count();
        let images: Vec<f32> =
            elements.iter().filter(|e| matches!(e.shape, Shape::Image)).map(|e| e.bbox.area()).collect();
        let page_area = geometry.view_box.area();
        let image_coverage = if page_area > 0.0 { (images.iter().sum::<f32>() / page_area).min(1.0) } else { 0.0 };
        let is_scanned = text_runs == 0 && !images.is_empty() && image_coverage >= 0.5;
        Ok(ScanAnalysis { is_scanned, text_runs, images: images.len(), image_coverage })
    }

    /// Physically removes content under `rects` or matching `patterns`, draws
    /// black boxes over `rects`, and verifies nothing matching survives.
    /// Refuses while the page has unsaved edits; the page is re-baselined.
    pub fn redact(&mut self, number: u32, rects: &[Rect], patterns: &[String]) -> Result<RedactionReport, Error> {
        if self.pages.get(&number).is_some_and(|p| p.content.is_some()) {
            return Err(Error::PendingEdits(number));
        }
        let patterns = Patterns::new(patterns);
        let geometry = self.pdf.page(number)?;
        let (program, elements) = content::interpret(&self.pdf, geometry.id)?;
        let edits = rewrite::redaction_edits(&elements, rects, &patterns);
        if edits.is_empty() && rects.is_empty() {
            return Ok(RedactionReport { removed_ops: 0, verified_clean: true });
        }
        let redacted = rewrite::redact(&program, &edits, rects)?;
        let pdf = Arc::make_mut(&mut self.pdf);
        pdf.set_content(geometry.id, redacted)?;
        pdf.drop_xobjects(geometry.id, &rewrite::removed_xobjects(&program, &edits))?;
        self.pages.remove(&number);
        self.redacted = true;
        self.edited = None;
        let (_, remaining) = content::interpret(&self.pdf, geometry.id)?;
        let verified_clean = !remaining.iter().any(|e| match &e.shape {
            Shape::Text { text, .. } => patterns.matches(text) || rects.iter().any(|r| r.intersects(e.bbox)),
            Shape::Image | Shape::Path { .. } => false,
        });
        Ok(RedactionReport { removed_ops: edits.len(), verified_clean })
    }

    /// Bytes of the edited document (cheap to clone). The original bytes
    /// when nothing changed, otherwise an incremental update of them.
    pub fn edited_bytes(&mut self) -> Result<Arc<Vec<u8>>, Error> {
        if let Some(bytes) = &self.edited {
            return Ok(Arc::clone(bytes));
        }
        let mut contents: Vec<(ObjectId, &[u8])> =
            self.pages.values().filter_map(|p| Some((p.id, p.content.as_deref()?))).collect();
        contents.sort_by_key(|(id, _)| *id);
        let bytes = match (contents.is_empty() && !self.redacted, self.appendable()) {
            (true, _) => Arc::clone(&self.pdf.bytes),
            (false, true) => Arc::new(self.pdf.append(&contents)?),
            (false, false) => Arc::new(self.pdf.rewrite(&contents, SaveMode::Incremental)?),
        };
        self.edited = Some(Arc::clone(&bytes));
        Ok(bytes)
    }

    /// An incremental update would keep redacted content recoverable, and
    /// lopdf cannot append to encrypted files.
    fn appendable(&self) -> bool {
        !self.redacted && !self.pdf.doc.is_encrypted()
    }

    /// Writes the edited document; never over the file it was opened from.
    pub fn save(&mut self, output: impl AsRef<Path>, mode: SaveMode) -> Result<SaveReport, Error> {
        let output = output.as_ref();
        if self.source.as_deref().is_some_and(|source| same_file(source, output)) {
            return Err(Error::WouldOverwriteOriginal(output.to_path_buf()));
        }
        let (mode_used, warnings) = match (mode, self.appendable()) {
            (SaveMode::Incremental, true) => (SaveMode::Incremental, Vec::new()),
            (SaveMode::Incremental, false) => {
                let why = if self.redacted {
                    "after redaction (it would keep redacted content recoverable)"
                } else {
                    "for encrypted documents"
                };
                (SaveMode::Compact, vec![format!("incremental save unavailable {why}; wrote a compact rewrite")])
            }
            (SaveMode::Compact, _) => (SaveMode::Compact, Vec::new()),
        };
        let bytes = match mode_used {
            SaveMode::Incremental => self.edited_bytes()?,
            SaveMode::Compact => {
                let contents: Vec<(ObjectId, &[u8])> =
                    self.pages.values().filter_map(|p| Some((p.id, p.content.as_deref()?))).collect();
                Arc::new(self.pdf.rewrite(&contents, SaveMode::Compact)?)
            }
        };
        std::fs::write(output, bytes.as_slice())?;
        Ok(SaveReport { mode_used, warnings })
    }
}

/// Compares canonical paths; a not-yet-existing output resolves via its parent.
fn same_file(source: &Path, output: &Path) -> bool {
    let canonical = |p: &Path| {
        p.canonicalize().ok().or_else(|| {
            let parent = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
            Some(parent.canonicalize().ok()?.join(p.file_name()?))
        })
    };
    match (canonical(source), canonical(output)) {
        (Some(a), Some(b)) => a == b,
        _ => source == output,
    }
}

/// Applies one edit to `dom`; returns a warning when replacement text will
/// likely overflow its box.
fn apply_op(dom: &mut PageDom, base: &PageDom, op: &EditOp) -> Result<Option<EditWarning>, Error> {
    let id = match op {
        EditOp::ReplaceText { node_id, .. } | EditOp::DeleteNode { node_id } | EditOp::MoveNode { node_id, .. } => {
            node_id
        }
    };
    let node = dom.nodes.iter_mut().find(|n| n.id == *id).ok_or_else(|| Error::NodeNotFound(id.clone()))?;
    if !node.editable() {
        return Err(Error::ReadOnly(id.clone()));
    }
    match op {
        EditOp::ReplaceText { text, .. } => {
            let original = base.nodes.iter().find(|n| n.id == *id).and_then(|n| n.content.text());
            let capacity = original.map_or(0, |t| t.text.chars().count());
            let bbox = node.bbox;
            let current = node.content.text_mut().ok_or_else(|| Error::NotText(id.clone()))?;
            let warning = overflows(text, bbox, current.size, capacity).then(|| EditWarning {
                node_id: id.clone(),
                message: format!(
                    "text overflow: {} characters likely exceed the {:.0}×{:.0}pt box",
                    text.chars().count(),
                    bbox.width(),
                    bbox.height()
                ),
            });
            current.text.clone_from(text);
            Ok(warning)
        }
        EditOp::DeleteNode { .. } => {
            dom.nodes.retain(|n| n.id != *id && !n.is_child_of(id));
            Ok(None)
        }
        EditOp::MoveNode { dx, dy, .. } => {
            for n in dom.nodes.iter_mut().filter(|n| n.id == *id || n.is_child_of(id)) {
                n.bbox = n.bbox.translate(*dx, *dy);
            }
            Ok(None)
        }
    }
}

/// Text does not reflow, so estimate whether it fits: about 0.5 em per
/// character and 1.2 em per line, but never less room than the original text.
fn overflows(text: &str, bbox: Rect, size: f32, original_chars: usize) -> bool {
    let size = size.max(1.0);
    let per_line = (bbox.width() / (size * 0.5)).floor().max(1.0);
    let lines = (bbox.height() / (size * 1.2)).floor().max(1.0);
    let capacity = ((per_line * lines) as usize).max(original_chars);
    text.chars().count() > capacity
}
