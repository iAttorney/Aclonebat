#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use flate2::{Compression, write::GzEncoder};
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use aclonebat_core::{
    DocumentSession, NodeKind, PdfDocumentInfo, PdfRect, PdfSaveMode, PreviewRenderer, SaveReport,
    SearchHit, SemanticEditOp, SemanticEditReport, TextStyle,
};
use tauri::State;
use tauri::ipc::Response;

const NO_DOCUMENT_OPEN: &str = "no PDF open";

/// One open PDF, shared between the webview's async command handlers.
///
/// Every command runs on a blocking worker thread, so PDF parsing, dissection
/// and PDFium rasterization never stall the Tauri main thread.
struct AppState {
    session: SharedSession,
    renderer: Arc<Mutex<PreviewRenderer>>,
    foreground: Arc<AtomicU64>,
}

type SharedSession = Arc<Mutex<Option<DocumentSession>>>;

/// Locks the session slot, mapping a poisoned mutex to an IPC error string.
fn session_guard(
    session: &SharedSession,
) -> Result<MutexGuard<'_, Option<DocumentSession>>, String> {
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
    state.foreground.fetch_add(1, Ordering::Relaxed);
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

#[derive(Serialize)]
struct UiDomNode {
    id: String,
    kind: NodeKind,
    bbox: PdfRect,
    text: Option<String>,
    style: Option<TextStyle>,
    editable: bool,
}

#[derive(Serialize)]
struct UiPageDom {
    page_number: u32,
    media_box: PdfRect,
    view_box: PdfRect,
    rotation: u16,
    nodes: Vec<UiDomNode>,
}

#[derive(Serialize)]
struct PageUpdate {
    dom: Option<UiPageDom>,
    undo_depth: usize,
    report: Option<SemanticEditReport>,
}

impl PageUpdate {
    fn read(
        session: &mut DocumentSession,
        page: u32,
        report: Option<SemanticEditReport>,
    ) -> Result<Self, String> {
        let undo_depth = session.page_undo_depth(page);
        if report.as_ref().is_some_and(|r| r.dry_run) {
            return Ok(Self {
                dom: None,
                undo_depth,
                report,
            });
        }
        let dom = session.inspect_page(page).map_err(|e| e.to_string())?;
        let nodes = dom
            .nodes
            .iter()
            .map(|node| UiDomNode {
                id: node.id.clone(),
                kind: node.kind,
                bbox: node.bbox,
                text: node.text.clone(),
                style: node.style.clone(),
                editable: !node.source_op_indices.is_empty(),
            })
            .collect();
        Ok(Self {
            dom: Some(UiPageDom {
                page_number: page,
                media_box: dom.media_box,
                view_box: dom.view_box,
                rotation: dom.rotation,
                nodes,
            }),
            undo_depth,
            report,
        })
    }

    // Compress only the semantic data, outside the session lock.
    fn encode(self) -> Result<Vec<u8>, String> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        serde_json::to_writer(&mut encoder, &self).map_err(|e| e.to_string())?;
        encoder.finish().map_err(|e| e.to_string())
    }
}

#[tauri::command]
async fn inspect_page(
    page: u32,
    prefetch: Option<bool>,
    state: State<'_, AppState>,
) -> Result<Response, String> {
    let shared = Arc::clone(&state.session);
    let foreground = Arc::clone(&state.foreground);
    let background = prefetch.unwrap_or(false);
    let ticket = foreground.fetch_add(u64::from(!background), Ordering::Relaxed);
    tauri::async_runtime::spawn_blocking(move || {
        let work = session_guard(&shared)?
            .as_ref()
            .ok_or(NO_DOCUMENT_OPEN)?
            .pending_inspection(page);
        let result = work
            .map(|job| job.run())
            .transpose()
            .map_err(|e| e.to_string())?;
        let mut guard = session_guard(&shared)?;
        if background && foreground.load(Ordering::Relaxed) != ticket {
            return Err("prefetch cancelled".to_string());
        }
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        if let Some(result) = result {
            session.accept_inspection(result);
        }
        let update = PageUpdate::read(session, page, None)?;
        drop(guard);
        update.encode().map(Response::new)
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
) -> Result<Response, String> {
    state.foreground.fetch_add(1, Ordering::Relaxed);
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        let report = session
            .apply_edits(page, &ops, dry_run)
            .map_err(|e| e.to_string())?;
        let update = PageUpdate::read(session, page, Some(report))?;
        drop(guard);
        update.encode().map(Response::new)
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn render_page(
    page: u32,
    dpi: f32,
    region: Option<[u32; 4]>,
    prefetch: Option<bool>,
    state: State<'_, AppState>,
) -> Result<Response, String> {
    let shared = Arc::clone(&state.session);
    let foreground = Arc::clone(&state.foreground);
    let background = prefetch.unwrap_or(false);
    let ticket = foreground.fetch_add(u64::from(!background), Ordering::Relaxed);
    let renderer = Arc::clone(&state.renderer);
    tauri::async_runtime::spawn_blocking(move || {
        let preview = session_guard(&shared)?
            .as_mut()
            .ok_or(NO_DOCUMENT_OPEN)?
            .page_preview(page)
            .map_err(|e| e.to_string())?;
        if background && foreground.load(Ordering::Relaxed) != ticket {
            return Err("prefetch cancelled".to_string());
        }
        let cancelled = || foreground.load(Ordering::Relaxed) != ticket;
        let check = background.then_some(&cancelled as &dyn Fn() -> bool);
        let mut worker = if background {
            match renderer.try_lock() {
                Ok(worker) => worker,
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err("prefetch cancelled".to_string());
                }
                Err(error) => return Err(error.to_string()),
            }
        } else {
            renderer.lock().map_err(|e| e.to_string())?
        };
        let frame = worker
            .render(&preview, dpi, region, check)
            .map_err(|e| e.to_string())?;
        if background && cancelled() {
            return Err("prefetch cancelled".to_string());
        }
        Ok(Response::new(frame))
    })
    .await
    .map_err(join_error)?
}

#[tauri::command]
async fn undo_page(page: u32, state: State<'_, AppState>) -> Result<Response, String> {
    state.foreground.fetch_add(1, Ordering::Relaxed);
    let shared = Arc::clone(&state.session);
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = session_guard(&shared)?;
        let session = guard.as_mut().ok_or(NO_DOCUMENT_OPEN)?;
        session.undo(page).map_err(|e| e.to_string())?;
        let update = PageUpdate::read(session, page, None)?;
        drop(guard);
        update.encode().map(Response::new)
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
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
        OFN_PATHMUSTEXIST, OPENFILENAMEW,
    };
    let mut path = vec![0u16; 32768];
    let filter: Vec<u16> = "PDF files (*.pdf)\0*.pdf\0\0".encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrFilter: filter.as_ptr(),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: both buffers remain live for the synchronous dialog call.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        // SAFETY: query the error on the same thread immediately after failure.
        return match unsafe { CommDlgExtendedError() } {
            0 => Ok(None),
            code => Err(format!("Open PDF dialog failed ({code:#x})")),
        };
    }
    let end = path
        .iter()
        .position(|&c| c == 0)
        .ok_or("invalid file dialog response")?;
    String::from_utf16(&path[..end])
        .map(Some)
        .map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn pick_pdf_file_blocking() -> Result<Option<String>, String> {
    Err(
        "The browse dialog is only available on Windows; type a local PDF path instead."
            .to_string(),
    )
}

fn main() {
    tauri::Builder::default()
        .manage(AppState {
            session: Arc::new(Mutex::new(None)),
            foreground: Arc::default(),
            renderer: Arc::default(),
        })
        .invoke_handler(tauri::generate_handler![
            open_pdf,
            inspect_page,
            apply_edits,
            render_page,
            save_pdf,
            undo_page,
            search_pdf,
            pick_pdf_file
        ])
        .run(tauri::generate_context!())
        .expect("failed to run Aclonebat desktop app");
}
