use aclonebat_dissect::PageDom;
use aclonebat_pde::Rect;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod redact;
pub mod reflow;

pub use redact::{RedactionPlan, RedactionReport, plan_redactions, verify_redaction};
pub use reflow::{ReflowResult, reflow_text_for_box};

#[derive(Debug, Error)]
pub enum EditError {
    #[error("node not found: {0}")]
    NodeNotFound(String),
    #[error("nothing to undo")]
    EmptyUndoStack,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverflowPolicy {
    #[default]
    Auto,
    ShrinkToFit,
    Warn,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    ReplaceText {
        node_id: String,
        text: String,
        #[serde(default)]
        overflow: OverflowPolicy,
    },
    DeleteNode {
        node_id: String,
    },
    MoveNode {
        node_id: String,
        dx: f32,
        dy: f32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditWarning {
    pub node_id: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditReport {
    pub applied: usize,
    pub dry_run: bool,
    pub warnings: Vec<EditWarning>,
}

/// Snapshot-backed undo stack for transactional DOM edits.
#[derive(Debug, Default)]
pub struct UndoStack {
    history: Vec<PageDom>,
}

impl UndoStack {
    pub fn push(&mut self, snapshot: PageDom) {
        self.history.push(snapshot);
    }

    pub fn pop(&mut self) -> Result<PageDom, EditError> {
        self.history.pop().ok_or(EditError::EmptyUndoStack)
    }

    pub fn len(&self) -> usize {
        self.history.len()
    }

    pub fn is_empty(&self) -> bool {
        self.history.is_empty()
    }
}

/// Applies a batch of semantic edit operations to a `PageDom`.
///
/// When `dry_run` is true, validates targets and computes warnings without mutating `dom`.
pub fn apply_dom_edits(
    dom: &mut PageDom,
    ops: &[EditOp],
    dry_run: bool,
    undo: Option<&mut UndoStack>,
) -> Result<EditReport, EditError> {
    let mut working = dom.clone();
    let mut warnings = Vec::new();

    for op in ops {
        match op {
            EditOp::ReplaceText {
                node_id,
                text,
                overflow,
            } => {
                let node = working
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == *node_id)
                    .ok_or_else(|| EditError::NodeNotFound(node_id.clone()))?;

                let box_width_pt = node.bbox.x1 - node.bbox.x0;
                let box_height_pt = node.bbox.y1 - node.bbox.y0;
                let original_font_size = node.style.as_ref().map_or(12.0, |style| style.font_size);
                let result = reflow_text_for_box(
                    text,
                    box_width_pt,
                    box_height_pt,
                    original_font_size,
                    *overflow,
                );

                let mut still_overflowed = result.overflowed;
                if matches!(overflow, OverflowPolicy::Auto)
                    && result.estimated_height > box_height_pt
                {
                    // Expand downward (PDF y0 is the bottom edge) so the
                    // box height becomes exactly the estimated height.
                    node.bbox.y0 = node.bbox.y1 - result.estimated_height;
                    still_overflowed = false;
                }
                if matches!(overflow, OverflowPolicy::ShrinkToFit)
                    && result.fitted_font_size < original_font_size
                    && let Some(style) = node.style.as_mut()
                {
                    style.font_size = result.fitted_font_size;
                }
                if still_overflowed {
                    warnings.push(EditWarning {
                        node_id: node_id.clone(),
                        message: format!(
                            "text overflow: estimated height {:.1}pt exceeds box height {:.1}pt ({} line(s) at {:.1}pt font size)",
                            result.estimated_height,
                            box_height_pt,
                            result.lines.len(),
                            result.fitted_font_size
                        ),
                    });
                }
                node.text = Some(text.clone());
            }
            EditOp::DeleteNode { node_id } => {
                let before = working.nodes.len();
                working.nodes.retain(|n| n.id != *node_id);
                if working.nodes.len() == before {
                    return Err(EditError::NodeNotFound(node_id.clone()));
                }
            }
            EditOp::MoveNode { node_id, dx, dy } => {
                let node = working
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == *node_id)
                    .ok_or_else(|| EditError::NodeNotFound(node_id.clone()))?;
                node.bbox = Rect::new(
                    node.bbox.x0 + dx,
                    node.bbox.y0 + dy,
                    node.bbox.x1 + dx,
                    node.bbox.y1 + dy,
                );
            }
        }
    }

    if !dry_run {
        if let Some(stack) = undo {
            stack.push(dom.clone());
        }
        *dom = working;
    }

    Ok(EditReport {
        applied: ops.len(),
        dry_run,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aclonebat_dissect::{DomNode, NodeKind};

    fn sample_dom() -> PageDom {
        PageDom {
            page_number: 1,
            media_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            view_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            rotation: 0,
            nodes: vec![DomNode {
                id: "p1/p0".into(),
                kind: NodeKind::Paragraph,
                bbox: Rect::new(72.0, 700.0, 200.0, 712.0),
                text: Some("Hello world".into()),
                style: None,
                cells: None,
                source_op_indices: vec![0],
            }],
        }
    }

    #[test]
    fn dry_run_does_not_mutate_and_undo_restores() {
        let mut dom = sample_dom();
        let mut undo = UndoStack::default();
        let ops = vec![EditOp::ReplaceText {
            node_id: "p1/p0".into(),
            text: "Updated".into(),
            overflow: OverflowPolicy::Auto,
        }];

        let dry = apply_dom_edits(&mut dom, &ops, true, Some(&mut undo)).unwrap();
        assert!(dry.dry_run);
        assert_eq!(dom.nodes[0].text.as_deref(), Some("Hello world"));
        assert!(undo.is_empty());

        apply_dom_edits(&mut dom, &ops, false, Some(&mut undo)).unwrap();
        assert_eq!(dom.nodes[0].text.as_deref(), Some("Updated"));
        assert_eq!(undo.len(), 1);

        dom = undo.pop().unwrap();
        assert_eq!(dom.nodes[0].text.as_deref(), Some("Hello world"));
    }
}
