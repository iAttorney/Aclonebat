use aclonebat_pde::move_ops::PreparedPage;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use aclonebat_cos::{CosDocument, CosError, DocumentInfo, SaveMode};
use aclonebat_dissect::{PageDom, dissect_page};
use aclonebat_edit::{
    EditError, EditOp, EditReport, RedactionReport, UndoStack, apply_dom_edits, plan_redactions,
    verify_redaction,
};
use aclonebat_ocr::{ScanAnalysis, detect_scanned_page};
use aclonebat_pde::{
    PageOpEdits, PdeError, Rect, apply_page_op_edits, extract_page_pde,
    redact::redact_page_content_with_patterns,
};
use aclonebat_render::{PdfRenderer, RenderCache, RenderError, RenderKey, RenderSource};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use aclonebat_cos::{DocumentInfo as PdfDocumentInfo, SaveMode as PdfSaveMode};
pub use aclonebat_dissect::{DomNode, NodeKind, PageDom as DissectedPageDom, TextStyle};
pub use aclonebat_edit::{
    EditOp as SemanticEditOp, EditReport as SemanticEditReport, OverflowPolicy,
    RedactionReport as PdfRedactionReport,
};
pub use aclonebat_ocr::ScanAnalysis as PageScanAnalysis;
pub use aclonebat_pde::Rect as PdfRect;

/// Positional tolerance (points) below which a bbox shift is not a move.
const MOVE_EPSILON_PT: f32 = 0.01;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error(transparent)]
    Cos(#[from] CosError),
    #[error(transparent)]
    Pde(#[from] PdeError),
    #[error(transparent)]
    Edit(#[from] EditError),
    #[error(transparent)]
    Render(#[from] RenderError),
    #[error("Refusing to overwrite the original PDF ({0}); choose a different output path")]
    WouldOverwriteOriginal(PathBuf),
    #[error(
        "page {0} has pending edits; undo edits on page {0} before redacting (redaction is planned against the original page content)"
    )]
    PendingEdits(u32),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub page_number: u32,
    pub node_id: String,
    pub bbox: Rect,
    pub snippet: String,
}

/// Outcome of [`DocumentSession::save`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SaveReport {
    /// Mode actually written (may differ from the requested mode).
    pub mode_used: SaveMode,
    pub warnings: Vec<String>,
}

/// In-memory serialization of the edited document for one revision.
struct EditedSnapshot {
    revision: u64,
    bytes: Arc<Vec<u8>>,
}

pub struct PageInspection {
    base: Arc<CosDocument>,
    page: u32,
}

pub struct InspectedPage {
    base: Arc<CosDocument>,
    dom: PageDom,
    prepared: Arc<PreparedPage>,
}

impl PageInspection {
    pub fn run(self) -> Result<InspectedPage, CoreError> {
        let mut cache = aclonebat_pde::FontCache::default();
        let (pde, decoded) =
            aclonebat_pde::extract_page_program(&self.base, self.page, &mut cache)?;
        let prepared = Arc::new(decoded.prepare(&self.base, &mut cache));
        Ok(InspectedPage {
            base: self.base,
            dom: dissect_page(&pde),
            prepared,
        })
    }
}

/// Immutable input for a render outside the document session lock.
pub struct PagePreview {
    page: u32,
    base: Arc<CosDocument>,
    edits: Option<PageOpEdits>,
    prepared: Option<Arc<PreparedPage>>,
    full: Option<Arc<Vec<u8>>>,
}

impl PagePreview {
    fn bytes(&self) -> Result<Vec<u8>, CoreError> {
        if let Some(bytes) = &self.full {
            return Ok(bytes.as_ref().clone());
        }
        if let Some(edits) = &self.edits
            && !(edits.moves.is_empty()
                && edits.deletions.is_empty()
                && edits.replacements.is_empty())
        {
            let content = match &self.prepared {
                Some(prepared) => prepared.preview_content(edits)?,
                None => PreparedPage::load(&self.base, self.page)?.preview_content(edits)?,
            };
            if let Some(content) = content {
                return Ok(self.base.preview_bytes(self.page, content)?);
            }
        }
        Ok(self
            .base
            .original_bytes()
            .ok_or(CosError::MissingBase)?
            .as_ref()
            .clone())
    }

}

/// One owner per desktop process. Serialize PDFium load, render and drop
/// together, independently of inspection, edits and undo.
#[derive(Default)]
pub struct PreviewRenderer {
    loaded: Option<(Weak<PagePreview>, PdfRenderer)>,
}

impl PreviewRenderer {
    pub fn render(
        &mut self,
        preview: &Arc<PagePreview>,
        dpi: f32,
        region: Option<[u32; 4]>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<u8>, CoreError> {
        let key = Arc::downgrade(preview);
        if let Some((loaded, renderer)) = &self.loaded
            && loaded.ptr_eq(&key)
        {
            return Ok(renderer.render_frame(preview.page, dpi, region, cancelled)?);
        }
        let renderer = PdfRenderer::from_bytes(preview.bytes()?)?;
        let bytes = renderer.render_frame(preview.page, dpi, region, cancelled)?;
        // Speculation should not displace the active page's document.
        if cancelled.is_none() {
            self.loaded = Some((key, renderer));
        }
        Ok(bytes)
    }
}

/// Unified local session for a single open PDF document.
/// Shared identically by the Tauri v2 GUI, CLI, and local stdio MCP server.
///
/// `cos` is the pristine base document: DOM edits never mutate it. The edited
/// document is built on demand (clone of `cos` + each dirty page's DOM diff)
/// for rendering and saving. Only redaction changes `cos`, after which the
/// redacted page is re-baselined.
pub struct DocumentSession {
    source_path: PathBuf,
    cos: Arc<CosDocument>,
    previews: VecDeque<Arc<PagePreview>>,
    prepared: VecDeque<(u32, Arc<PreparedPage>)>,
    fonts: aclonebat_pde::FontCache,
    original_doms: HashMap<u32, PageDom>,
    dom_cache: HashMap<u32, PageDom>,
    undo_stacks: HashMap<u32, UndoStack>,
    /// Bumped on every state change (apply, undo, redact).
    revision: u64,
    /// True once any page was physically redacted in this session.
    redacted: bool,
    edited: Option<EditedSnapshot>,
    renderer: Option<PdfRenderer>,
    render_cache: RenderCache,
}

impl DocumentSession {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let source_path = path.as_ref().to_path_buf();
        let cos = CosDocument::open(&source_path)?;
        Ok(Self::with_base(source_path, cos))
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        let cos = CosDocument::from_bytes(bytes)?;
        Ok(Self::with_base(PathBuf::new(), cos))
    }

    fn with_base(source_path: PathBuf, cos: CosDocument) -> Self {
        Self {
            source_path,
            cos: Arc::new(cos),
            previews: VecDeque::new(),
            prepared: VecDeque::new(),
            fonts: aclonebat_pde::FontCache::default(),
            original_doms: HashMap::new(),
            dom_cache: HashMap::new(),
            undo_stacks: HashMap::new(),
            revision: 0,
            redacted: false,
            edited: None,
            renderer: None,
            render_cache: RenderCache::default(),
        }
    }

    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    pub fn info(&self) -> DocumentInfo {
        self.cos.info()
    }

    /// Monotonic counter identifying the current edit state.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn inspect_page(&mut self, page_number: u32) -> Result<&PageDom, CoreError> {
        if !self.dom_cache.contains_key(&page_number) {
            let pde =
                aclonebat_pde::extract_page_with_fonts(&self.cos, page_number, &mut self.fonts)?;
            let dom = dissect_page(&pde);
            self.dom_cache.insert(page_number, dom);
        }
        Ok(&self.dom_cache[&page_number])
    }

    /// Background dissection reads an immutable snapshot without borrowing
    /// the session. Only a still-current result may populate the cache.
    pub fn pending_inspection(&self, page: u32) -> Option<PageInspection> {
        (!self.dom_cache.contains_key(&page)).then(|| PageInspection {
            base: Arc::clone(&self.cos),
            page,
        })
    }

    pub fn accept_inspection(&mut self, result: InspectedPage) {
        if Arc::ptr_eq(&self.cos, &result.base) {
            let page = result.dom.page_number;
            self.dom_cache.entry(page).or_insert(result.dom);
            self.prepared.retain(|(number, _)| *number != page);
            self.prepared.push_front((page, result.prepared));
            self.prepared.truncate(2);
        }
    }

    /// Snapshot only the requested page's diff. Reuse the snapshot and
    /// loaded PDFium document for subsequent zoom levels.
    pub fn page_preview(&mut self, page: u32) -> Result<Arc<PagePreview>, CoreError> {
        if let Some(preview) = self.previews.iter().find(|item| item.page == page) {
            return Ok(preview.clone());
        }
        let edits = self
            .original_doms
            .get(&page)
            .zip(self.dom_cache.get(&page))
            .map(|(original, current)| build_page_op_edits(original, current));
        // Redacted bytes must never be paired with the pristine file.
        let full = if self.redacted || self.cos.inner().is_encrypted() {
            Some(self.edited_bytes()?)
        } else {
            None
        };
        let preview = Arc::new(PagePreview {
            page,
            base: Arc::clone(&self.cos),
            prepared: self
                .prepared
                .iter()
                .find(|(number, _)| *number == page)
                .map(|(_, prepared)| Arc::clone(prepared)),
            edits,
            full,
        });
        self.previews.push_front(preview.clone());
        self.previews.truncate(2);
        Ok(preview)
    }

    pub fn search(&mut self, query: &str) -> Result<Vec<SearchHit>, CoreError> {
        let needle = query.to_lowercase();
        let total = self.cos.page_count();
        let mut hits = Vec::new();

        for page_number in 1..=total {
            let dom = self.inspect_page(page_number)?;
            for node in &dom.nodes {
                if let Some(ref text) = node.text
                    && text.to_lowercase().contains(&needle)
                {
                    hits.push(SearchHit {
                        page_number,
                        node_id: node.id.clone(),
                        bbox: node.bbox,
                        snippet: text.clone(),
                    });
                }
            }
        }
        Ok(hits)
    }

    /// Reject unsupported glyphs before advancing the revision or undo
    /// stack. A failed preview must not strand the session in an unsavable state.
    fn validate_text(&self, page: u32, ops: &[EditOp]) -> Result<(), CoreError> {
        let mut edits = PageOpEdits::default();
        let original = self
            .original_doms
            .get(&page)
            .unwrap_or(&self.dom_cache[&page]);
        for op in ops {
            if let EditOp::ReplaceText { node_id, text, .. } = op
                && let Some(node) = original.nodes.iter().find(|n| n.id == *node_id)
                && node.text.as_ref() != Some(text)
            {
                edits
                    .replacements
                    .push((node.source_op_indices.clone(), text.clone()));
            }
        }
        if !edits.replacements.is_empty() {
            if let Some((_, prepared)) = self.prepared.iter().find(|(number, _)| *number == page) {
                prepared.validate_replacements(&edits)?;
            } else {
                PreparedPage::load(&self.cos, page)?.validate_replacements(&edits)?;
            }
        }
        Ok(())
    }

    pub fn apply_edits(
        &mut self,
        page_number: u32,
        ops: &[EditOp],
        dry_run: bool,
    ) -> Result<EditReport, CoreError> {
        self.inspect_page(page_number)?;
        self.validate_text(page_number, ops)?;
        let dom = self
            .dom_cache
            .get_mut(&page_number)
            .expect("inspect_page caches the page DOM");
        // Inspecting or searching a page needs only one DOM. Keep a baseline
        // for write-back only when a transaction can modify the page.
        if !dry_run {
            self.original_doms
                .entry(page_number)
                .or_insert_with(|| dom.clone());
        }
        let undo = self.undo_stacks.entry(page_number).or_default();
        let report = apply_dom_edits(dom, ops, dry_run, Some(undo))?;
        if !dry_run {
            self.bump_revision(page_number);
        }
        Ok(report)
    }

    pub fn undo(&mut self, page_number: u32) -> Result<(), CoreError> {
        let prev = self
            .undo_stacks
            .entry(page_number)
            .or_default()
            .pop()?;
        self.dom_cache.insert(page_number, prev);
        self.bump_revision(page_number);
        Ok(())
    }

    /// Number of undoable edit transactions on a page.
    pub fn page_undo_depth(&self, page_number: u32) -> usize {
        self.undo_stacks.get(&page_number).map_or(0, UndoStack::len)
    }

    /// Analyzes whether a page is a raster scan requiring offline OCR.
    pub fn detect_scan(&self, page_number: u32) -> Result<ScanAnalysis, CoreError> {
        let pde = extract_page_pde(&self.cos, page_number)?;
        Ok(detect_scanned_page(&pde))
    }

    /// Physically excises text operators matching `rects` or `patterns` from a page's
    /// PDF content stream, draws opaque black redaction boxes, re-baselines the page,
    /// and verifies 0 residual matches remain.
    ///
    /// Refuses with [`CoreError::PendingEdits`] when the page has DOM edits, since the
    /// plan is computed from (and applied to) the original page content.
    pub fn redact_page(
        &mut self,
        page_number: u32,
        rects: &[Rect],
        patterns: &[String],
        label: Option<&str>,
    ) -> Result<RedactionReport, CoreError> {
        self.inspect_page(page_number)?;
        if self.page_has_pending_edits(page_number) {
            return Err(CoreError::PendingEdits(page_number));
        }
        let original = self
            .original_doms
            .get(&page_number)
            .unwrap_or(&self.dom_cache[&page_number]);
        let plan = plan_redactions(original, rects, patterns);
        let outcome = redact_page_content_with_patterns(
            Arc::make_mut(&mut self.cos),
            page_number,
            &plan.op_indices,
            &plan.rects,
            patterns,
            label,
        )?;
        let excised_ops = outcome.excised_text_ops
            + outcome.removed_do_ops.len()
            + outcome.removed_path_ops.len()
            + outcome.removed_inline_image_ops.len();

        // Re-baseline: the redacted content is the new original for this page.
        self.previews.clear();
        self.prepared.clear();
        self.dom_cache.remove(&page_number);
        self.original_doms.remove(&page_number);
        self.undo_stacks.remove(&page_number);
        self.redacted = true;
        self.bump_revision(page_number);

        let refreshed = self.inspect_page(page_number)?;
        let verified_clean = verify_redaction(refreshed, patterns);
        Ok(RedactionReport {
            excised_ops,
            redacted_nodes: plan.node_ids,
            verified_clean,
        })
    }

    /// Renders the CURRENT (edited) state of a page to PNG.
    ///
    /// Renders are cached per (page, normalized DPI, revision, crop); the
    /// PDFium binding and the loaded document are reused across calls.
    pub fn render_page_png(
        &mut self,
        page_number: u32,
        dpi: f32,
        crop: Option<Rect>,
    ) -> Result<Vec<u8>, CoreError> {
        let key = RenderKey::new(page_number, dpi, self.revision, crop);
        if let Some(png) = self.render_cache.get(&key) {
            return Ok(png.as_ref().clone());
        }

        let source = if self.revision == 0 && !self.source_path.as_os_str().is_empty() {
            RenderSource::File(self.source_path.clone())
        } else {
            RenderSource::Bytes(self.edited_bytes()?)
        };
        let renderer = match &mut self.renderer {
            Some(renderer) => renderer,
            empty => empty.insert(PdfRenderer::new()?),
        };
        let png = renderer.render_page_png(self.revision, &source, page_number, dpi, crop)?;
        self.render_cache.insert(key, Arc::new(png.clone()));
        Ok(png)
    }

    /// Writes the edited document to `output`. The base document and the
    /// session's edit state are left untouched, so saving is repeatable.
    ///
    /// Refuses to write over the source PDF. After any redaction an
    /// incremental save would keep the redacted content recoverable in the
    /// earlier revision, so a full `Compact` rewrite is forced instead.
    pub fn save(&mut self, output: impl AsRef<Path>, mode: SaveMode) -> Result<SaveReport, CoreError> {
        let output = output.as_ref();
        if self.is_source_path(output) {
            return Err(CoreError::WouldOverwriteOriginal(output.to_path_buf()));
        }

        let (mut doc, mut warnings) = self.build_edited_document()?;
        let mut requested = mode;
        if self.redacted && requested == SaveMode::Incremental {
            requested = SaveMode::Compact;
            warnings.push(
                "incremental save disabled after redaction (it would keep redacted content recoverable); wrote a full compact rewrite instead".to_string(),
            );
        }
        let mode_used = doc.save(output, requested)?;
        if mode_used != requested {
            warnings.push(format!(
                "{requested:?} save unavailable for this document; wrote {mode_used:?} instead"
            ));
        }
        Ok(SaveReport {
            mode_used,
            warnings,
        })
    }

    fn bump_revision(&mut self, page_number: u32) {
        self.revision += 1;
        self.render_cache.advance_revision(page_number, self.revision);
        self.edited = None;
        self.previews.retain(|item| item.page != page_number);
    }

    fn page_has_pending_edits(&self, page_number: u32) -> bool {
        match (
            self.original_doms.get(&page_number),
            self.dom_cache.get(&page_number),
        ) {
            (Some(orig), Some(curr)) => {
                let edits = build_page_op_edits(orig, curr);
                !edits.replacements.is_empty()
                    || !edits.deletions.is_empty()
                    || !edits.moves.is_empty()
            }
            _ => false,
        }
    }

    /// Serialized edited document for the current revision (cached).
    fn edited_bytes(&mut self) -> Result<Arc<Vec<u8>>, CoreError> {
        if let Some(snapshot) = &self.edited
            && snapshot.revision == self.revision
        {
            return Ok(Arc::clone(&snapshot.bytes));
        }
        let (mut doc, _warnings) = self.build_edited_document()?;
        let bytes = Arc::new(doc.to_bytes()?);
        self.edited = Some(EditedSnapshot {
            revision: self.revision,
            bytes: Arc::clone(&bytes),
        });
        Ok(bytes)
    }

    /// Clones the pristine base and applies every dirty page's DOM diff.
    fn build_edited_document(&self) -> Result<(CosDocument, Vec<String>), CoreError> {
        let mut doc = self.cos.as_ref().clone();
        let mut warnings = Vec::new();
        let mut pages: Vec<u32> = self.original_doms.keys().copied().collect();
        pages.sort_unstable();
        for page_number in pages {
            let (Some(orig), Some(curr)) = (
                self.original_doms.get(&page_number),
                self.dom_cache.get(&page_number),
            ) else {
                continue;
            };
            let edits = build_page_op_edits(orig, curr);
            if !edits.replacements.is_empty()
                || !edits.deletions.is_empty()
                || !edits.moves.is_empty()
            {
                warnings.extend(apply_page_op_edits(&mut doc, page_number, &edits)?);
            }
        }
        Ok((doc, warnings))
    }

    fn is_source_path(&self, output: &Path) -> bool {
        if self.source_path.as_os_str().is_empty() {
            return false;
        }
        match (canonical_output_path(output), self.source_path.canonicalize()) {
            (Some(out), Ok(src)) => out == src,
            // If the source cannot be resolved, fall back to a literal comparison.
            _ => output == self.source_path,
        }
    }
}

/// Canonicalizes `path`, or — when it does not exist yet — its parent
/// directory joined with the file name.
fn canonical_output_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = path.canonicalize() {
        return Some(canonical);
    }
    let file_name = path.file_name()?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Some(parent.canonicalize().ok()?.join(file_name))
}

/// Derives content-stream edits from the difference between a page's
/// original DOM and its edited DOM.
///
/// - deleted node → all its source ops are deleted
/// - changed text (any kind except a `Table` parent, whose text is `None`)
///   → replacement of its source ops with the new text
/// - shifted node → move of its source ops
///
/// Move deltas are measured on the TOP-LEFT edge `(x0, y1)`: text reflow with
/// `OverflowPolicy::Auto` grows a box downward by lowering `y0`, and
/// `ShrinkToFit` only changes the font size, so neither may produce a move.
/// Nodes without source ops (synthetic nodes) are skipped.
fn build_page_op_edits(orig: &PageDom, curr: &PageDom) -> PageOpEdits {
    let curr_by_id: HashMap<&str, &DomNode> =
        curr.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut edits = PageOpEdits::default();

    for orig_node in &orig.nodes {
        let ops = &orig_node.source_op_indices;
        if ops.is_empty() {
            continue;
        }
        let Some(curr_node) = curr_by_id.get(orig_node.id.as_str()) else {
            edits.deletions.extend_from_slice(ops);
            continue;
        };
        if orig_node.kind != NodeKind::Table && curr_node.text != orig_node.text {
            let new_text = curr_node.text.clone().unwrap_or_default();
            edits.replacements.push((ops.clone(), new_text));
        }
        let dx = curr_node.bbox.x0 - orig_node.bbox.x0;
        let dy = curr_node.bbox.y1 - orig_node.bbox.y1;
        if dx.abs() > MOVE_EPSILON_PT || dy.abs() > MOVE_EPSILON_PT {
            edits.moves.push((ops.clone(), dx, dy));
        }
    }
    edits.deletions.sort_unstable();
    edits.deletions.dedup();
    edits
}

#[cfg(test)]
mod tests {
    use aclonebat_render::RenderCache;
    use lopdf::content::{Content, Operation};
    use lopdf::{Document, Object, Stream, dictionary};

    use super::*;

    /// One page with two separate text blocks, each shown by one `Tj`.
    fn sample_pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font_id = doc.add_object(dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "BaseFont" => "Helvetica",
            "Encoding" => "WinAnsiEncoding",
        });
        let resources_id = doc.add_object(dictionary! { "Font" => dictionary! { "F1" => font_id } });
        let operations = vec![
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 700.into()]),
            Operation::new("Tj", vec![Object::string_literal("Hello world")]),
            Operation::new("ET", vec![]),
            Operation::new("BT", vec![]),
            Operation::new("Tf", vec!["F1".into(), 12.into()]),
            Operation::new("Td", vec![72.into(), 400.into()]),
            Operation::new("Tj", vec![Object::string_literal("Second block")]),
            Operation::new("ET", vec![]),
        ];
        let content_id = doc.add_object(Stream::new(
            dictionary! {},
            Content { operations }.encode().unwrap(),
        ));
        let page_id = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "Contents" => content_id,
            "Resources" => resources_id,
            "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
        });
        doc.set_object(
            pages_id,
            dictionary! { "Type" => "Pages", "Kids" => vec![page_id.into()], "Count" => 1 },
        );
        let catalog_id = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog_id);
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("aclonebat-core-tests-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    fn first_node_id(session: &mut DocumentSession) -> String {
        let dom = session.inspect_page(1).unwrap();
        dom.nodes
            .iter()
            .find(|n| n.text.as_deref().is_some_and(|t| t.contains("Hello")))
            .expect("Hello node")
            .id
            .clone()
    }

    fn page_content(bytes: &[u8]) -> Vec<u8> {
        let cos = CosDocument::from_bytes(bytes).unwrap();
        cos.inner().get_page_content(cos.page_id(1).unwrap()).unwrap()
    }

    fn move_op(id: &str) -> EditOp {
        EditOp::MoveNode {
            node_id: id.into(),
            dx: 15.0,
            dy: -20.0,
        }
    }

    #[test]
    fn previews_do_not_stack_moves_into_the_saved_document() {
        let pdf = sample_pdf();

        let mut once = DocumentSession::from_bytes(&pdf).unwrap();
        let id = first_node_id(&mut once);
        once.apply_edits(1, &[move_op(&id)], false).unwrap();
        let out_once = temp_path("once.pdf");
        once.save(&out_once, SaveMode::Compact).unwrap();

        let mut previewed = DocumentSession::from_bytes(&pdf).unwrap();
        previewed.apply_edits(1, &[move_op(&id)], false).unwrap();
        // Rendering builds the edited bytes (PDFium may be absent in tests).
        let _ = previewed.render_page_png(1, 96.0, None);
        let _ = previewed.render_page_png(1, 120.0, None);
        let out_twice = temp_path("previewed.pdf");
        previewed.save(&out_twice, SaveMode::Compact).unwrap();
        previewed.save(&out_twice, SaveMode::Compact).unwrap();

        let a = page_content(&std::fs::read(&out_once).unwrap());
        let b = page_content(&std::fs::read(&out_twice).unwrap());
        assert_eq!(a, b);
        assert_ne!(a, page_content(&pdf), "the move must be written");
    }

    #[test]
    fn move_then_undo_restores_original_content() {
        let pdf = sample_pdf();
        let mut session = DocumentSession::from_bytes(&pdf).unwrap();
        let id = first_node_id(&mut session);
        session.apply_edits(1, &[move_op(&id)], false).unwrap();
        assert_eq!(session.page_undo_depth(1), 1);
        let moved = session.edited_bytes().unwrap();
        assert_ne!(page_content(&moved), page_content(&pdf));

        session.undo(1).unwrap();
        assert_eq!(session.page_undo_depth(1), 0);
        let restored = session.edited_bytes().unwrap();
        assert_eq!(page_content(&restored), page_content(&pdf));

        let out = temp_path("undone.pdf");
        session.save(&out, SaveMode::Compact).unwrap();
        assert_eq!(page_content(&std::fs::read(&out).unwrap()), page_content(&pdf));
    }

    #[test]
    fn replace_text_does_not_produce_a_move() {
        let pdf = sample_pdf();
        let mut session = DocumentSession::from_bytes(&pdf).unwrap();
        let id = first_node_id(&mut session);
        let long_text = "A considerably longer replacement sentence that wraps across several lines";
        for overflow in [OverflowPolicy::Auto, OverflowPolicy::ShrinkToFit] {
            session
                .apply_edits(
                    1,
                    &[EditOp::ReplaceText {
                        node_id: id.clone(),
                        text: long_text.into(),
                        overflow,
                    }],
                    false,
                )
                .unwrap();
            let edits = build_page_op_edits(&session.original_doms[&1], &session.dom_cache[&1]);
            assert_eq!(edits.replacements.len(), 1);
            assert!(edits.moves.is_empty(), "{overflow:?} must not move content");
            session.undo(1).unwrap();
        }
    }

    #[test]
    fn incremental_save_keeps_original_bytes_as_prefix() {
        let pdf = sample_pdf();
        let mut session = DocumentSession::from_bytes(&pdf).unwrap();
        let id = first_node_id(&mut session);
        session
            .apply_edits(
                1,
                &[EditOp::ReplaceText {
                    node_id: id,
                    text: "Hi".into(),
                    overflow: OverflowPolicy::Warn,
                }],
                false,
            )
            .unwrap();
        let out = temp_path("incremental.pdf");
        let report = session.save(&out, SaveMode::Incremental).unwrap();
        assert_eq!(report.mode_used, SaveMode::Incremental);
        let saved = std::fs::read(&out).unwrap();
        assert!(saved.starts_with(&pdf));
        let content = String::from_utf8_lossy(&page_content(&saved)).into_owned();
        assert!(content.contains("(Hi)"));
        assert!(content.contains("Second block"));
    }

    #[test]
    fn save_refuses_to_overwrite_the_source() {
        let src = temp_path("source.pdf");
        std::fs::write(&src, sample_pdf()).unwrap();
        let mut session = DocumentSession::open(&src).unwrap();
        let err = session.save(&src, SaveMode::Incremental).unwrap_err();
        assert!(err.to_string().starts_with("Refusing to overwrite the original PDF"));

        // Same file through a non-canonical path.
        let dir = src.parent().unwrap();
        let sneaky = dir.join(".").join("source.pdf");
        assert!(matches!(
            session.save(&sneaky, SaveMode::Compact),
            Err(CoreError::WouldOverwriteOriginal(_))
        ));
        // A new sibling file is fine.
        session.save(dir.join("copy.pdf"), SaveMode::Incremental).unwrap();
    }

    #[test]
    fn redaction_refuses_with_pending_edits() {
        let mut session = DocumentSession::from_bytes(&sample_pdf()).unwrap();
        let id = first_node_id(&mut session);
        session.apply_edits(1, &[move_op(&id)], false).unwrap();
        let err = session
            .redact_page(1, &[], &["Hello".to_string()], None)
            .unwrap_err();
        assert!(matches!(err, CoreError::PendingEdits(1)));

        session.undo(1).unwrap();
        let before = session.revision();
        session
            .redact_page(1, &[], &["Hello".to_string()], None)
            .unwrap();
        assert!(session.revision() > before);
        assert_eq!(session.page_undo_depth(1), 0);

        let out = temp_path("redacted.pdf");
        let report = session.save(&out, SaveMode::Incremental).unwrap();
        assert_eq!(report.mode_used, SaveMode::Compact);
        assert!(!report.warnings.is_empty());
        let saved = std::fs::read(&out).unwrap();
        let text = String::from_utf8_lossy(&saved);
        assert!(!text.contains("Hello world"));
    }

    #[test]
    fn revision_changes_invalidate_edited_bytes_and_render_keys() {
        let mut session = DocumentSession::from_bytes(&sample_pdf()).unwrap();
        let id = first_node_id(&mut session);
        let key0 = RenderKey::new(1, 150.0, session.revision(), None);
        let mut cache = RenderCache::default();
        cache.insert(key0, Arc::new(vec![0]));

        session
            .apply_edits(1, &[move_op(&id)], true)
            .unwrap();
        assert_eq!(session.revision(), 0, "dry runs do not change the revision");

        let first = session.edited_bytes().unwrap();
        session.apply_edits(1, &[move_op(&id)], false).unwrap();
        let key1 = RenderKey::new(1, 150.0, session.revision(), None);
        assert_ne!(key0, key1);
        assert!(cache.get(&key1).is_none());
        let second = session.edited_bytes().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&second, &session.edited_bytes().unwrap()));
    }
}
