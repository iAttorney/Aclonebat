//! Aclonebat engine: one local core shared by the desktop app, the CLI and
//! the stdio MCP server.
//!
//! Pipeline: [`pdf`] loads and saves bytes (lopdf), [`content`] interprets a
//! page's content stream into positioned elements, [`dissect`] groups them
//! into a Semantic DOM, [`rewrite`] turns DOM edits and redactions into a new
//! content stream, [`render`] rasterizes with PDFium, and [`session`] ties it
//! together transactionally.

mod content;
mod dissect;
mod font;
mod pdf;
mod render;
mod rewrite;
mod session;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use dissect::{Content, DomNode, PageDom, Text};
pub use pdf::{DocumentInfo, SaveMode};
pub use render::{Frame, Renderer, View, encode_png};
pub use rewrite::RedactionReport;
pub use session::{EditOp, EditReport, LoadedPage, PendingPage, SaveReport, ScanAnalysis, SearchHit, Session};

#[derive(Debug, Error)]
pub enum Error {
    #[error("PDF error: {0}")]
    Pdf(#[from] lopdf::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("PDFium error: {0}")]
    Pdfium(#[from] pdfium_render::prelude::PdfiumError),
    #[error("PNG encoding error: {0}")]
    Png(#[from] image::ImageError),
    #[error("PDFium library not found (set ACLONEBAT_PDFIUM_LIB or place it next to the binary): {0}")]
    PdfiumUnavailable(String),
    #[error("page {page} out of range (document has {count} pages)")]
    PageOutOfRange { page: u32, count: u32 },
    #[error("node not found: {0}")]
    NodeNotFound(String),
    #[error("node {0} is read-only (drawn inside a Form XObject)")]
    ReadOnly(String),
    #[error("node {0} has no text to replace")]
    NotText(String),
    #[error("font {font} cannot encode character {ch:?}")]
    Unencodable { font: String, ch: char },
    #[error("nothing to undo on page {0}")]
    NothingToUndo(u32),
    #[error("page {0} has pending edits; undo them before redacting")]
    PendingEdits(u32),
    #[error("refusing to overwrite the original PDF ({0}); choose a different output path")]
    WouldOverwriteOriginal(PathBuf),
    #[error("prefetch cancelled")]
    Cancelled,
    #[error("invalid render region")]
    InvalidRegion,
}

/// Axis-aligned box in PDF user space (origin bottom-left), `x0 <= x1`, `y0 <= y1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl Rect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0: x0.min(x1), y0: y0.min(y1), x1: x0.max(x1), y1: y0.max(y1) }
    }

    pub fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub fn width(self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(self) -> f32 {
        self.y1 - self.y0
    }

    pub fn area(self) -> f32 {
        self.width().max(0.0) * self.height().max(0.0)
    }

    pub fn intersects(self, other: Self) -> bool {
        self.x0 <= other.x1 && other.x0 <= self.x1 && self.y0 <= other.y1 && other.y0 <= self.y1
    }

    /// True when `inner` lies within `self` grown by `margin`.
    pub fn contains(self, inner: Self, margin: f32) -> bool {
        inner.x0 >= self.x0 - margin
            && inner.x1 <= self.x1 + margin
            && inner.y0 >= self.y0 - margin
            && inner.y1 <= self.y1 + margin
    }

    pub fn overlap_area(self, other: Self) -> f32 {
        let width = (self.x1.min(other.x1) - self.x0.max(other.x0)).max(0.0);
        let height = (self.y1.min(other.y1) - self.y0.max(other.y0)).max(0.0);
        width * height
    }

    pub fn center(self) -> (f32, f32) {
        ((self.x0 + self.x1) / 2.0, (self.y0 + self.y1) / 2.0)
    }

    pub fn translate(self, dx: f32, dy: f32) -> Self {
        Self::new(self.x0 + dx, self.y0 + dy, self.x1 + dx, self.y1 + dy)
    }

    /// Clamps into `bounds` (never panics, even on NaN input).
    pub fn clamp(self, bounds: Self) -> Self {
        let x = |v: f32| v.max(bounds.x0).min(bounds.x1);
        let y = |v: f32| v.max(bounds.y0).min(bounds.y1);
        Self::new(x(self.x0), y(self.y0), x(self.x1), y(self.y1))
    }

    /// Smallest box containing every point.
    pub(crate) fn around(points: &[(f32, f32)]) -> Self {
        points.iter().map(|&(x, y)| Self::new(x, y, x, y)).reduce(Self::union).unwrap_or_default()
    }
}
