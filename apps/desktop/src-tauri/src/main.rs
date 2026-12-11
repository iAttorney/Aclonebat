#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Mutex;

use aclonebat_core::{
    DissectedPageDom, DocumentSession, PdfDocumentInfo, PdfSaveMode, SearchHit, SemanticEditOp,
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
fn undo_page(page: u32, state: State<'_, AppState>) -> Result<DissectedPageDom, String> {
    let mut guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_mut().ok_or("no PDF open")?;
    session.undo(page).map_err(|e| e.to_string())?;
    session
        .inspect_page(page)
        .cloned()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn search_pdf(query: String, state: State<'_, AppState>) -> Result<Vec<SearchHit>, String> {
    let mut guard = state.session.lock().map_err(|e| e.to_string())?;
    let session = guard.as_mut().ok_or("no PDF open")?;
    session.search(&query).map_err(|e| e.to_string())
}

#[tauri::command]
fn render_live_preview_png(
    page: u32,
    dpi: f32,
    state: State<'_, AppState>,
) -> Result<Vec<u8>, String> {
    // Write the current edited session to a temp file (never the user's
    // original), render it through a fresh session, then remove the temp.
    let tmp_path =
        std::env::temp_dir().join(format!("aclonebat_preview_{}.pdf", std::process::id()));

    let save_result = {
        let mut guard = state.session.lock().map_err(|e| e.to_string())?;
        let session = guard.as_mut().ok_or("no PDF open")?;
        session
            .save(&tmp_path, PdfSaveMode::Incremental)
            .map_err(|e| e.to_string())
    };
    if let Err(error) = save_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(error);
    }

    let render_result = DocumentSession::open(&tmp_path)
        .map_err(|e| e.to_string())
        .and_then(|preview_session| {
            preview_session
                .render_page_png(page, dpi, None)
                .map_err(|e| e.to_string())
        });

    let _ = std::fs::remove_file(&tmp_path);
    render_result
}

#[tauri::command]
fn pick_pdf_file() -> Result<Option<String>, String> {
    #[cfg(not(windows))]
    {
        Err(
            "Browse dialog is only available on Windows; type a local PDF path instead."
                .to_string(),
        )
    }
    #[cfg(windows)]
    {
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
            $dialog = New-Object System.Windows.Forms.OpenFileDialog; \
            $dialog.Filter = 'PDF files (*.pdf)|*.pdf'; \
            $dialog.Title = 'Open PDF'; \
            if ($dialog.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) { Write-Output $dialog.FileName }";
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", script])
            .output()
            .map_err(|e| format!("failed to launch PowerShell file dialog: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if stderr.is_empty() {
                "PowerShell file dialog failed".to_string()
            } else {
                stderr
            });
        }
        let picked = String::from_utf8_lossy(&output.stdout).trim().to_string();
        Ok(if picked.is_empty() {
            None
        } else {
            Some(picked)
        })
    }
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
            save_pdf,
            undo_page,
            search_pdf,
            render_live_preview_png,
            pick_pdf_file
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Aclonebat desktop app");
}
