use std::time::Instant;

use aclonebat_core::{DocumentSession, OverflowPolicy, PdfSaveMode, SemanticEditOp};
use lopdf::{Document, Stream, dictionary};

#[test]
fn dense_table_edit_move_and_incremental_reload() -> Result<(), Box<dyn std::error::Error>> {
    let mut doc = Document::with_version("1.5");
    let pages = doc.new_object_id();
    let font = doc.add_object(dictionary! {
        "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        "Encoding" => "WinAnsiEncoding",
    });
    let mut content = String::new();
    for row in 0..=60 {
        let y = 24 + row * 12;
        content.push_str(&format!("12 {y} m 587 {y} l S\n"));
    }
    for col in 0..=25 {
        let x = 12 + col * 23;
        content.push_str(&format!("{x} 24 m {x} 744 l S\n"));
    }
    for i in 0..1500 {
        let x = 14 + (i % 25) * 23;
        let y = 27 + (i / 25) * 12;
        content.push_str(&format!("BT /F1 6 Tf {x} {y} Td ({i}) Tj ET\n"));
    }
    let stream = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
    let page = doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => pages, "Contents" => stream,
        "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
        "MediaBox" => vec![0.into(), 0.into(), 612.into(), 792.into()],
    });
    doc.set_object(
        pages,
        dictionary! {
            "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1,
        },
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
    doc.trailer.set("Root", catalog);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes)?;

    let mut session = DocumentSession::from_bytes(&bytes)?;
    let start = Instant::now();
    let dom = session.inspect_page(1)?;
    eprintln!("inspect {:?}", start.elapsed());
    assert_eq!(dom.nodes.len(), 1501);
    let cell = dom
        .nodes
        .iter()
        .find(|n| n.text.as_deref() == Some("760"))
        .expect("cell");
    let id = cell.id.clone();
    let table = dom.nodes[0].id.clone();
    let x = dom.nodes[0].bbox.x0;
    let oversized = SemanticEditOp::ReplaceText {
        node_id: id.clone(),
        text: "Long replacement text that cannot fit in this cell".into(),
        overflow: OverflowPolicy::Warn,
    };
    let report = session.apply_edits(1, &[oversized], true)?;
    assert_eq!(report.warnings.len(), 1);
    assert_eq!(report.warnings[0].node_id, id);
    let ops = [
        SemanticEditOp::ReplaceText {
            node_id: id,
            text: "ABC".into(),
            overflow: OverflowPolicy::Auto,
        },
        SemanticEditOp::MoveNode {
            node_id: table,
            dx: 5.0,
            dy: 0.0,
        },
    ];
    // Workspace tests can also run on machines without the PDFium binary.
    let preview = std::env::var_os("ACLONEBAT_PDFIUM_LIB").is_some();
    let before = if preview {
        Some(session.render_page_png(1, 96.0, None)?)
    } else {
        None
    };
    let start = Instant::now();
    session.apply_edits(1, &ops, true)?;
    assert_eq!(session.page_undo_depth(1), 0);
    session.apply_edits(1, &ops, false)?;
    eprintln!("dry run + apply {:?}", start.elapsed());
    if let Some(original) = before {
        let start = Instant::now();
        let edited = session.render_page_png(1, 96.0, None)?;
        eprintln!("edited PDFium preview {:?}", start.elapsed());
        assert!(edited != original);
        assert!(session.render_page_png(1, 96.0, None)? == edited);
        session.undo(1)?;
        assert!(session.render_page_png(1, 96.0, None)? == original);
        session.apply_edits(1, &ops, false)?;
    }
    let output = std::env::temp_dir().join(format!("aclonebat-dense-{}.pdf", std::process::id()));
    let start = Instant::now();
    let report = session.save(&output, PdfSaveMode::Incremental)?;
    eprintln!("save {:?}", start.elapsed());
    assert_eq!(report.mode_used, PdfSaveMode::Incremental);
    let mut saved = DocumentSession::open(&output)?;
    std::fs::remove_file(output)?;
    let dom = saved.inspect_page(1)?;
    assert_eq!(dom.nodes.len(), 1501);
    assert!((dom.nodes[0].bbox.x0 - x - 5.0).abs() < 0.01);
    assert!(dom.nodes.iter().any(|n| n.text.as_deref() == Some("ABC")));
    assert!(dom.nodes.iter().any(|n| n.text.as_deref() == Some("1499")));
    Ok(())
}
