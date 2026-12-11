#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Mutex;

use aclonebat_core::{
    DissectedPageDom, DocumentSession, PdfDocumentInfo, PdfSaveMode, SemanticEditOp,
    SemanticEditReport,
};
use tauri::State;

struct AppState {
    session: Mutex<Option<DocumentSession>>,
}

#[tauri::command]
fn open_pdf(path: String, state: State<'_, AppState>) -> Result<PdfDocumentInfo, String> {
    let session = DocumentSession::open(&path).map_err(|e| e.to_string())?;
    let info = session.info();
    *state.session.lock().map_err(|e| e.to_string())? = Some(session);
    Ok(info)
}

#[tauri::command]
fn inspect_page(page: u32, state: State<'_, AppState>) -> Result<DissectedPageDom, String> {
    let mut guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_mut().ok_or("no PDF open")?;
    session
        .inspect_page(page)
        .cloned()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn apply_edits(
    page: u32,
    ops: Vec<SemanticEditOp>,
    dry_run: bool,
    state: State<'_, AppState>,
) -> Result<SemanticEditReport, String> {
    let mut guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_mut().ok_or("no PDF open")?;
    session
        .apply_edits(page, &ops, dry_run)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn render_page_png(page: u32, dpi: f32, state: State<'_, AppState>) -> Result<Vec<u8>, String> {
    let guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_ref().ok_or("no PDF open")?;
    session
        .render_page_png(page, dpi, None)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn save_pdf(output_path: String, compact: bool, state: State<'_, AppState>) -> Result<(), String> {
    let mut guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_mut().ok_or("no PDF open")?;
    let mode = if compact {
        PdfSaveMode::Compact
    } else {
        PdfSaveMode::Incremental
    };
    session.save(&output_path, mode).map_err(|e| e.to_string())
}

fn main() {
    tauri::Builder::default()
        .manage(AppState {
            session: Mutex::new(None),
        })
        .invoke_handler(tauri::generate_handler![
            open_pdf,
            inspect_page,
            apply_edits,
            render_page_png,
            save_pdf
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Aclonebat desktop app");
}
