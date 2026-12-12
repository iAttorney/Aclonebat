use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use aclonebat_pde::Rect;
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ExtendedColorType, ImageEncoder};
use pdfium_render::prelude::*;
use thiserror::Error;

/// Smallest DPI a render request is clamped to.
pub const MIN_DPI: f32 = 18.0;
/// Largest DPI a render request is clamped to.
pub const MAX_DPI: f32 = 1200.0;
/// Upper bound on the number of pixels of one full-page raster (~40 MP).
pub const MAX_OUTPUT_PIXELS: f32 = 40_000_000.0;
const MAX_INTERACTIVE_PIXELS: f32 = 8_000_000.0;
/// Number of rendered PNGs kept by [`RenderCache`].
pub const RENDER_CACHE_CAPACITY: usize = 12;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("prefetch cancelled")]
    Cancelled,
    #[error("invalid display region")]
    InvalidRegion,
    #[error("no preview document loaded")]
    NoDocument,
    #[error(
        "PDFium local library not found (set ACLONEBAT_PDFIUM_LIB or place pdfium.dll next to the binary): {0}"
    )]
    LibraryUnavailable(String),
    #[error("PDFium error: {0}")]
    Pdfium(#[from] PdfiumError),
    #[error("PNG encoding error: {0}")]
    ImageEncode(#[from] image::ImageError),
    #[error("page {0} out of range")]
    PageOutOfRange(u32),
}

/// Clamps a requested DPI to `[MIN_DPI, MAX_DPI]` and rounds it to a whole
/// number so equivalent zoom levels share one cache entry. Non-finite input
/// falls back to 72 DPI.
pub fn normalize_dpi(dpi: f32) -> f32 {
    if !dpi.is_finite() {
        return 72.0;
    }
    dpi.clamp(MIN_DPI, MAX_DPI).round()
}

/// Where the PDF bytes for a render come from.
#[derive(Debug, Clone)]
pub enum RenderSource {
    /// The unmodified file on disk.
    File(PathBuf),
    /// An in-memory serialization of the current (edited) document.
    Bytes(Arc<Vec<u8>>),
}

/// Identifies one rendered PNG: page, normalized DPI, document revision and
/// optional crop rectangle (rounded to 1/100 pt).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RenderKey {
    pub page_number: u32,
    pub dpi: u32,
    pub revision: u64,
    pub crop: Option<[i64; 4]>,
}

impl RenderKey {
    pub fn new(page_number: u32, dpi: f32, revision: u64, crop: Option<Rect>) -> Self {
        let q = |v: f32| (v * 100.0).round() as i64;
        Self {
            page_number,
            dpi: normalize_dpi(dpi) as u32,
            revision,
            crop: crop.map(|r| [q(r.x0), q(r.y0), q(r.x1), q(r.y1)]),
        }
    }
}

/// Small LRU cache of rendered PNGs. Inserting an entry for a newer revision
/// evicts every entry of older revisions, since they can never be hit again.
#[derive(Debug)]
pub struct RenderCache {
    capacity: usize,
    /// Most recently used entry last.
    entries: VecDeque<(RenderKey, Arc<Vec<u8>>)>,
}

impl Default for RenderCache {
    fn default() -> Self {
        Self::with_capacity(RENDER_CACHE_CAPACITY)
    }
}

impl RenderCache {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: VecDeque::new(),
        }
    }

    pub fn get(&mut self, key: &RenderKey) -> Option<Arc<Vec<u8>>> {
        let pos = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(pos)?;
        let png = Arc::clone(&entry.1);
        self.entries.push_back(entry);
        Some(png)
    }

    pub fn insert(&mut self, key: RenderKey, png: Arc<Vec<u8>>) {
        self.entries
            .retain(|(k, _)| k != &key && k.revision >= key.revision);
        while self.entries.len() >= self.capacity {
            self.entries.pop_front();
        }
        self.entries.push_back((key, png));
    }

    /// A page-local transaction leaves other pages' pixels unchanged.
    pub fn advance_revision(&mut self, changed_page: u32, revision: u64) {
        self.entries.retain_mut(|(key, _)| {
            if key.page_number == changed_page {
                return false;
            }
            key.revision = revision;
            true
        });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Process-wide PDFium binding. Binding loads the shared library, so it is
/// done once and the handle is leaked to give documents a `'static` lifetime.
/// A failed bind is cached too, so a missing library is reported on every call
/// without retrying the load.
static PDFIUM: OnceLock<Result<&'static Pdfium, String>> = OnceLock::new();

fn shared_pdfium() -> Result<&'static Pdfium, RenderError> {
    let cached = PDFIUM.get_or_init(|| {
        let bindings = bind_pdfium().map_err(|error| error.to_string())?;
        Ok(&*Box::leak(Box::new(Pdfium::new(bindings))))
    });
    match cached {
        Ok(pdfium) => Ok(pdfium),
        Err(message) => Err(RenderError::LibraryUnavailable(message.clone())),
    }
}

/// Lookup order:
/// 1. `ACLONEBAT_PDFIUM_LIB` environment variable (directory or library path)
/// 2. Current executable directory (`./pdfium.dll` / `./libpdfium.so` / `./libpdfium.dylib`)
/// 3. Working directory, then the system library search path
fn bind_pdfium() -> Result<Box<dyn PdfiumLibraryBindings>, RenderError> {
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
            .unwrap_or_else(|| {
                Err(PdfiumError::PdfiumLibraryInternalError(
                    PdfiumInternalError::Unknown,
                ))
            })
            .or_else(|_| {
                Pdfium::bind_to_library(Pdfium::pdfium_platform_library_name_at_path("./"))
            })
            .or_else(|_| Pdfium::bind_to_system_library())
    };
    bindings.map_err(|e| RenderError::LibraryUnavailable(e.to_string()))
}

/// Local-only PDF renderer backed by a process-wide PDFium binding.
///
/// Keeps the most recently loaded PDFium document (tagged with the caller's
/// document revision) so consecutive renders of the same revision skip
/// re-parsing.
pub struct PdfRenderer {
    pdfium: &'static Pdfium,
    loaded: Option<(u64, PdfDocument<'static>)>,
}

impl PdfRenderer {
    /// Binds to the local PDFium shared library (only the first call in a
    /// process actually loads it).
    pub fn new() -> Result<Self, RenderError> {
        Ok(Self {
            pdfium: shared_pdfium()?,
            loaded: None,
        })
    }

    /// Renders a 1-based page number to PNG bytes.
    ///
    /// `revision` identifies the document state `source` holds; the loaded
    /// PDFium document is reused while the revision is unchanged. DPI is
    /// normalized with [`normalize_dpi`] and further reduced so a full page
    /// never exceeds [`MAX_OUTPUT_PIXELS`]. If `crop_pdf_rect` is provided
    /// (PDF user space, bottom-left origin) the image is cropped to it.
    pub fn render_page_png(
        &mut self,
        revision: u64,
        source: &RenderSource,
        page_number: u32,
        dpi: f32,
        crop_pdf_rect: Option<Rect>,
    ) -> Result<Vec<u8>, RenderError> {
        let doc = self.document(revision, source)?;
        let image = Self::raster(doc, page_number, dpi, crop_pdf_rect)?;
        encode_png_fast(&image)
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self, RenderError> {
        let pdfium = shared_pdfium()?;
        let doc = pdfium.load_pdf_from_byte_vec(bytes, None)?;
        Ok(Self {
            pdfium,
            loaded: Some((0, doc)),
        })
    }

    /// Desktop frame: packed RGBA8 followed by the width as a little-endian
    /// u32. A trailer lets the webview borrow the pixels without a copy.
    pub fn render_frame(
        &self,
        page_number: u32,
        dpi: f32,
        region: Option<[u32; 4]>,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<u8>, RenderError> {
        let (_, doc) = self.loaded.as_ref().ok_or(RenderError::NoDocument)?;
        let idx = page_number
            .checked_sub(1)
            .and_then(|i| PdfPageIndex::try_from(i).ok())
            .ok_or(RenderError::PageOutOfRange(page_number))?;
        let page = doc
            .pages()
            .get(idx)
            .map_err(|_| RenderError::PageOutOfRange(page_number))?;
        let (pw, ph) = (page.width().value, page.height().value);
        if !(pw.is_finite() && ph.is_finite() && pw > 0.0 && ph > 0.0) {
            return Err(RenderError::InvalidRegion);
        }
        let scale = (normalize_dpi(dpi) / 72.0).min((MAX_INTERACTIVE_PIXELS / (pw * ph)).sqrt());
        let width = (pw * scale).floor().max(1.0) as u32;
        let height = (ph * scale).floor().max(1.0) as u32;
        if width as u64 * height as u64 > MAX_INTERACTIVE_PIXELS as u64 {
            return Err(RenderError::InvalidRegion);
        }
        // Form data requires the normal full-page rendering path.
        let forms = doc.form().is_some();
        let full = [0, 0, width, height];
        let [x, y, w, h] = if forms { full } else { region.unwrap_or(full) };
        if x >= width || y >= height || w == 0 || h == 0 || w > width - x || h > height - y {
            return Err(RenderError::InvalidRegion);
        }

        // PDFium calls are synchronous. Bound speculative work between
        // cancellation checks to roughly half a megapixel.
        let rows = if cancelled.is_some() && !forms {
            (512_000 / w).clamp(1, h)
        } else {
            h
        };
        let mut bytes = Vec::with_capacity((w * h * 4) as usize + 4);
        for offset in (0..h).step_by(rows as usize) {
            if cancelled.is_some_and(|check| check()) {
                return Err(RenderError::Cancelled);
            }
            let band = rows.min(h - offset);
            let mut config = PdfRenderConfig::new()
                .set_reverse_byte_order(true)
                .set_fixed_size(w as i32, band as i32);
            if !forms {
                // The offset is in rendered pixels, after CropBox and rotation.
                config = config.transform(
                    width as f32 / pw, 0.0, 0.0, height as f32 / ph,
                    -(x as f32), -((y + offset) as f32),
                )?;
            }
            let bitmap = page.render_with_config(&config)?;
            bytes.extend_from_slice(&bitmap.as_rgba_bytes());
        }
        bytes.extend_from_slice(&w.to_le_bytes());
        Ok(bytes)
    }

    fn raster(
        doc: &PdfDocument<'_>,
        page_number: u32,
        dpi: f32,
        crop_pdf_rect: Option<Rect>,
    ) -> Result<image::RgbaImage, RenderError> {
        let idx = page_number
            .checked_sub(1)
            .and_then(|i| PdfPageIndex::try_from(i).ok())
            .ok_or(RenderError::PageOutOfRange(page_number))?;
        let page = doc
            .pages()
            .get(idx)
            .map_err(|_| RenderError::PageOutOfRange(page_number))?;

        let (page_w, page_h) = (page.width().value, page.height().value);
        let scale = output_scale(page_w, page_h, dpi);
        let width_px = (page_w * scale).round().max(1.0) as i32;
        let height_px = (page_h * scale).round().max(1.0) as i32;
        let config = PdfRenderConfig::new()
            .set_target_width(width_px)
            .set_maximum_height(height_px);
        let mut img = page.render_with_config(&config)?.as_image();

        if let Some(rect) = crop_pdf_rect {
            // Rendered pixels start at the visible box's top-left corner,
            // which need not be the user-space origin.
            let view = page
                .boundaries()
                .crop()
                .or_else(|_| page.boundaries().media())
                .map(|b| b.bounds)
                .ok();
            let (origin_x, top_y) = view.map_or((0.0, page_h), |v| (v.left().value, v.top().value));
            let (x, y, w, h) = crop_pixels(rect, origin_x, top_y, scale, img.width(), img.height());
            img = img.crop_imm(x, y, w, h);
        }

        Ok(img.into_rgba8())
    }

    fn document(&mut self, revision: u64, source: &RenderSource) -> Result<&PdfDocument<'static>, RenderError> {
        let doc = match self.loaded.take() {
            Some((rev, doc)) if rev == revision => doc,
            // Drop the stale document before loading its replacement.
            _ => match source {
                RenderSource::File(path) => self.pdfium.load_pdf_from_file(path.as_path(), None)?,
                RenderSource::Bytes(bytes) => self
                    .pdfium
                    .load_pdf_from_byte_vec(bytes.as_ref().clone(), None)?,
            },
        };
        Ok(&self.loaded.insert((revision, doc)).1)
    }
}

/// Points-to-pixels scale for a page, honouring the DPI bounds and the pixel cap.
fn output_scale(page_w_pt: f32, page_h_pt: f32, dpi: f32) -> f32 {
    let scale = normalize_dpi(dpi) / 72.0;
    let pixels = page_w_pt * scale * page_h_pt * scale;
    if pixels > MAX_OUTPUT_PIXELS && pixels.is_finite() {
        scale * (MAX_OUTPUT_PIXELS / pixels).sqrt()
    } else {
        scale
    }
}

/// Maps a PDF user-space rectangle to a clamped pixel rectangle `(x, y, w, h)`
/// of an image whose top-left pixel corresponds to `(origin_x, top_y)`.
fn crop_pixels(rect: Rect, origin_x: f32, top_y: f32, scale: f32, img_w: u32, img_h: u32) -> (u32, u32, u32, u32) {
    let px_x0 = (((rect.x0 - origin_x) * scale).floor().max(0.0) as u32).min(img_w.saturating_sub(1));
    let px_y0 = (((top_y - rect.y1) * scale).floor().max(0.0) as u32).min(img_h.saturating_sub(1));
    let px_w = ((rect.x1 - rect.x0) * scale).ceil().max(1.0) as u32;
    let px_h = ((rect.y1 - rect.y0) * scale).ceil().max(1.0) as u32;
    let w = px_w.min(img_w.saturating_sub(px_x0)).max(1);
    let h = px_h.min(img_h.saturating_sub(px_y0)).max(1);
    (px_x0, px_y0, w, h)
}

/// PNG encoding tuned for interactive viewing: fast deflate, no filtering.
pub fn encode_png_fast(img: &image::RgbaImage) -> Result<Vec<u8>, RenderError> {
    let mut png = Vec::with_capacity(img.as_raw().len() / 4);
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::NoFilter).write_image(
        img.as_raw(),
        img.width(),
        img.height(),
        ExtendedColorType::Rgba8,
    )?;
    Ok(png)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(tag: u8) -> Arc<Vec<u8>> {
        Arc::new(vec![tag])
    }

    #[test]
    fn dpi_is_clamped_and_rounded() {
        assert_eq!(normalize_dpi(1.0), MIN_DPI);
        assert_eq!(normalize_dpi(1e9), MAX_DPI);
        assert_eq!(normalize_dpi(150.4), 150.0);
        assert_eq!(normalize_dpi(f32::NAN), 72.0);
        assert_eq!(RenderKey::new(1, 150.2, 0, None), RenderKey::new(1, 149.8, 0, None));
    }

    #[test]
    fn output_scale_caps_pixel_count() {
        let scale = output_scale(612.0, 792.0, MAX_DPI);
        let pixels = 612.0 * scale * 792.0 * scale;
        assert!(pixels <= MAX_OUTPUT_PIXELS * 1.001);
        assert_eq!(output_scale(612.0, 792.0, 72.0), 1.0);
    }

    #[test]
    fn crop_honours_non_zero_origin() {
        // Visible box [100,200]-[712,992]; crop its top-left 10x10 pt at 1x.
        let rect = Rect::new(100.0, 982.0, 110.0, 992.0);
        assert_eq!(crop_pixels(rect, 100.0, 992.0, 1.0, 612, 792), (0, 0, 10, 10));
    }

    #[test]
    fn cache_hits_by_key_and_invalidates_on_revision_change() {
        let mut cache = RenderCache::with_capacity(4);
        let k0 = RenderKey::new(1, 150.0, 0, None);
        cache.insert(k0, png(0));
        assert_eq!(cache.get(&k0).as_deref(), Some(&vec![0]));

        let k1 = RenderKey::new(1, 150.0, 1, None);
        assert!(cache.get(&k1).is_none(), "new revision must miss");
        cache.insert(k1, png(1));
        assert!(cache.get(&k0).is_none(), "old revision evicted");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let mut cache = RenderCache::with_capacity(2);
        let a = RenderKey::new(1, 72.0, 0, None);
        let b = RenderKey::new(2, 72.0, 0, None);
        let c = RenderKey::new(3, 72.0, 0, None);
        cache.insert(a, png(1));
        cache.insert(b, png(2));
        cache.get(&a);
        cache.insert(c, png(3));
        assert!(cache.get(&a).is_some());
        assert!(cache.get(&b).is_none());
        assert!(cache.get(&c).is_some());
    }

    #[test]
    fn fast_png_encoding_round_trips() {
        let img = image::RgbaImage::from_pixel(3, 2, image::Rgba([1, 2, 3, 255]));
        let png = encode_png_fast(&img).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().into_rgba8();
        assert_eq!(decoded, img);
    }
}
