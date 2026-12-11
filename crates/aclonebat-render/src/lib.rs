use std::io::Cursor;
use std::path::Path;

use aclonebat_pde::Rect;
use image::ImageFormat;
use pdfium_render::prelude::*;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("PDFium local library not found (set ACLONEBAT_PDFIUM_LIB or place pdfium.dll next to the binary): {0}")]
    LibraryUnavailable(String),
    #[error("PDFium error: {0}")]
    Pdfium(#[from] PdfiumError),
    #[error("PNG encoding error: {0}")]
    ImageEncode(#[from] image::ImageError),
    #[error("page {0} out of range")]
    PageOutOfRange(u32),
}

/// Local-only PDF renderer backed by PDFium (`pdfium-render`).
pub struct PdfRenderer {
    pdfium: Pdfium,
}

impl PdfRenderer {
    /// Binds to a local PDFium shared library.
    ///
    /// Lookup order:
    /// 1. `ACLONEBAT_PDFIUM_LIB` environment variable (directory or library path)
    /// 2. Current executable directory (`./pdfium.dll` / `./libpdfium.so` / `./libpdfium.dylib`)
    /// 3. System library search path
    pub fn new() -> Result<Self, RenderError> {
        let bindings = if let Ok(custom) = std::env::var("ACLONEBAT_PDFIUM_LIB") {
            Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(&custom))
                .or_else(|_| Pdfium::bind_to_library(&custom))
        } else {
            let exe_dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()));
            exe_dir
                .as_deref()
                .map(|dir| Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dir)))
                .unwrap_or_else(|| Err(PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::Unknown)))
                .or_else(|_| Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./")))
                .or_else(|_| Pdfium::bind_to_system_library())
        }
        .map_err(|e| RenderError::LibraryUnavailable(e.to_string()))?;

        Ok(Self {
            pdfium: Pdfium::new(bindings),
        })
    }

    /// Renders a 1-based page number to PNG bytes at the requested DPI.
    /// If `crop_pdf_rect` is provided (PDF user-space points, bottom-left origin),
    /// crops the rendered image to that region for targeted visual verification.
    pub fn render_page_png(
        &self,
        pdf_path: impl AsRef<Path>,
        page_number: u32,
        dpi: f32,
        crop_pdf_rect: Option<Rect>,
    ) -> Result<Vec<u8>, RenderError> {
        let doc = self.pdfium.load_pdf_from_file(pdf_path.as_ref(), None)?;
        let idx = page_number
            .checked_sub(1)
            .ok_or(RenderError::PageOutOfRange(page_number))?;
        let page = doc
            .pages()
            .get(idx as u16)
            .map_err(|_| RenderError::PageOutOfRange(page_number))?;

        let scale = (dpi / 72.0).max(0.25);
        let width_px = (page.width().value * scale).round().max(1.0) as i32;
        let height_px = (page.height().value * scale).round().max(1.0) as i32;

        let config = PdfRenderConfig::new()
            .set_target_width(width_px)
            .set_maximum_height(height_px);

        let bitmap = page.render_with_config(&config)?;
        let mut img = bitmap.as_image();

        if let Some(rect) = crop_pdf_rect {
            let page_h = page.height().value;
            let px_x0 = (rect.x0 * scale).floor().max(0.0) as u32;
            let px_y0 = ((page_h - rect.y1) * scale).floor().max(0.0) as u32;
            let px_w = ((rect.x1 - rect.x0) * scale).ceil().max(1.0) as u32;
            let px_h = ((rect.y1 - rect.y0) * scale).ceil().max(1.0) as u32;

            let clamped_w = px_w.min(img.width().saturating_sub(px_x0)).max(1);
            let clamped_h = px_h.min(img.height().saturating_sub(px_y0)).max(1);
            img = img.crop_imm(px_x0, px_y0, clamped_w, clamped_h);
        }

        let mut png_bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)?;
        Ok(png_bytes)
    }
}
