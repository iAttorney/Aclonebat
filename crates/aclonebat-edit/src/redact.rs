//! Planning and verification for physical redaction.
//!
//! [`plan_redactions`] decides *what* to redact (DOM node ids, the content
//! stream op indices behind them, and the rectangles to paint black);
//! physically excising those operators is done by
//! `aclonebat_pde::redact::redact_page_content`. [`verify_redaction`]
//! re-checks a re-extracted DOM to confirm no pattern survived.

use std::collections::BTreeSet;

use aclonebat_dissect::{PageDom, PageSpatialIndex};
use aclonebat_pde::Rect;
use serde::{Deserialize, Serialize};

/// What to redact on one page: the targeted DOM nodes, every content-stream
/// operator index behind them, and the rectangles to paint black.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactionPlan {
    pub node_ids: Vec<String>,
    pub op_indices: Vec<usize>,
    pub rects: Vec<Rect>,
}

/// Outcome of an executed redaction, for reporting to callers/LLMs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedactionReport {
    /// Number of text operators physically excised (see
    /// `aclonebat_pde::redact::redact_page_content`).
    pub excised_ops: usize,
    /// DOM node ids that were targeted.
    pub redacted_nodes: Vec<String>,
    /// `true` iff re-extraction found no remaining pattern matches.
    pub verified_clean: bool,
}

/// Plans a redaction over `dom`.
///
/// A node is targeted when either
/// - its bounding box intersects any rectangle in `rects` (found with
///   [`PageSpatialIndex`]), or
/// - its `text` contains any of `patterns` as a case-insensitive substring
///   (empty patterns are ignored, so `""` cannot target everything).
///
/// `node_ids` are deduplicated in DOM order and `op_indices` (the union of
/// the targeted nodes' `source_op_indices`) are deduplicated and sorted.
///
/// The plan's `rects` collect all of the caller's target rectangles,
/// deduplicated in input order, ready to pass to
/// `aclonebat_pde::redact::redact_page_content`.
pub fn plan_redactions(dom: &PageDom, rects: &[Rect], patterns: &[String]) -> RedactionPlan {
    let lowered = lowered_patterns(patterns);

    let index = PageSpatialIndex::build(dom);
    let mut matched: BTreeSet<usize> = BTreeSet::new();
    for rect in rects {
        matched.extend(index.query_rect(*rect));
    }

    for (node_index, node) in dom.nodes.iter().enumerate() {
        if text_matches_any(node.text.as_deref(), &lowered) {
            matched.insert(node_index);
        }
    }

    // BTreeSet iteration is by DOM index, so node_ids come out in DOM
    // order, deduplicated.
    let mut node_ids: Vec<String> = Vec::new();
    let mut op_indices: Vec<usize> = Vec::new();
    for &node_index in &matched {
        let Some(node) = dom.nodes.get(node_index) else {
            continue;
        };
        if !node_ids.contains(&node.id) {
            node_ids.push(node.id.clone());
        }
        op_indices.extend(node.source_op_indices.iter().copied());
    }
    op_indices.sort_unstable();
    op_indices.dedup();

    let mut plan_rects: Vec<Rect> = Vec::new();
    for rect in rects {
        if !plan_rects.contains(rect) {
            plan_rects.push(*rect);
        }
    }

    RedactionPlan {
        node_ids,
        op_indices,
        rects: plan_rects,
    }
}

/// Returns `true` iff no node in `reextracted_dom` contains any of
/// `patterns` as a case-insensitive substring of its `text`. An empty
/// pattern list (or only empty patterns) is trivially clean.
pub fn verify_redaction(reextracted_dom: &PageDom, patterns: &[String]) -> bool {
    let lowered = lowered_patterns(patterns);
    !reextracted_dom
        .nodes
        .iter()
        .any(|node| text_matches_any(node.text.as_deref(), &lowered))
}

fn lowered_patterns(patterns: &[String]) -> Vec<String> {
    patterns
        .iter()
        .filter(|pattern| !pattern.is_empty())
        .map(|pattern| pattern.to_lowercase())
        .collect()
}

fn text_matches_any(text: Option<&str>, lowered_patterns: &[String]) -> bool {
    let Some(text) = text else {
        return false;
    };
    let lowered_text = text.to_lowercase();
    lowered_patterns
        .iter()
        .any(|pattern| lowered_text.contains(pattern.as_str()))
}

#[cfg(test)]
mod tests {
    use aclonebat_dissect::{DomNode, NodeKind};

    use super::*;

    fn node(
        id: &str,
        kind: NodeKind,
        bbox: Rect,
        text: Option<&str>,
        source_op_indices: Vec<usize>,
    ) -> DomNode {
        DomNode {
            id: id.into(),
            kind,
            bbox,
            text: text.map(str::to_owned),
            cells: None,
            style: None,
            source_op_indices,
        }
    }

    fn sample_dom() -> PageDom {
        PageDom {
            page_number: 1,
            media_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            view_box: Rect::new(0.0, 0.0, 612.0, 792.0),
            rotation: 0,
            nodes: vec![
                node(
                    "p1/p0",
                    NodeKind::Paragraph,
                    Rect::new(72.0, 700.0, 200.0, 712.0),
                    Some("Public hello"),
                    vec![3],
                ),
                node(
                    "p1/p1",
                    NodeKind::Paragraph,
                    Rect::new(72.0, 660.0, 240.0, 672.0),
                    Some("my SeCrEt value"),
                    vec![7, 9],
                ),
                // Op 9 is shared with the previous node to exercise dedup.
                node(
                    "p1/p2",
                    NodeKind::Paragraph,
                    Rect::new(72.0, 620.0, 220.0, 632.0),
                    Some("another secret line"),
                    vec![9, 11],
                ),
                node(
                    "p1/img3",
                    NodeKind::Image,
                    Rect::new(400.0, 600.0, 500.0, 650.0),
                    None,
                    vec![20],
                ),
            ],
        }
    }

    #[test]
    fn plan_combines_spatial_and_pattern_matches_and_deduplicates() {
        let dom = sample_dom();
        let spatial = Rect::new(70.0, 695.0, 210.0, 715.0);
        // The duplicate spatial rect must appear only once in the plan.
        let plan = plan_redactions(&dom, &[spatial, spatial], &["SECRET".into()]);

        // p1/p0 via the spatial rect, p1/p1 and p1/p2 via the pattern.
        assert_eq!(plan.node_ids, vec!["p1/p0", "p1/p1", "p1/p2"]);
        assert_eq!(plan.op_indices, vec![3, 7, 9, 11]);
        // The target rects are the caller's rectangles, deduplicated.
        assert_eq!(plan.rects, vec![spatial]);
    }

    #[test]
    fn plan_by_pattern_only_targets_matching_nodes() {
        let dom = sample_dom();
        let plan = plan_redactions(&dom, &[], &["secret".into()]);
        assert_eq!(plan.node_ids, vec!["p1/p1", "p1/p2"]);
        assert_eq!(plan.op_indices, vec![7, 9, 11]);
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn plan_by_rect_only_targets_intersecting_nodes_including_images() {
        let dom = sample_dom();
        let rect = Rect::new(450.0, 610.0, 460.0, 640.0);
        let plan = plan_redactions(&dom, &[rect], &[]);
        assert_eq!(plan.node_ids, vec!["p1/img3"]);
        assert_eq!(plan.op_indices, vec![20]);
        assert_eq!(plan.rects, vec![rect]);
    }

    #[test]
    fn plan_node_matched_by_both_rect_and_pattern_is_deduplicated() {
        let dom = sample_dom();
        // Rect fully covers the p1/p1 node that also matches the pattern;
        // it must be targeted only once, with its ops counted once.
        let rect = Rect::new(0.0, 651.0, 612.0, 680.0);
        let plan = plan_redactions(&dom, &[rect], &["secret".into()]);
        assert_eq!(plan.node_ids.iter().filter(|id| *id == "p1/p1").count(), 1);
        assert_eq!(plan.op_indices, vec![7, 9, 11]);
        assert_eq!(plan.rects, vec![rect]);
    }

    #[test]
    fn plan_with_no_rects_or_patterns_is_empty_and_empty_pattern_is_ignored() {
        let dom = sample_dom();
        let plan = plan_redactions(&dom, &[], &[]);
        assert!(plan.node_ids.is_empty());
        assert!(plan.op_indices.is_empty());
        assert!(plan.rects.is_empty());

        let plan = plan_redactions(&dom, &[], &["".into()]);
        assert!(plan.node_ids.is_empty());
        assert!(plan.op_indices.is_empty());
        assert!(plan.rects.is_empty());
    }

    #[test]
    fn verify_is_clean_only_when_no_pattern_remains() {
        let dom = sample_dom();
        assert!(!verify_redaction(&dom, &["secret".into()]));
        assert!(!verify_redaction(&dom, &["SeCrEt".into()]));
        assert!(verify_redaction(&dom, &["absent".into()]));
        assert!(verify_redaction(&dom, &[]));
        assert!(verify_redaction(&dom, &["".into()]));

        // Simulate a re-extracted DOM after the secret ops were excised.
        let mut cleaned = dom.clone();
        for node in &mut cleaned.nodes {
            if let Some(text) = &node.text
                && text.to_lowercase().contains("secret")
            {
                node.text = None;
            }
        }
        assert!(verify_redaction(&cleaned, &["secret".into()]));

        let report = RedactionReport {
            excised_ops: 3,
            redacted_nodes: vec!["p1/p1".into()],
            verified_clean: verify_redaction(&cleaned, &["secret".into()]),
        };
        assert!(report.verified_clean);
    }
}
