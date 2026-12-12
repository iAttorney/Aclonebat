#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Thin Tauri adapter over `aclonebat_core::Session`. Every command runs on a
//! blocking worker so parsing, dissection and rasterization never stall the
//! main thread. Foreground commands bump `foreground`; a prefetch carries the
//! value it started with and gives up once that changes.

use std::io::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

use aclonebat_core::{
    DocumentInfo, EditOp, EditReport, Error, PageDom, Renderer, SaveMode, SaveReport, SearchHit, Session, View,
};
use flate2::{Compression, write::GzEncoder};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, ipc::Response};

#[derive(Default)]
struct App {
    session: Mutex<Option<Session>>,
    renderer: Mutex<Option<Renderer>>,
    foreground: AtomicU64,
}

impl App {
    fn session(&self) -> Result<MutexGuard<'_, Option<Session>>, String> {
        self.session.lock().map_err(|e| e.to_string())
    }

    /// Runs `f` on the open session while holding its lock.
    fn with<T>(&self, f: impl FnOnce(&mut Session) -> Result<T, Error>) -> Result<T, String> {
        f(self.session()?.as_mut().ok_or("no PDF open")?).map_err(|e| e.to_string())
    }

    /// Returns the ticket a prefetch compares against; foreground work bumps it.
    fn ticket(&self, prefetch: bool) -> u64 {
        self.foreground.fetch_add(u64::from(!prefetch), Ordering::Relaxed)
    }

    fn cancelled(&self, ticket: u64) -> bool {
        self.foreground.load(Ordering::Relaxed) != ticket
    }
}

async fn blocking<T: Send + 'static>(
    app: AppHandle,
    work: impl FnOnce(&App) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(move || work(&app.state::<App>())).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn open_pdf(app: AppHandle, path: String) -> Result<DocumentInfo, String> {
    blocking(app, move |app| {
        app.ticket(false);
        let session = Session::open(&path).map_err(|e| e.to_string())?;
        let info = session.info();
        *app.session()? = Some(session);
        Ok(info)
    })
    .await
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PageAction {
    Inspect {
        #[serde(default)]
        prefetch: bool,
    },
    Apply {
        ops: Vec<EditOp>,
        dry_run: bool,
    },
    Undo,
}

#[derive(Serialize)]
struct PageUpdate<'a> {
    /// Absent after a dry run, which changes nothing.
    dom: Option<&'a PageDom>,
    undo_depth: usize,
    report: Option<EditReport>,
}

/// Runs `action` on `page` and returns the gzip-compressed `PageUpdate`.
#[tauri::command]
async fn page(app: AppHandle, page: u32, action: PageAction) -> Result<Response, String> {
    blocking(app, move |app| {
        let prefetch = matches!(action, PageAction::Inspect { prefetch: true });
        let ticket = app.ticket(prefetch);
        // Dissect outside the lock so other commands are not blocked.
        let loaded = app.with(|s| s.pending(page).map(|p| p.load()).transpose())?;
        let json = app.with(|session| {
            if prefetch && app.cancelled(ticket) {
                return Err(Error::Cancelled);
            }
            if let Some(loaded) = loaded {
                session.adopt(loaded);
            }
            let report = match action {
                PageAction::Inspect { .. } => None,
                PageAction::Apply { ops, dry_run } => Some(session.apply(page, &ops, dry_run)?),
                PageAction::Undo => session.undo(page).map(|()| None)?,
            };
            let undo_depth = session.undo_depth(page);
            let dom = if report.as_ref().is_some_and(|r| r.dry_run) { None } else { Some(session.page(page)?) };
            Ok(serde_json::to_vec(&PageUpdate { dom, undo_depth, report }))
        })?;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&json.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        encoder.finish().map(Response::new).map_err(|e| e.to_string())
    })
    .await
}

/// RGBA pixels followed by the frame width as a little-endian `u32`.
#[tauri::command]
async fn render_page(
    app: AppHandle,
    page: u32,
    dpi: f32,
    region: Option<[u32; 4]>,
    prefetch: bool,
) -> Result<Response, String> {
    blocking(app, move |app| {
        let ticket = app.ticket(prefetch);
        let bytes = app.with(Session::edited_bytes)?;
        // A prefetch never waits for the renderer.
        let mut renderer = if prefetch {
            app.renderer.try_lock().map_err(|_| Error::Cancelled.to_string())?
        } else {
            app.renderer.lock().map_err(|e| e.to_string())?
        };
        if renderer.is_none() {
            *renderer = Some(Renderer::new().map_err(|e| e.to_string())?);
        }
        let cancelled = || app.cancelled(ticket);
        let cancel = prefetch.then_some(&cancelled as &dyn Fn() -> bool);
        let renderer = renderer.as_mut().ok_or("renderer unavailable")?;
        let mut frame = renderer.render(&bytes, View { page, dpi, region }, cancel).map_err(|e| e.to_string())?;
        frame.rgba.extend_from_slice(&frame.width.to_le_bytes());
        Ok(Response::new(frame.rgba))
    })
    .await
}

#[tauri::command]
async fn search_pdf(app: AppHandle, query: String) -> Result<Vec<SearchHit>, String> {
    blocking(app, move |app| app.with(|s| s.search(&query))).await
}

/// Saves the edited document; the core refuses to overwrite the opened file.
#[tauri::command]
async fn save_pdf(app: AppHandle, output_path: String, mode: SaveMode) -> Result<SaveReport, String> {
    blocking(app, move |app| app.with(|s| s.save(&output_path, mode))).await
}

#[tauri::command]
async fn pick_pdf_file(app: AppHandle) -> Result<Option<String>, String> {
    blocking(app, |_| pick_pdf_file_blocking()).await
}

/// Native "Open PDF" dialog, without pulling in a network-capable crate.
#[cfg(windows)]
#[allow(unsafe_code, reason = "Win32 GetOpenFileNameW has no safe wrapper in windows-sys")]
fn pick_pdf_file_blocking() -> Result<Option<String>, String> {
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, GetOpenFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_PATHMUSTEXIST,
        OPENFILENAMEW,
    };
    let mut path = vec![0u16; 32768];
    let filter: Vec<u16> = "PDF files (*.pdf)\0*.pdf\0\0".encode_utf16().collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: u32::try_from(size_of::<OPENFILENAMEW>()).map_err(|e| e.to_string())?,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: u32::try_from(path.len()).map_err(|e| e.to_string())?,
        lpstrFilter: filter.as_ptr(),
        Flags: OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };
    // SAFETY: both buffers outlive the synchronous dialog call.
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        // SAFETY: queried on the same thread right after the failure.
        return match unsafe { CommDlgExtendedError() } {
            0 => Ok(None),
            code => Err(format!("Open PDF dialog failed ({code:#x})")),
        };
    }
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    String::from_utf16(path.get(..end).unwrap_or_default()).map(Some).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn pick_pdf_file_blocking() -> Result<Option<String>, String> {
    Err("The browse dialog is only available on Windows; type a local PDF path instead.".to_owned())
}

fn main() -> Result<(), tauri::Error> {
    tauri::Builder::default()
        .manage(App::default())
        .invoke_handler(tauri::generate_handler![open_pdf, page, render_page, search_pdf, save_pdf, pick_pdf_file])
        .run(tauri::generate_context!())
}
