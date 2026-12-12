use std::collections::HashMap;
use std::path::{Path, PathBuf};

use aclonebat_cos::{CosDocument, CosError, DocumentInfo, SaveMode};
use aclonebat_dissect::{PageDom, dissect_page};
use aclonebat_edit::{
    EditError, EditOp, EditReport, RedactionReport, UndoStack, apply_dom_edits, plan_redactions,
    verify_redaction,
};
use aclonebat_ocr::{ScanAnalysis, detect_scanned_page};
use aclonebat_pde::{
    PdeError, Rect, extract_page_pde, move_page_ops, redact::redact_page_content,
    rewrite_page_text_ops,
};
use aclonebat_render::{PdfRenderer, RenderError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use aclonebat_cos::{DocumentInfo as PdfDocumentInfo, SaveMode as PdfSaveMode};
pub use aclonebat_dissect::{DomNode, NodeKind, PageDom as DissectedPageDom};
pub use aclonebat_edit::{
    EditOp as SemanticEditOp, EditReport as SemanticEditReport, OverflowPolicy, RedactionReport as PdfRedactionReport,
};
pub use aclonebat_ocr::ScanAnalysis as PageScanAnalysis;
pub use aclonebat_pde::Rect as PdfRect;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchHit {
    pub page_number: u32,
    pub node_id: String,
    pub bbox: Rect,
    pub snippet: String,
}

/// Unified local session for a single open PDF document.
/// Shared identically by the Tauri v2 GUI, CLI, and local stdio MCP server.
pub struct DocumentSession {
    source_path: PathBuf,
    cos: CosDocument,
    original_doms: HashMap<u32, PageDom>,
    dom_cache: HashMap<u32, PageDom>,
    undo_stacks: HashMap<u32, UndoStack>,
}

impl DocumentSession {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CoreError> {
        let source_path = path.as_ref().to_path_buf();
        let cos = CosDocument::open(&source_path)?;
        Ok(Self {
            source_path,
            cos,
            original_doms: HashMap::new(),
            dom_cache: HashMap::new(),
            undo_stacks: HashMap::new(),
        })
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CoreError> {
        let cos = CosDocument::from_bytes(bytes)?;
        Ok(Self {
            source_path: PathBuf::new(),
            cos,
            original_doms: HashMap::new(),
            dom_cache: HashMap::new(),
            undo_stacks: HashMap::new(),
        })
    }

    pub fn source_path(&self) -> &Path {
        &self.source_path
    }

    pub fn info(&self) -> DocumentInfo {
        self.cos.info()
    }

    pub fn inspect_page(&mut self, page_number: u32) -> Result<&PageDom, CoreError> {
        if !self.dom_cache.contains_key(&page_number) {
            let pde = extract_page_pde(&self.cos, page_number)?;
            let dom = dissect_page(&pde);
            self.original_doms.insert(page_number, dom.clone());
            self.dom_cache.insert(page_number, dom);
        }
        Ok(self.dom_cache.get(&page_number).expect("inserted above"))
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

    pub fn apply_edits(
        &mut self,
        page_number: u32,
        ops: &[EditOp],
        dry_run: bool,
    ) -> Result<EditReport, CoreError> {
        let _ = self.inspect_page(page_number)?;
        let dom = self.dom_cache.get_mut(&page_number).expect("page cached");
        let undo = self.undo_stacks.entry(page_number).or_default();
        Ok(apply_dom_edits(dom, ops, dry_run, Some(undo))?)
    }

    pub fn undo(&mut self, page_number: u32) -> Result<(), CoreError> {
        let prev = self
            .undo_stacks
            .entry(page_number)
            .or_default()
            .pop()?;
        self.dom_cache.insert(page_number, prev);
        Ok(())
    }

    /// Analyzes whether a page is a raster scan requiring offline OCR.
    pub fn detect_scan(&self, page_number: u32) -> Result<ScanAnalysis, CoreError> {
        let pde = extract_page_pde(&self.cos, page_number)?;
        Ok(detect_scanned_page(&pde))
    }

    /// Physically excises text operators matching `rects` or `patterns` from a page's
    /// PDF content stream, draws opaque black redaction boxes, refreshes the DOM cache,
    /// and verifies 0 residual matches remain.
    pub fn redact_page(
        &mut self,
        page_number: u32,
        rects: &[Rect],
        patterns: &[String],
        label: Option<&str>,
    ) -> Result<RedactionReport, CoreError> {
        let dom = self.inspect_page(page_number)?.clone();
        let plan = plan_redactions(&dom, rects, patterns);
        let excised_ops = redact_page_content(
            &mut self.cos,
            page_number,
            &plan.op_indices,
            &plan.rects,
            label,
        )?;
        self.dom_cache.remove(&page_number);
        self.original_doms.remove(&page_number);
        let refreshed = self.inspect_page(page_number)?;
        let verified_clean = verify_redaction(refreshed, patterns);
        Ok(RedactionReport {
            excised_ops,
            redacted_nodes: plan.node_ids,
            verified_clean,
        })
    }

    pub fn render_page_png(
        &self,
        page_number: u32,
        dpi: f32,
        crop: Option<Rect>,
    ) -> Result<Vec<u8>, CoreError> {
        let renderer = PdfRenderer::new()?;
        Ok(renderer.render_page_png(&self.source_path, page_number, dpi, crop)?)
    }

    /// Commits pending DOM text edits/deletions/moves into the underlying PDF content
    /// streams and writes the document to `output`.
    pub fn save(&mut self, output: impl AsRef<Path>, mode: SaveMode) -> Result<(), CoreError> {
        self.flush_dom_edits_to_cos()?;
        self.cos.save(output, mode)?;
        Ok(())
    }

    fn flush_dom_edits_to_cos(&mut self) -> Result<(), CoreError> {
        let page_numbers: Vec<u32> = self.dom_cache.keys().copied().collect();
        for page_number in page_numbers {
            let Some(orig) = self.original_doms.get(&page_number) else {
                continue;
            };
            let Some(curr) = self.dom_cache.get(&page_number) else {
                continue;
            };

            let curr_by_id: HashMap<&str, &DomNode> =
                curr.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
            let mut replacements: Vec<(usize, String)> = Vec::new();
            let mut moves: Vec<(Vec<usize>, f32, f32)> = Vec::new();

            for orig_node in &orig.nodes {
                if orig_node.source_op_indices.is_empty() {
                    continue;
                }
                let Some(curr_node) = curr_by_id.get(orig_node.id.as_str()) else {
                    for &op_idx in &orig_node.source_op_indices {
                        replacements.push((op_idx, String::new()));
                    }
                    continue;
                };
                if curr_node.text != orig_node.text {
                    let new_text = curr_node.text.clone().unwrap_or_default();
                    replacements.push((orig_node.source_op_indices[0], new_text));
                    for &op_idx in &orig_node.source_op_indices[1..] {
                        replacements.push((op_idx, String::new()));
                    }
                }

                let dx = curr_node.bbox.x0 - orig_node.bbox.x0;
                let dy = curr_node.bbox.y0 - orig_node.bbox.y0;
                if dx.abs() > 0.01 || dy.abs() > 0.01 {
                    moves.push((orig_node.source_op_indices.clone(), dx, dy));
                }
            }

            // Text rewrites must land first: they preserve the operator count,
            // whereas `move_page_ops` inserts `Td`/`cm` operators.
            if !replacements.is_empty() {
                rewrite_page_text_ops(&mut self.cos, page_number, &replacements)?;
            }
            if !moves.is_empty() {
                move_page_ops(&mut self.cos, page_number, &moves)?;
            }
        }
        Ok(())
    }
}
