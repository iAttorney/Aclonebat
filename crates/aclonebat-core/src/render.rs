//! Local page rasterization with PDFium.

use std::sync::{Arc, OnceLock};

use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};
use pdfium_render::prelude::{PdfDocument, PdfPageIndex, PdfRenderConfig, Pdfium};

use crate::Error;

const MIN_DPI: f32 = 18.0;
const MAX_DPI: f32 = 1200.0;
/// Upper bound on the pixels of one full-page raster.
const MAX_PIXELS: f32 = 8_000_000.0;
/// Pixels rendered between cancellation checks of a speculative render.
const BAND_PIXELS: u32 = 512_000;

/// What to rasterize: a 1-based page at `dpi`, optionally only the pixel
/// `region` `[x, y, w, h]` of the full-page frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    pub page: u32,
    pub dpi: f32,
    pub region: Option<[u32; 4]>,
}

/// Packed RGBA8 pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The binding loads a shared library once per process; it is leaked so
/// documents can borrow it for `'static`. A failed bind is cached too.
static PDFIUM: OnceLock<Result<&'static Pdfium, String>> = OnceLock::new();

fn pdfium() -> Result<&'static Pdfium, Error> {
    let bound = PDFIUM.get_or_init(|| {
        let at = |dir: &std::path::Path| Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path(dir));
        // `ACLONEBAT_PDFIUM_LIB` (directory or file), the executable's
        // directory, the working directory, then the system library path.
        let custom = std::env::var_os("ACLONEBAT_PDFIUM_LIB").map(std::path::PathBuf::from);
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        let bindings = match custom {
            Some(path) => at(&path).or_else(|_| Pdfium::bind_to_library(&path)),
            None => exe_dir
                .as_deref()
                .map_or_else(|| at(std::path::Path::new("./")), at)
                .or_else(|_| at(std::path::Path::new("./")))
                .or_else(|_| Pdfium::bind_to_system_library()),
        };
        bindings.map(|b| &*Box::leak(Box::new(Pdfium::new(b)))).map_err(|e| e.to_string())
    });
    bound.clone().map_err(Error::PdfiumUnavailable)
}

/// Renders pages of one document at a time, keeping it loaded while the
/// caller passes the same bytes.
pub struct Renderer {
    pdfium: &'static Pdfium,
    loaded: Option<(Arc<Vec<u8>>, PdfDocument<'static>)>,
}

impl std::fmt::Debug for Renderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Renderer").field("loaded", &self.loaded.is_some()).finish()
    }
}

impl Renderer {
    pub fn new() -> Result<Self, Error> {
        Ok(Self { pdfium: pdfium()?, loaded: None })
    }

    /// Renders `view` of `pdf`. A `cancel` check makes the render speculative:
    /// it runs in bands and does not replace the loaded document.
    pub fn render(
        &mut self,
        pdf: &Arc<Vec<u8>>,
        view: View,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Frame, Error> {
        if let Some((bytes, doc)) = &self.loaded
            && Arc::ptr_eq(bytes, pdf)
        {
            return render_page(doc, view, cancel);
        }
        let doc = self.pdfium.load_pdf_from_byte_vec(pdf.to_vec(), None)?;
        let frame = render_page(&doc, view, cancel);
        if cancel.is_none() {
            self.loaded = Some((Arc::clone(pdf), doc));
        }
        frame
    }
}

fn render_page(doc: &PdfDocument, view: View, cancel: Option<&dyn Fn() -> bool>) -> Result<Frame, Error> {
    let View { page, dpi, region } = view;
    let count = u32::from(doc.pages().len());
    let out_of_range = Error::PageOutOfRange { page, count };
    let index = page.checked_sub(1).and_then(|i| PdfPageIndex::try_from(i).ok()).ok_or(out_of_range)?;
    let page = doc.pages().get(index).map_err(|_| Error::PageOutOfRange { page: index.into(), count })?;
    let (pw, ph) = (page.width().value, page.height().value);
    if !(pw.is_finite() && ph.is_finite() && pw > 0.0 && ph > 0.0) {
        return Err(Error::InvalidRegion);
    }
    let dpi = if dpi.is_finite() { dpi.clamp(MIN_DPI, MAX_DPI).round() } else { 72.0 };
    let scale = (dpi / 72.0).min((MAX_PIXELS / (pw * ph)).sqrt());
    let (width, height) = ((pw * scale).floor().max(1.0) as u32, (ph * scale).floor().max(1.0) as u32);
    // Form fields need PDFium's normal full-page path.
    let forms = doc.form().is_some();
    let [x, y, w, h] = if forms { [0, 0, width, height] } else { region.unwrap_or([0, 0, width, height]) };
    if x >= width || y >= height || w == 0 || h == 0 || w > width - x || h > height - y {
        return Err(Error::InvalidRegion);
    }
    let band = if cancel.is_some() && !forms { (BAND_PIXELS / w).clamp(1, h) } else { h };
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for top in (0..h).step_by(band as usize) {
        if cancel.is_some_and(|cancelled| cancelled()) {
            return Err(Error::Cancelled);
        }
        let rows = band.min(h - top);
        let mut config = PdfRenderConfig::new().set_reverse_byte_order(true).set_fixed_size(w as i32, rows as i32);
        if !forms {
            // Offsets are rendered pixels, after CropBox and rotation.
            let (sx, sy) = (width as f32 / pw, height as f32 / ph);
            config = config.transform(sx, 0.0, 0.0, sy, -(x as f32), -((y + top) as f32))?;
        }
        rgba.extend_from_slice(&page.render_with_config(&config)?.as_rgba_bytes());
    }
    Ok(Frame { width: w, height: h, rgba })
}

/// PNG tuned for speed: fast deflate, no filtering.
pub fn encode_png(frame: &Frame) -> Result<Vec<u8>, Error> {
    let mut png = Vec::with_capacity(frame.rgba.len() / 4);
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter).write_image(
        &frame.rgba,
        frame.width,
        frame.height,
        ExtendedColorType::Rgba8,
    )?;
    Ok(png)
}
