use std::io::Write;
use std::process::{Command, Stdio};

use aclonebat_dissect::{DomNode, NodeKind};
use aclonebat_pde::{PdeElement, PdePageContent, Rect};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OcrError {
    /// The local OCR backend could not be started (for example, the
    /// `tesseract` binary is not installed on `PATH`).
    #[error("local OCR backend unavailable: {0}")]
    BackendUnavailable(String),
    /// The local OCR backend ran but exited unsuccessfully.
    #[error("local OCR backend failed: {0}")]
    BackendFailed(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of inspecting a page for scanned (image-only) content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanAnalysis {
    pub is_scanned: bool,
    pub text_run_count: usize,
    pub image_count: usize,
    /// Total image area divided by the media-box area, clamped to `1.0`.
    /// Zero when the media box has no area.
    pub image_coverage_ratio: f32,
}

/// Detects whether a PDE page is a scanned, image-only page.
///
/// A page is scanned when it has no native text runs, at least one image,
/// and images covering at least half of the media box. Image areas are
/// summed (overlapping placements can therefore count twice before the
/// ratio is clamped to `1.0`).
pub fn detect_scanned_page(pde: &PdePageContent) -> ScanAnalysis {
    let mut text_run_count = 0usize;
    let mut image_count = 0usize;
    let mut image_area = 0.0f32;

    for element in &pde.elements {
        match element {
            PdeElement::TextRun(_) => text_run_count += 1,
            PdeElement::Path(_) => {}
            PdeElement::Image(image) => {
                image_count += 1;
                let width = (image.bbox.x1 - image.bbox.x0).abs();
                let height = (image.bbox.y1 - image.bbox.y0).abs();
                image_area += width * height;
            }
        }
    }

    let media_width = (pde.media_box.x1 - pde.media_box.x0).abs();
    let media_height = (pde.media_box.y1 - pde.media_box.y0).abs();
    let media_area = media_width * media_height;
    let image_coverage_ratio = if media_area > 0.0 {
        (image_area / media_area).min(1.0)
    } else {
        0.0
    };

    let is_scanned = text_run_count == 0 && image_count > 0 && image_coverage_ratio >= 0.5;

    ScanAnalysis {
        is_scanned,
        text_run_count,
        image_count,
        image_coverage_ratio,
    }
}

/// One recognized word with a top-left-origin pixel bounding box.
/// `confidence` is normalized to `0.0..=1.0`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OcrWord {
    pub text: String,
    pub px_x: u32,
    pub px_y: u32,
    pub px_w: u32,
    pub px_h: u32,
    pub confidence: f32,
}

/// Pluggable, fully local OCR backend. Implementations must not use the
/// network.
pub trait OcrEngine {
    fn recognize_png(
        &self,
        png_bytes: &[u8],
        img_width: u32,
        img_height: u32,
    ) -> Result<Vec<OcrWord>, OcrError>;
}

/// OCR backend that shells out to a locally installed `tesseract` binary.
///
/// The PNG is passed on stdin and TSV word output is requested via
/// `-c tessedit_create_tsv=1`. When `tesseract` is not on `PATH` this
/// returns [`OcrError::BackendUnavailable`] instead of failing.
pub struct LocalTesseractCli;

impl OcrEngine for LocalTesseractCli {
    fn recognize_png(
        &self,
        png_bytes: &[u8],
        _img_width: u32,
        _img_height: u32,
    ) -> Result<Vec<OcrWord>, OcrError> {
        let mut child = Command::new("tesseract")
            .args(["stdin", "stdout", "-c", "tessedit_create_tsv=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => OcrError::BackendUnavailable(format!(
                    "`tesseract` binary not found on PATH: {error}"
                )),
                _ => OcrError::Io(error),
            })?;

        // Feed stdin from a writer thread so a large PNG cannot deadlock
        // against a full stdout pipe while `wait_with_output` drains it.
        // A write failure surfaces as a non-zero backend exit below.
        if let Some(mut stdin) = child.stdin.take() {
            let bytes = png_bytes.to_vec();
            std::thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            });
        }

        let output = child.wait_with_output()?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("`tesseract` exited with {}", output.status)
            } else {
                stderr
            };
            return Err(OcrError::BackendFailed(detail));
        }

        let tsv = String::from_utf8_lossy(&output.stdout);
        Ok(parse_tsv_output(&tsv))
    }
}

/// Parses Tesseract TSV output, keeping only level-5 (word) rows.
/// Malformed or non-word rows are skipped. Confidence is converted from
/// Tesseract's `0..=100` scale to `0.0..=1.0`.
fn parse_tsv_output(tsv: &str) -> Vec<OcrWord> {
    let mut words = Vec::new();
    for line in tsv.lines() {
        if line.starts_with("level\t") {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        // TSV columns: level page block paragraph line word left top
        // width height conf text
        if columns.len() < 12 || columns[0] != "5" {
            continue;
        }
        let (Ok(px_x), Ok(px_y), Ok(px_w), Ok(px_h)) = (
            columns[6].parse::<u32>(),
            columns[7].parse::<u32>(),
            columns[8].parse::<u32>(),
            columns[9].parse::<u32>(),
        ) else {
            continue;
        };
        let confidence = columns[10]
            .parse::<f32>()
            .map(|conf| (conf / 100.0).clamp(0.0, 1.0))
            .unwrap_or(0.0);
        let text = columns[11..].join("\t");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        words.push(OcrWord {
            text: text.to_string(),
            px_x,
            px_y,
            px_w,
            px_h,
            confidence,
        });
    }
    words
}

/// Converts OCR words (top-left pixel boxes over a page image that spans
/// `media_box` exactly with no rotation) into Semantic DOM nodes in
/// bottom-left PDF user space.
///
/// This is [`ocr_words_to_dom_nodes_in_view`] with `rotation = 0`; use that
/// function when the page has a CropBox or a `/Rotate` value.
///
/// Each word becomes a [`NodeKind::Paragraph`] node with id
/// `p{page_number}/ocr{idx}`, where `idx` is the word's index in `words`.
/// Returns no nodes when the image dimensions or media box are empty.
pub fn ocr_words_to_dom_nodes(
    page_number: u32,
    media_box: Rect,
    img_width: u32,
    img_height: u32,
    words: &[OcrWord],
) -> Vec<DomNode> {
    ocr_words_to_dom_nodes_in_view(page_number, media_box, 0, img_width, img_height, words)
}

/// Maps a point given in rendered-image points (`dx` right, `dy` down from
/// the top-left of the displayed image) back to PDF user space.
fn user_corner(view_box: Rect, rotation: u16, dx: f32, dy: f32) -> (f32, f32) {
    match rotation {
        90 => (view_box.x0 + dy, view_box.y0 + dx),
        180 => (view_box.x1 - dx, view_box.y0 + dy),
        270 => (view_box.x1 - dy, view_box.y1 - dx),
        _ => (view_box.x0 + dx, view_box.y1 - dy),
    }
}

/// Converts OCR words (top-left pixel boxes over a page image rendered over
/// `view_box` with the page's `/Rotate` applied clockwise) into Semantic DOM
/// nodes in bottom-left PDF user space.
///
/// A 90 or 270 degree rotation swaps the rendered image's width and height, so
/// each axis is scaled by the displayed extent it covers. Unsupported
/// rotations are treated as `0`. Each word becomes a
/// [`NodeKind::Paragraph`] node with id `p{page_number}/ocr{idx}`; returns no
/// nodes when the image dimensions or the view box are empty.
pub fn ocr_words_to_dom_nodes_in_view(
    page_number: u32,
    view_box: Rect,
    rotation: u16,
    img_width: u32,
    img_height: u32,
    words: &[OcrWord],
) -> Vec<DomNode> {
    let view_width = view_box.x1 - view_box.x0;
    let view_height = view_box.y1 - view_box.y0;
    if img_width == 0 || img_height == 0 || view_width <= 0.0 || view_height <= 0.0 {
        return Vec::new();
    }
    let rotation = rotation % 360;
    let swapped = rotation == 90 || rotation == 270;
    let display_width = if swapped { view_height } else { view_width };
    let display_height = if swapped { view_width } else { view_height };
    let scale_x = display_width / img_width as f32;
    let scale_y = display_height / img_height as f32;

    words
        .iter()
        .enumerate()
        .map(|(idx, word)| {
            let (dx0, dy0) = (word.px_x as f32 * scale_x, word.px_y as f32 * scale_y);
            let (dx1, dy1) = (
                (word.px_x as f32 + word.px_w as f32) * scale_x,
                (word.px_y as f32 + word.px_h as f32) * scale_y,
            );
            let (ax, ay) = user_corner(view_box, rotation, dx0, dy0);
            let (bx, by) = user_corner(view_box, rotation, dx1, dy1);
            DomNode {
                id: format!("p{page_number}/ocr{idx}"),
                kind: NodeKind::Paragraph,
                bbox: Rect::new(ax.min(bx), ay.min(by), ax.max(bx), ay.max(by)),
                text: Some(word.text.clone()),
                cells: None,
                style: None,
                source_op_indices: Vec::new(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use aclonebat_pde::{ImagePlacement, TextRun};

    use super::*;

    fn media_box() -> Rect {
        Rect::new(0.0, 0.0, 612.0, 792.0)
    }

    fn text_run(bbox: Rect) -> PdeElement {
        PdeElement::TextRun(TextRun {
            text: "Hello".to_string(),
            font_name: "F1".to_string(),
            font_size: 12.0,
            bbox,
            op_index: 0,
            in_form: false,
        })
    }

    fn image(bbox: Rect, op_index: usize) -> PdeElement {
        PdeElement::Image(ImagePlacement {
            xobject_name: "Im1".to_string(),
            bbox,
            op_index,
            in_form: false,
        })
    }

    fn page(elements: Vec<PdeElement>) -> PdePageContent {
        PdePageContent {
            page_number: 1,
            media_box: media_box(),
            crop_box: media_box(),
            rotation: 0,
            elements,
        }
    }

    #[test]
    fn native_text_page_is_not_scanned() {
        let pde = page(vec![
            text_run(Rect::new(72.0, 700.0, 200.0, 712.0)),
            image(Rect::new(72.0, 300.0, 172.0, 400.0), 1),
        ]);
        let analysis = detect_scanned_page(&pde);
        assert!(!analysis.is_scanned);
        assert_eq!(analysis.text_run_count, 1);
        assert_eq!(analysis.image_count, 1);
        let expected = (100.0 * 100.0) / (612.0 * 792.0);
        assert!(
            (analysis.image_coverage_ratio - expected).abs() < 1e-6,
            "{} vs {expected}",
            analysis.image_coverage_ratio
        );
    }

    #[test]
    fn scanned_image_only_page_is_detected() {
        let pde = page(vec![image(media_box(), 0)]);
        let analysis = detect_scanned_page(&pde);
        assert!(analysis.is_scanned);
        assert_eq!(analysis.text_run_count, 0);
        assert_eq!(analysis.image_count, 1);
        assert_eq!(analysis.image_coverage_ratio, 1.0);
    }

    #[test]
    fn small_image_only_page_is_not_scanned() {
        // Image covers well under half the page: not scanned content.
        let pde = page(vec![image(Rect::new(0.0, 0.0, 306.0, 396.0), 0)]);
        let analysis = detect_scanned_page(&pde);
        assert!(!analysis.is_scanned);
        assert_eq!(analysis.text_run_count, 0);
        assert_eq!(analysis.image_count, 1);
        assert_eq!(analysis.image_coverage_ratio, 0.25);
    }

    #[test]
    fn empty_page_is_not_scanned() {
        let analysis = detect_scanned_page(&page(vec![]));
        assert!(!analysis.is_scanned);
        assert_eq!(analysis.image_coverage_ratio, 0.0);
    }

    #[test]
    fn ocr_word_coordinates_flip_y_axis_and_scale_to_pdf_space() {
        // 1224x1584 image over a 612x792 page: scale 0.5 on both axes.
        let words = vec![
            OcrWord {
                text: "Hello".to_string(),
                px_x: 200,
                px_y: 100,
                px_w: 200,
                px_h: 40,
                confidence: 0.9,
            },
            OcrWord {
                text: "bottom".to_string(),
                px_x: 0,
                px_y: 1584 - 20,
                px_w: 100,
                px_h: 20,
                confidence: 0.5,
            },
        ];
        let nodes = ocr_words_to_dom_nodes(2, media_box(), 1224, 1584, &words);
        assert_eq!(nodes.len(), 2);

        assert_eq!(nodes[0].id, "p2/ocr0");
        assert_eq!(nodes[0].kind, NodeKind::Paragraph);
        assert_eq!(nodes[0].text.as_deref(), Some("Hello"));
        assert_eq!(nodes[0].cells, None);
        assert!(nodes[0].style.is_none());
        assert!(nodes[0].source_op_indices.is_empty());
        // x: 200*0.5=100 .. 400*0.5=200
        // y (bottom-left origin): top pixel edge 100 -> 792-50=742 (y1),
        // bottom pixel edge 140 -> 792-70=722 (y0)
        assert_eq!(nodes[0].bbox, Rect::new(100.0, 722.0, 200.0, 742.0));

        assert_eq!(nodes[1].id, "p2/ocr1");
        // Bottom pixel row maps to the bottom of the page.
        assert_eq!(nodes[1].bbox, Rect::new(0.0, 0.0, 50.0, 10.0));
    }

    #[test]
    fn ocr_word_coordinates_respect_nonzero_media_box_origin() {
        let mb = Rect::new(10.0, 20.0, 622.0, 812.0);
        let words = vec![OcrWord {
            text: "top".to_string(),
            px_x: 0,
            px_y: 0,
            px_w: 612,
            px_h: 10,
            confidence: 1.0,
        }];
        let nodes = ocr_words_to_dom_nodes(3, mb, 612, 792, &words);
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].id, "p3/ocr0");
        assert_eq!(nodes[0].bbox, Rect::new(10.0, 802.0, 622.0, 812.0));
    }

    #[test]
    fn ocr_words_with_zero_image_dimensions_produce_no_nodes() {
        let words = vec![OcrWord {
            text: "x".to_string(),
            px_x: 0,
            px_y: 0,
            px_w: 10,
            px_h: 10,
            confidence: 1.0,
        }];
        assert!(ocr_words_to_dom_nodes(1, media_box(), 0, 792, &words).is_empty());
        assert!(ocr_words_to_dom_nodes(1, media_box(), 612, 0, &words).is_empty());
        let empty_view = Rect::new(10.0, 10.0, 10.0, 10.0);
        assert!(ocr_words_to_dom_nodes_in_view(1, empty_view, 0, 612, 792, &words).is_empty());
    }

    #[test]
    fn ocr_word_coordinates_map_back_from_a_rotated_crop_box() {
        // A 200x100pt CropBox rotated 90 degrees renders as a 100x200 image,
        // so the pixel axes are swapped relative to user space.
        let view = Rect::new(100.0, 200.0, 300.0, 300.0);
        let words = vec![OcrWord {
            text: "A".to_string(),
            px_x: 0,
            px_y: 0,
            px_w: 100,
            px_h: 50,
            confidence: 1.0,
        }];
        let nodes = ocr_words_to_dom_nodes_in_view(4, view, 90, 100, 200, &words);
        // Image top-left maps to the CropBox bottom-left: user +y runs along
        // the image's +x, user +x along the image's +y.
        assert_eq!(nodes[0].bbox, Rect::new(100.0, 200.0, 150.0, 300.0));

        let nodes = ocr_words_to_dom_nodes_in_view(4, view, 180, 200, 100, &words);
        // Half-turned: the image top-left maps to the CropBox top-right.
        assert_eq!(nodes[0].bbox, Rect::new(200.0, 200.0, 300.0, 250.0));

        let nodes = ocr_words_to_dom_nodes_in_view(4, view, 270, 100, 200, &words);
        assert_eq!(nodes[0].bbox, Rect::new(250.0, 200.0, 300.0, 300.0));

        // Unknown rotations fall back to the unrotated mapping.
        let plain = ocr_words_to_dom_nodes_in_view(4, view, 0, 200, 100, &words);
        let wrapped = ocr_words_to_dom_nodes_in_view(4, view, 360, 200, 100, &words);
        assert_eq!(plain[0].bbox, wrapped[0].bbox);
    }

    #[test]
    fn parse_tsv_output_extracts_word_rows_and_normalizes_confidence() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                   1\t1\t0\t0\t0\t0\t0\t0\t612\t792\t-1\t\n\
                   4\t1\t1\t1\t1\t0\t100\t100\t200\t40\t-1\t\n\
                   5\t1\t1\t1\t1\t1\t100\t100\t120\t40\t87.5\tHello\n\
                   5\t1\t1\t1\t1\t2\t230\t100\t70\t40\t42\tworld\n";
        let words = parse_tsv_output(tsv);
        assert_eq!(words.len(), 2);
        assert_eq!(words[0].text, "Hello");
        assert_eq!(
            (words[0].px_x, words[0].px_y, words[0].px_w, words[0].px_h),
            (100, 100, 120, 40)
        );
        assert_eq!(words[0].confidence, 0.875);
        assert_eq!(words[1].text, "world");
        assert_eq!(words[1].confidence, 0.42);
    }
}
