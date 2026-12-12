//! End-to-end flows over real PDF bytes: open → dissect → edit / move /
//! delete / redact → save → reload and verify.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cognitive_complexity,
    clippy::too_many_lines,
    reason = "E2E scenarios assert step by step; a panic is the test failure"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use aclonebat_core::{Content, EditOp, Error, PageDom, Rect, Renderer, SaveMode, Session, View};
use lopdf::{Dictionary, Document, Object, Stream, dictionary};

const FORM: &str = "BT /F1 10 Tf 72 100 Td (secret form) Tj ET";

/// A document whose pages share one resource dictionary: font `F1`
/// (Helvetica, WinAnsi), form `Fm1` (draws [`FORM`]), 1×1 image `Im1`, and
/// `Loop`, a form that draws itself.
fn pdf(pages: &[&str], pages_attrs: Dictionary) -> Vec<u8> {
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica", "Encoding" => "WinAnsiEncoding",
    });
    let form_resources = dictionary! { "Font" => dictionary! { "F1" => font } };
    let form = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 612.into(), 792.into()], "Resources" => form_resources },
        FORM.as_bytes().to_vec(),
    ));
    let image = doc.add_object(Stream::new(
        dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 1, "Height" => 1, "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8 },
        vec![0x7f],
    ));
    let looping = doc.new_object_id();
    doc.set_object(
        looping,
        Stream::new(
            dictionary! { "Type" => "XObject", "Subtype" => "Form", "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Resources" => dictionary! { "XObject" => dictionary! { "Loop" => looping } } },
            b"/Loop Do".to_vec(),
        ),
    );
    let resources = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font },
        "XObject" => dictionary! { "Fm1" => form, "Im1" => image, "Loop" => looping },
    });
    let kids: Vec<Object> = pages
        .iter()
        .map(|content| {
            let contents = doc.add_object(Stream::new(Dictionary::new(), content.as_bytes().to_vec()));
            let page = dictionary! { "Type" => "Page", "Parent" => pages_id, "Contents" => contents, "Resources" => resources };
            doc.add_object(page).into()
        })
        .collect();
    let mut node = dictionary! {
        "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids,
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    };
    for (key, value) in pages_attrs {
        node.set(key, value);
    }
    doc.set_object(pages_id, node);
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).unwrap();
    bytes
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("aclonebat-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn texts(dom: &PageDom) -> Vec<String> {
    dom.nodes.iter().filter_map(|n| n.content.text()).map(|t| t.text.replace('\n', " ")).collect()
}

fn id_of(dom: &PageDom, text: &str) -> String {
    let node = dom.nodes.iter().find(|n| n.content.text().is_some_and(|t| t.text.starts_with(text)));
    node.unwrap_or_else(|| panic!("no node starting with {text:?} in {:?}", texts(dom))).id.clone()
}

fn replace(node_id: &str, text: &str) -> EditOp {
    EditOp::ReplaceText { node_id: node_id.into(), text: text.into() }
}

const REPORT: &str = "BT /F1 20 Tf 72 720 Td (Quarterly Report) Tj ET
BT /F1 11 Tf 72 690 Td (Revenue grew in every) Tj 0 -13 Td (region this quarter.) Tj ET
BT /F1 11 Tf 72 600 Td (Appendix follows.) Tj ET
q 1 0 0 1 300 300 cm /Fm1 Do Q";

#[test]
fn edit_move_delete_undo_then_save_and_reload() {
    let source = temp("report.pdf");
    let original = pdf(&[REPORT], Dictionary::new());
    std::fs::write(&source, &original).unwrap();
    let mut session = Session::open(&source).unwrap();
    let dom = session.page(1).unwrap().clone();
    assert!(matches!(&dom.nodes[0].content, Content::Heading(t) if t.text == "Quarterly Report"));
    assert!(texts(&dom).contains(&"Revenue grew in every region this quarter.".to_owned()));
    let (heading, body, appendix) = (dom.nodes[0].id.clone(), id_of(&dom, "Revenue"), id_of(&dom, "Appendix"));
    let form = dom.nodes.iter().find(|n| !n.editable()).expect("form text is read-only");

    // Invalid edits fail before anything changes.
    let bad = session.apply(1, &[replace(&heading, "Report 😀")], false).unwrap_err();
    assert!(matches!(bad, Error::Unencodable { ch: '😀', .. }) && bad.to_string().contains("cannot encode"));
    assert!(matches!(session.apply(1, &[replace(&form.id, "x")], false), Err(Error::ReadOnly(_))));
    assert!(matches!(session.apply(1, &[replace("p1/zz", "x")], false), Err(Error::NodeNotFound(_))));
    let report = session.apply(1, &[replace(&body, "Revenue grew everywhere this quarter.")], true).unwrap();
    assert!(report.dry_run && report.warnings.is_empty());
    assert_eq!(session.edited_bytes().unwrap().as_slice(), &original[..], "dry runs change nothing");
    assert_eq!((session.undo_depth(1), session.page(1).unwrap()), (0, &dom));

    session.apply(1, &[replace(&body, "Revenue grew everywhere this quarter.")], false).unwrap();
    session.apply(1, &[EditOp::MoveNode { node_id: heading, dx: 10.0, dy: -5.0 }], false).unwrap();
    session.apply(1, &[EditOp::DeleteNode { node_id: appendix.clone() }], false).unwrap();
    session.undo(1).unwrap();
    assert_eq!(session.undo_depth(1), 2);
    assert!(texts(session.page(1).unwrap()).contains(&"Appendix follows.".to_owned()));
    session.apply(1, &[EditOp::DeleteNode { node_id: appendix }], false).unwrap();

    assert!(matches!(session.save(&source, SaveMode::Incremental), Err(Error::WouldOverwriteOriginal(_))));
    let incremental = temp("report-incremental.pdf");
    assert_eq!(session.save(&incremental, SaveMode::Incremental).unwrap().mode_used, SaveMode::Incremental);
    let saved = std::fs::read(&incremental).unwrap();
    assert!(saved.starts_with(&original), "incremental save keeps the original bytes as a prefix");
    let compact = temp("report-compact.pdf");
    assert_eq!(session.save(&compact, SaveMode::Compact).unwrap().mode_used, SaveMode::Compact);

    for path in [incremental, compact] {
        let mut reloaded = Session::open(&path).unwrap();
        let dom = reloaded.page(1).unwrap();
        let found = texts(dom);
        assert!(found.contains(&"Revenue grew everywhere this quarter.".to_owned()), "{found:?}");
        assert!(!found.iter().any(|t| t.contains("Appendix")), "{found:?}");
        let moved = dom.nodes.iter().find(|n| n.content.text().is_some_and(|t| t.text == "Quarterly Report")).unwrap();
        assert!((moved.bbox.x0 - 82.0).abs() < 0.01 && (moved.bbox.y1 - dom.nodes[0].bbox.y1).abs() < 0.01);
        assert!((moved.bbox.y0 - 715.0).abs() < 0.5, "moved down by 5pt: {:?}", moved.bbox);
    }
}

#[test]
fn dissects_lists_tables_columns_forms_and_geometry() {
    let lists = "BT /F1 11 Tf 72 700 Td (\\225 First item) Tj ET
BT /F1 11 Tf 72 686 Td (2\\) Second item) Tj ET
BT /F1 11 Tf 72 640 Td (A docu-) Tj 0 -13 Td (ment wraps.) Tj ET";
    let mut whitespace = String::new();
    for (row, cells) in [["Name", "Qty", "Price"], ["Apple", "3", "1.20"], ["Pear", "10", "0.80"]].iter().enumerate() {
        for (cell, x) in cells.iter().zip([72, 200, 330]) {
            whitespace.push_str(&format!("BT /F1 10 Tf {x} {} Td ({cell}) Tj ET\n", 700 - row * 14));
        }
    }
    let ruled = "72 600 m 272 600 l S 72 620 m 272 620 l S 72 640 m 272 640 l S
72 600 m 72 640 l S 172 600 m 172 640 l S 272 600 m 272 640 l S
BT /F1 10 Tf 80 626 Td (A1) Tj ET BT /F1 10 Tf 180 626 Td (B1) Tj ET
BT /F1 10 Tf 80 606 Td (A2) Tj ET BT /F1 10 Tf 180 606 Td (B2) Tj ET";
    let mut columns = String::new();
    for line in 0..5 {
        let y = 700 - line * 13;
        columns.push_str(&format!("BT /F1 10 Tf 72 {y} Td (Left column words in line {line}) Tj ET\n"));
        columns.push_str(&format!("BT /F1 10 Tf 330 {y} Td (Right column words in line {line}) Tj ET\n"));
    }
    let scan = "q 612 0 0 792 0 0 cm /Im1 Do Q /Loop Do";
    let bytes = pdf(&[lists, &whitespace, ruled, &columns, scan], Dictionary::new());
    let mut session = Session::from_bytes(bytes).unwrap();

    let dom = session.page(1).unwrap();
    let kinds: Vec<_> = dom.nodes.iter().map(|n| &n.content).collect();
    assert!(matches!(kinds[0], Content::ListItem(t) if t.text == "First item"), "{kinds:?}");
    assert!(matches!(kinds[1], Content::ListItem(t) if t.text == "Second item"), "{kinds:?}");
    assert!(matches!(kinds[2], Content::Paragraph(t) if t.text == "A document wraps."), "{kinds:?}");

    let dom = session.page(2).unwrap();
    assert!(matches!(dom.nodes[0].content, Content::Table { rows: 3, cols: 3 }), "{:?}", dom.nodes[0]);
    assert_eq!(dom.nodes.len(), 10);
    assert!(matches!(&dom.nodes[9].content, Content::TableCell { row: 2, col: 2, text } if text.text == "0.80"));

    let dom = session.page(3).unwrap();
    assert!(matches!(dom.nodes[0].content, Content::Table { rows: 2, cols: 2 }), "{:?}", dom.nodes);
    assert!(dom.to_markdown().contains("| A1 | B1 |\n| --- | --- |\n| A2 | B2 |"), "{}", dom.to_markdown());
    let table = dom.nodes[0].id.clone();
    session.apply(3, &[EditOp::MoveNode { node_id: table.clone(), dx: 0.0, dy: -100.0 }], false).unwrap();
    assert!(session.page(3).unwrap().nodes.iter().all(|n| n.bbox.y1 <= 541.0), "cells move with their table");
    session.apply(3, &[EditOp::DeleteNode { node_id: table }], false).unwrap();
    assert!(session.page(3).unwrap().nodes.is_empty(), "cells are deleted with their table");

    let found = texts(session.page(4).unwrap());
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].starts_with("Left column words in line 0") && found[0].ends_with("line 4"), "{found:?}");
    assert!(found[1].starts_with("Right column"), "{found:?}");

    let dom = session.page(5).unwrap();
    assert!(matches!(dom.nodes.as_slice(), [n] if n.content == Content::Image), "self-drawing form terminates");
    assert!(session.detect_scan(5).unwrap().is_scanned && !session.detect_scan(1).unwrap().is_scanned);

    let rotated = pdf(
        &["BT /F1 10 Tf 50 50 Td (x) Tj ET"],
        dictionary! {
            "CropBox" => vec![10.into(), 20.into(), 700.into(), 500.into()], "Rotate" => 450,
        },
    );
    let mut session = Session::from_bytes(rotated).unwrap();
    let dom = session.page(1).unwrap();
    assert_eq!((dom.view_box, dom.rotation), (Rect::new(10.0, 20.0, 612.0, 500.0), 90));
    assert!(matches!(session.page(2), Err(Error::PageOutOfRange { page: 2, count: 1 })));
}

#[test]
fn redaction_removes_content_and_forces_a_compact_save() {
    let content = "BT /F1 12 Tf 72 700 Td (SSN 123-45-6789) Tj ET
BT /F1 12 Tf 72 650 Td (Public text) Tj ET
/Fm1 Do
q 100 0 0 100 300 300 cm /Im1 Do Q";
    let mut session = Session::from_bytes(pdf(&[content], Dictionary::new())).unwrap();
    let public = id_of(session.page(1).unwrap(), "Public");
    session.apply(1, &[EditOp::MoveNode { node_id: public, dx: 5.0, dy: 0.0 }], false).unwrap();
    assert!(matches!(session.redact(1, &[], &["123-45".into()]), Err(Error::PendingEdits(1))));
    session.undo(1).unwrap();

    let image_box = Rect::new(290.0, 290.0, 410.0, 410.0);
    let report = session.redact(1, &[image_box], &["123-45".into(), "SECRET".into()]).unwrap();
    assert!(report.verified_clean);
    assert_eq!(report.removed_ops, 3, "SSN text, form Do, image Do");
    let dom = session.page(1).unwrap();
    assert_eq!(texts(dom), ["Public text"]);
    assert!(matches!(dom.nodes.last().map(|n| &n.content), Some(Content::Graphic)), "black box drawn");
    assert_eq!(session.undo_depth(1), 0, "redaction re-baselines the page");

    let output = temp("redacted.pdf");
    let saved = session.save(&output, SaveMode::Incremental).unwrap();
    assert_eq!(saved.mode_used, SaveMode::Compact);
    assert!(saved.warnings[0].contains("redaction"));
    let doc = Document::load(&output).unwrap();
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream() {
            let data = stream.decompressed_content().unwrap_or_else(|_| stream.content.clone());
            let text = String::from_utf8_lossy(&data);
            assert!(!text.contains("123-45") && !text.contains("secret"), "leaked: {text}");
            assert!(stream.dict.get(b"Subtype").and_then(Object::as_name).ok() != Some(b"Image"), "image kept");
        }
    }
    assert!(Session::open(&output).unwrap().search("public").unwrap().len() == 1);
}

/// 1500-cell ruled table at 6pt: the dense-page path end to end.
#[test]
fn dense_table_edit_move_render_and_incremental_reload() {
    let mut content = String::new();
    for row in 0..=60 {
        content.push_str(&format!("12 {y} m 587 {y} l S\n", y = 24 + row * 12));
    }
    for col in 0..=25 {
        content.push_str(&format!("{x} 24 m {x} 744 l S\n", x = 12 + col * 23));
    }
    for i in 0..1500 {
        content.push_str(&format!("BT /F1 6 Tf {} {} Td ({i}) Tj ET\n", 14 + (i % 25) * 23, 27 + (i / 25) * 12));
    }
    let mut session = Session::from_bytes(pdf(&[&content], Dictionary::new())).unwrap();
    let start = Instant::now();
    let dom = session.page(1).unwrap().clone();
    eprintln!("inspect {:?}", start.elapsed());
    assert_eq!(dom.nodes.len(), 1501);
    let (table, cell, x) = (dom.nodes[0].id.clone(), id_of(&dom, "760"), dom.nodes[0].bbox.x0);
    let long = replace(&cell, "Long replacement text that cannot fit in this cell");
    let report = session.apply(1, &[long], true).unwrap();
    assert_eq!(report.warnings.len(), 1);
    assert_eq!(report.warnings[0].node_id, cell);

    let ops = [replace(&cell, "ABC"), EditOp::MoveNode { node_id: table, dx: 5.0, dy: 0.0 }];
    let render = std::env::var_os("ACLONEBAT_PDFIUM_LIB").is_some();
    let mut renderer = render.then(|| Renderer::new().unwrap());
    let view = View { page: 1, dpi: 96.0, region: None };
    let mut frame = |session: &mut Session| {
        let bytes: Arc<Vec<u8>> = session.edited_bytes().unwrap();
        renderer.as_mut().map(|r| r.render(&bytes, view, None).unwrap())
    };
    let before = frame(&mut session);
    let start = Instant::now();
    session.apply(1, &ops, false).unwrap();
    eprintln!("apply {:?}", start.elapsed());
    let after = frame(&mut session);
    if render {
        assert_ne!(before, after);
        session.undo(1).unwrap();
        assert_eq!(frame(&mut session), before);
        session.apply(1, &ops, false).unwrap();
    }

    let output = temp("dense.pdf");
    let start = Instant::now();
    assert_eq!(session.save(&output, SaveMode::Incremental).unwrap().mode_used, SaveMode::Incremental);
    eprintln!("save {:?}", start.elapsed());
    let mut saved = Session::open(&output).unwrap();
    let dom = saved.page(1).unwrap();
    assert_eq!(dom.nodes.len(), 1501);
    assert!((dom.nodes[0].bbox.x0 - x - 5.0).abs() < 0.01);
    let found = texts(dom);
    assert!(found.contains(&"ABC".to_owned()) && found.contains(&"1499".to_owned()));
}
