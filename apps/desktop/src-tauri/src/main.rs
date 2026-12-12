#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::{Arc, Mutex, MutexGuard};

use aclonebat_core::{
    DissectedPageDom, DocumentSession, PdfDocumentInfo, PdfSaveMode, SaveReport, SearchHit,
    SemanticEditOp, SemanticEditReport,
};
use tauri::ipc::Response;
use tauri::State;

const NO_DOCUMENT_OPEN: &str = "no PDF open";

/// One open PDF, shared between the webview's async command handlers.
///
/// Every command runs on a blocking worker thread, so PDF parsing, dissection
/// and PDFium rasterization never stall the Tauri main thread.
struct AppState {
    session: Arc<Mutex<Option<DocumentSession>>>,
}

type SharedSession = Arc<Mutex<Option<DocumentSession>>>;

/// Locks the session slot, mapping a poisoned mutex to an IPC error string.
fn session_guard(session: &SharedSession) -> Result<MutexGuard<'_, Option<DocumentSession>>, String> {
    session
        .lock()
        .map_err(|error| format!("session lock poisoned: {error}"))
}

/// Maps a blocking-task join failure to an IPC error string.
fn join_error(error: tauri::Error) -> String {
    format!("background task failed: {error}")
}

#[tauri::command]
async fn open_pdf(path: String, state: State<'_, AppState>) -> Result<PdfDocumentInfo, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let opened = DocumentSession::open(&path).map_err(|error| error.to_string())?;
        let info = opened.info();
        *session_guard(&shared)? = Some(opened);
        Ok(info)
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn inspect_page(page: u32, state: State<'_, AppState>) -> Result<DissectedPageDom, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session
            .inspect_page(page)
            .cloned()
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn apply_edits(
    page: u32,
    ops: Vec<SemanticEditOp>,
    dry_run: bool,
    state: State<'_, AppState>,
) -> Result<SemanticEditReport, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session
            .apply_edits(page, &ops, dry_run)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)?
}

/// Renders the current (edited) page to PNG and returns the raw bytes as an
/// ArrayBuffer (never a JSON number array).
#[tauri::command]
async fn render_page_png(
    page: u32,
    dpi: f32,
    state: State<'_, AppState>,
) -> Result<Response, String> {
    let shared = Arc::clone(&state.session);
    let png = tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session
            .render_page_png(page, dpi, None)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)??;
    Ok(Response::new(png))
}

#[tauri::command]
async fn undo_page(page: u32, state: State<'_, AppState>) -> Result<DissectedPageDom, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session.undo(page).map_err(|error| error.to_string())?;
        session
            .inspect_page(page)
            .cloned()
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)?
}

/// Number of undoable edit transactions still available on `page`.
#[tauri::command]
async fn page_undo_depth(page: u32, state: State<'_, AppState>) -> Result<usize, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let guard = session_guard(&shared)?;
        let session = guard.as_ref().ok_or(NO_DOCUMENT_OPEN)?;
        Ok(session.page_undo_depth(page))
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn search_pdf(query: String, state: State<'_, AppState>) -> Result<Vec<SearchHit>, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session.search(&query).map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)?
}

/// Saves the edited document. Refuses to write over the PDF that was opened.
#[tauri::command]
async fn save_pdf(
    output_path: String,
    compact: bool,
    state: State<'_, AppState>,
) -> Result<SaveReport, String> {
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        let mode = if compact {
            PdfSaveMode::Compact
        } else {
            PdfSaveMode::Incremental
        };
        session
            .save(&output_path, mode)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn pick_pdf_file() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(pick_pdf_file_blocking)
        .await
        .map_err(join_error)?
}

/// Native "Open PDF" dialog. The desktop build targets Windows, where the
/// shell's dialog is available without pulling in a network-capable crate.
#[cfg(windows)]
fn pick_pdf_file_blocking() -> Result<Option<String>, String> {
    let script = "Add-Type -AssemblyName System.Windows.Forms; \
        $dialog = New-Object System.Windows.Forms.OpenFileDialog; \
        $dialog.Filter = 'PDF files (*.pdf)|*.pdf'; \
        $dialog.Title = 'Open PDF'; \
        if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dialog.FileName }";
    let output = std::process::Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .map_err(|error| format!("failed to launch the PowerShell file dialog: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            "PowerShell file dialog failed".to_string()
        } else {
            stderr
        });
    }
    let picked = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(if picked.is_empty() { None } else { Some(picked) })
}

#[cfg(not(windows))]
fn pick_pdf_file_blocking() -> Result<Option<String>, String> {
    Err("The browse dialog is only available on Windows; type a local PDF path instead."
        .to_string())
}

fn main() {
    tauri::Builder::default()
        .manage(AppState {
            session: Arc::new(Mutex::new(None)),
        })
        .invoke_handler(tauri::generate_handler![
            open_pdf,
            inspect_page,
            apply_edits,
            render_page_png,
            save_pdf,
            undo_page,
            page_undo_depth,
            search_pdf,
            pick_pdf_file
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Aclonebat desktop app");
}
