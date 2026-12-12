use serde::{Deserialize, Serialize};

use crate::OverflowPolicy;

/// Average glyph width as a fraction of the font size, in points.
const AVG_CHAR_WIDTH_FACTOR: f32 = 0.52;
/// Line height as a multiple of the font size.
const LINE_HEIGHT_FACTOR: f32 = 1.25;
/// Smallest font size `OverflowPolicy::ShrinkToFit` is allowed to reach.
const MIN_FONT_SIZE_PT: f32 = 6.0;
/// Font-size reduction applied on each `ShrinkToFit` iteration.
const SHRINK_STEP_PT: f32 = 0.5;

/// Result of reflowing text into a bounded box.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReflowResult {
    pub lines: Vec<String>,
    pub fitted_font_size: f32,
    pub overflowed: bool,
    pub estimated_height: f32,
}

/// Greedily word-wraps `text` for a box of `box_width_pt` x `box_height_pt`
/// at `font_size`, using an average character width of
/// `font_size * 0.52` and a line height of `font_size * 1.25`.
///
/// Explicit `\n` paragraph breaks are preserved (an empty paragraph yields
/// an empty line), and a single word longer than a line is split into
/// full-width chunks. Empty text yields no lines and an estimated height
/// of zero.
///
/// For [`OverflowPolicy::ShrinkToFit`], the font size is stepped down by
/// 0.5pt at a time (re-wrapping at each size) until the estimated height
/// fits `box_height_pt` or the 6.0pt floor is reached. For
/// [`OverflowPolicy::Auto`] and [`OverflowPolicy::Warn`] the font size is
/// kept and `overflowed` reports whether the estimated height exceeds
/// `box_height_pt`. Handling the overflow itself (expanding a node's box
/// or issuing a warning) is left to the caller.
pub fn reflow_text_for_box(
    text: &str,
    box_width_pt: f32,
    box_height_pt: f32,
    font_size: f32,
    policy: OverflowPolicy,
) -> ReflowResult {
    let mut fitted_font_size = font_size;
    let mut lines = wrap_text(text, box_width_pt, fitted_font_size);
    let mut estimated_height = height_for_lines(lines.len(), fitted_font_size);

    if matches!(policy, OverflowPolicy::ShrinkToFit) {
        while estimated_height > box_height_pt && fitted_font_size > MIN_FONT_SIZE_PT {
            fitted_font_size = (fitted_font_size - SHRINK_STEP_PT).max(MIN_FONT_SIZE_PT);
            lines = wrap_text(text, box_width_pt, fitted_font_size);
            estimated_height = height_for_lines(lines.len(), fitted_font_size);
        }
    }

    ReflowResult {
        lines,
        fitted_font_size,
        overflowed: estimated_height > box_height_pt,
        estimated_height,
    }
}

fn height_for_lines(line_count: usize, font_size: f32) -> f32 {
    line_count as f32 * font_size * LINE_HEIGHT_FACTOR
}

fn max_chars_per_line(box_width_pt: f32, font_size: f32) -> usize {
    let char_width_pt = font_size * AVG_CHAR_WIDTH_FACTOR;
    if !box_width_pt.is_finite()
        || !char_width_pt.is_finite()
        || box_width_pt <= 0.0
        || char_width_pt <= 0.0
    {
        return 1;
    }
    ((box_width_pt / char_width_pt).floor() as usize).max(1)
}

/// Greedy word wrap at a fixed font size. Words are joined with single
/// spaces; a word longer than a whole line is hard-split into chunks of
/// exactly `max_chars` characters (the final chunk stays open so following
/// words can join it if they fit).
fn wrap_text(text: &str, box_width_pt: f32, font_size: f32) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let max_chars = max_chars_per_line(box_width_pt, font_size);
    let mut lines: Vec<String> = Vec::new();

    for paragraph in text.split('\n') {
        if paragraph.trim().is_empty() {
            lines.push(String::new());
            continue;
        }

        let mut current = String::new();
        let mut current_len = 0usize;

        for word in paragraph.split_whitespace() {
            let word_len = word.chars().count();

            if word_len > max_chars {
                if !current.is_empty() {
                    lines.push(std::mem::take(&mut current));
                    current_len = 0;
                }
                let chars: Vec<char> = word.chars().collect();
                let chunk_count = word_len.div_ceil(max_chars);
                for chunk_idx in 0..chunk_count {
                    let start = chunk_idx * max_chars;
                    let end = ((chunk_idx + 1) * max_chars).min(word_len);
                    let chunk: String = chars[start..end].iter().collect();
                    if chunk_idx + 1 == chunk_count {
                        current_len = chunk.chars().count();
                        current = chunk;
                    } else {
                        lines.push(chunk);
                    }
                }
                continue;
            }

            if current.is_empty() {
                current.push_str(word);
                current_len = word_len;
            } else if current_len + 1 + word_len <= max_chars {
                current.push(' ');
                current.push_str(word);
                current_len += 1 + word_len;
            } else {
                lines.push(std::mem::take(&mut current));
                current.push_str(word);
                current_len = word_len;
            }
        }

        if !current.is_empty() {
            lines.push(current);
        }
    }

    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EditOp, OverflowPolicy as Policy, apply_dom_edits};
    use aclonebat_dissect::{DomNode, NodeKind, PageDom, TextStyle};
    use aclonebat_pde::Rect;

    fn assert_close(actual: f32, expected: f32) {
        assert!(
            (actual - expected).abs() < 0.01,
            "expected {expected}, got {actual}"
        );
    }

    /// Node with a 128pt x 12pt box and 12pt style, matching `sample_dom`
    /// in `lib.rs`: at 12pt a line holds 20 characters
    /// (floor(128 / (12 * 0.52))) and is 15pt tall.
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
                style: Some(TextStyle {
                    font_name: "F2".into(),
                    font_size: 12.0,
                }),
                cells: None,
                source_op_indices: vec![0],
            }],
        }
    }

    #[test]
    fn wraps_words_greedily_and_preserves_paragraph_breaks() {
        // 10pt font: char width 5.2pt, so a 60pt box holds 11 characters
        // and each line is 12.5pt tall.
        let result =
            reflow_text_for_box("hello world foo\nbar baz", 60.0, 100.0, 10.0, Policy::Warn);

        assert_eq!(result.lines, vec!["hello world", "foo", "bar baz"]);
        assert_close(result.fitted_font_size, 10.0);
        assert_close(result.estimated_height, 37.5);
        assert!(!result.overflowed);
    }

    #[test]
    fn splits_overly_long_words_into_full_width_chunks() {
        // A 30pt box at 10pt holds 5 characters per line.
        let result = reflow_text_for_box("abcdefghijklm", 30.0, 100.0, 10.0, Policy::Warn);
        assert_eq!(result.lines, vec!["abcde", "fghij", "klm"]);

        // A long word after a short one flushes the short word first, and
        // its final chunk is the last line.
        let result = reflow_text_for_box("hi abcdefghij", 30.0, 100.0, 10.0, Policy::Warn);
        assert_eq!(result.lines, vec!["hi", "abcde", "fghij"]);
    }

    #[test]
    fn empty_text_yields_no_lines_and_zero_height() {
        let result = reflow_text_for_box("", 60.0, 0.0, 10.0, Policy::Warn);
        assert!(result.lines.is_empty());
        assert_close(result.estimated_height, 0.0);
        assert!(!result.overflowed);
    }

    #[test]
    fn shrink_to_fit_steps_down_by_half_points_until_it_fits() {
        // At 12pt a 65pt box holds 10 characters: two 4-letter words per
        // line, three lines, 45pt tall. The box only fits once the size
        // drops to 8.5pt, where 14 characters fit per line (three words),
        // giving two 10.625pt lines (21.25pt total) within the 30pt box.
        let result = reflow_text_for_box(
            "aaaa bbbb cccc dddd eeee ffff",
            65.0,
            30.0,
            12.0,
            Policy::ShrinkToFit,
        );

        assert_close(result.fitted_font_size, 8.5);
        assert_eq!(result.lines, vec!["aaaa bbbb cccc", "dddd eeee ffff"]);
        assert_close(result.estimated_height, 21.25);
        assert!(!result.overflowed);
    }

    #[test]
    fn shrink_to_fit_stops_at_the_floor_and_reports_overflow() {
        let result = reflow_text_for_box(
            "aaaa bbbb cccc dddd eeee ffff",
            65.0,
            1.0,
            12.0,
            Policy::ShrinkToFit,
        );

        assert_close(result.fitted_font_size, 6.0);
        assert!(result.overflowed);
        assert!(result.estimated_height > 1.0);
    }

    #[test]
    fn auto_and_warn_keep_the_font_size_and_report_overflow() {
        for policy in [Policy::Auto, Policy::Warn] {
            let result =
                reflow_text_for_box("aaaa bbbb cccc dddd eeee ffff", 65.0, 30.0, 12.0, policy);
            assert_close(result.fitted_font_size, 12.0);
            assert_close(result.estimated_height, 45.0);
            assert!(result.overflowed, "policy {policy:?}");
        }
    }

    #[test]
    fn auto_expands_bbox_downward_to_fit_replacement_text() {
        // "aaaa bbbb cccc dddd eeee" wraps to two 15pt lines (30pt) in the
        // node's 128pt-wide box, exceeding its 12pt height.
        let mut dom = sample_dom();
        let ops = vec![EditOp::ReplaceText {
            node_id: "p1/p0".into(),
            text: "aaaa bbbb cccc dddd eeee".into(),
            overflow: Policy::Auto,
        }];

        let report = apply_dom_edits(&mut dom, &ops, false, None).unwrap();
        let node = &dom.nodes[0];

        assert_close(node.bbox.x0, 72.0);
        assert_close(node.bbox.x1, 200.0);
        assert_close(node.bbox.y1, 712.0);
        assert_close(node.bbox.y0, 712.0 - 30.0);
        assert_eq!(node.text.as_deref(), Some("aaaa bbbb cccc dddd eeee"));
        assert_close(node.style.as_ref().expect("style").font_size, 12.0);
        // The expansion fully accommodates the text, so nothing is left
        // overflowing to warn about.
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }

    #[test]
    fn warn_leaves_bbox_and_font_unchanged_and_reports_overflow() {
        let mut dom = sample_dom();
        let ops = vec![EditOp::ReplaceText {
            node_id: "p1/p0".into(),
            text: "aaaa bbbb cccc dddd eeee".into(),
            overflow: Policy::Warn,
        }];

        let report = apply_dom_edits(&mut dom, &ops, false, None).unwrap();
        let node = &dom.nodes[0];

        assert_eq!(node.bbox, Rect::new(72.0, 700.0, 200.0, 712.0));
        assert_close(node.style.as_ref().expect("style").font_size, 12.0);
        assert_eq!(node.text.as_deref(), Some("aaaa bbbb cccc dddd eeee"));

        assert_eq!(report.warnings.len(), 1);
        let warning = &report.warnings[0];
        assert_eq!(warning.node_id, "p1/p0");
        assert!(warning.message.contains("overflow"), "{}", warning.message);
        assert!(warning.message.contains("30.0"), "{}", warning.message);
        assert!(warning.message.contains("12.0"), "{}", warning.message);
    }

    #[test]
    fn shrink_to_fit_updates_the_node_font_size() {
        // One 15pt line at 12pt exceeds the 12pt-tall box; stepping down
        // reaches 9.5pt (one 11.875pt line), which fits.
        let mut dom = sample_dom();
        let ops = vec![EditOp::ReplaceText {
            node_id: "p1/p0".into(),
            text: "aaaa bbbb cccc".into(),
            overflow: Policy::ShrinkToFit,
        }];

        let report = apply_dom_edits(&mut dom, &ops, false, None).unwrap();
        let node = &dom.nodes[0];

        assert_close(node.bbox.y0, 700.0);
        assert_close(node.bbox.y1, 712.0);
        assert_close(node.style.as_ref().expect("style").font_size, 9.5);
        assert_eq!(node.text.as_deref(), Some("aaaa bbbb cccc"));
        assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    }
}
