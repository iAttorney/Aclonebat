use aclonebat_dissect::PageDom;
use aclonebat_pde::Rect;
use serde::{Deserialize, Serialize};
use thiserror::Error;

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
            EditOp::ReplaceText { node_id, text, .. } => {
                let node = working
                    .nodes
                    .iter_mut()
                    .find(|n| n.id == *node_id)
                    .ok_or_else(|| EditError::NodeNotFound(node_id.clone()))?;
                let old_len = node.text.as_deref().map_or(0, str::len);
                if text.len() > old_len.saturating_mul(2).max(32) {
                    warnings.push(EditWarning {
                        node_id: node_id.clone(),
                        message: "replacement text is significantly longer than original; verify layout overflow".into(),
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
