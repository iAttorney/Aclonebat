//! Content-stream interpreter: tracks the graphics/text state and emits PDE
//! elements (text runs, painted paths, images) in user space, recursing into
//! Form XObjects. At page level it also records a per-operator trace used by
//! the write-back code in [`crate::move_ops`].

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::font::{ESTIMATED_ADVANCE, FontInfo};
use crate::{
    IDENTITY, ImagePlacement, PathElement, PdeElement, Rect, TextRun, mul_matrix, obj_as_f32,
    operands_as_matrix, transform_point, translation,
};

/// Maximum Form XObject nesting depth.
const MAX_FORM_DEPTH: usize = 12;

/// Kerning (in thousandths of an em) below which a `TJ` gap reads as a space.
const TJ_SPACE_THRESHOLD: f32 = -180.0;

/// Page-level state captured for one text-showing operator.
#[derive(Debug, Clone)]
pub(crate) struct TextOpTrace {
    pub(crate) font: Rc<FontInfo>,
    pub(crate) font_size: f32,
    pub(crate) h_scale: f32,
    pub(crate) ctm: [f32; 6],
    /// Line matrix when the glyphs are shown (after the `'`/`"` line advance).
    pub(crate) line_matrix: [f32; 6],
    /// Text matrix when the first glyph is shown.
    pub(crate) show_tm: [f32; 6],
    /// Horizontal text-space offset of the text matrix from the line matrix
    /// after the operator.
    pub(crate) line_x_after: f32,
    /// Baseline coordinate (origin projected on the text's normal).
    pub(crate) baseline: f32,
    /// Effective (user-space) font size.
    pub(crate) effective_size: f32,
}

/// Per-operator data for the page-level content stream.
#[derive(Debug, Default)]
pub(crate) struct PageTrace {
    /// CTM in effect before each page-level operator.
    pub(crate) ctm: Vec<[f32; 6]>,
    pub(crate) text_ops: BTreeMap<usize, TextOpTrace>,
    /// Painted path: paint-op index -> first construction-op index.
    pub(crate) path_ranges: BTreeMap<usize, usize>,
}

#[derive(Debug, Clone)]
struct GState {
    ctm: [f32; 6],
    text_matrix: [f32; 6],
    line_matrix: [f32; 6],
    /// Horizontal advance accumulated since the last positioning operator.
    line_x: f32,
    font: Option<Rc<FontInfo>>,
    font_name: String,
    font_size: f32,
    leading: f32,
    char_spacing: f32,
    word_spacing: f32,
    h_scale: f32,
    rise: f32,
}

impl GState {
    fn new(ctm: [f32; 6]) -> Self {
        Self {
            ctm,
            text_matrix: IDENTITY,
            line_matrix: IDENTITY,
            line_x: 0.0,
            font: None,
            font_name: String::new(),
            font_size: 12.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            rise: 0.0,
        }
    }

    fn set_line(&mut self, m: [f32; 6]) {
        self.line_matrix = m;
        self.text_matrix = m;
        self.line_x = 0.0;
    }

    fn next_line(&mut self) {
        self.set_line(mul_matrix(translation(0.0, -self.leading), self.line_matrix));
    }

    fn font(&self) -> Rc<FontInfo> {
        self.font
            .clone()
            .unwrap_or_else(|| Rc::new(FontInfo::unknown(&self.font_name)))
    }
}

#[derive(Debug, Default)]
struct PathBuilder {
    first_op: Option<usize>,
    segments: Vec<[f32; 4]>,
    bbox: Option<Rect>,
    current: (f32, f32),
    start: (f32, f32),
}

impl PathBuilder {
    fn touch(&mut self, op_index: usize, p: (f32, f32)) {
        self.first_op.get_or_insert(op_index);
        let point = Rect::new(p.0, p.1, p.0, p.1);
        self.bbox = Some(self.bbox.map_or(point, |b| b.union(point)));
    }

    fn move_to(&mut self, op_index: usize, p: (f32, f32)) {
        self.touch(op_index, p);
        self.current = p;
        self.start = p;
    }

    fn line_to(&mut self, op_index: usize, p: (f32, f32)) {
        self.touch(op_index, p);
        self.segments
            .push([self.current.0, self.current.1, p.0, p.1]);
        self.current = p;
    }

    fn close(&mut self) {
        if self.first_op.is_some() && self.current != self.start {
            self.segments.push([
                self.current.0,
                self.current.1,
                self.start.0,
                self.start.1,
            ]);
        }
        self.current = self.start;
    }
}

pub(crate) struct Interpreter<'a> {
    doc: &'a Document,
    elements: Vec<PdeElement>,
    trace: PageTrace,
    font_cache: HashMap<ObjectId, Rc<FontInfo>>,
    form_stack: Vec<ObjectId>,
}

impl<'a> Interpreter<'a> {
    pub(crate) fn new(doc: &'a Document) -> Self {
        Self {
            doc,
            elements: Vec::new(),
            trace: PageTrace::default(),
            font_cache: HashMap::new(),
            form_stack: Vec::new(),
        }
    }

    /// Interprets the page-level content stream.
    pub(crate) fn run_page(&mut self, ops: &[Operation], resources: Option<&'a Dictionary>) {
        self.trace.ctm = Vec::with_capacity(ops.len());
        self.run(ops, resources, GState::new(IDENTITY), None, 0);
    }

    pub(crate) fn finish(self) -> (Vec<PdeElement>, PageTrace) {
        (self.elements, self.trace)
    }

    fn deref(&self, obj: &'a Object) -> &'a Object {
        self.doc.dereference(obj).map(|(_, o)| o).unwrap_or(obj)
    }

    fn resource_entry(
        &self,
        resources: Option<&'a Dictionary>,
        category: &[u8],
        name: &[u8],
    ) -> Option<&'a Object> {
        let dict = self.deref(resources?.get(category).ok()?).as_dict().ok()?;
        dict.get(name).ok()
    }

    fn lookup_font(&mut self, resources: Option<&'a Dictionary>, name: &[u8]) -> Option<Rc<FontInfo>> {
        let entry = self.resource_entry(resources, b"Font", name)?;
        let name_str = String::from_utf8_lossy(name).into_owned();
        if let Object::Reference(id) = entry {
            if let Some(font) = self.font_cache.get(id) {
                return Some(font.clone());
            }
            let dict = self.doc.get_dictionary(*id).ok()?;
            let font = Rc::new(FontInfo::load(self.doc, &name_str, dict));
            self.font_cache.insert(*id, font.clone());
            return Some(font);
        }
        let dict = entry.as_dict().ok()?;
        Some(Rc::new(FontInfo::load(self.doc, &name_str, dict)))
    }

    fn run(
        &mut self,
        ops: &[Operation],
        resources: Option<&'a Dictionary>,
        initial: GState,
        form_do: Option<usize>,
        depth: usize,
    ) {
        let mut gs = initial;
        let mut stack: Vec<GState> = Vec::new();
        let mut path = PathBuilder::default();

        for (local_index, op) in ops.iter().enumerate() {
            let op_index = form_do.unwrap_or(local_index);
            if form_do.is_none() {
                self.trace.ctm.push(gs.ctm);
            }
            let operands = op.operands.as_slice();
            let num = |i: usize| operands.get(i).and_then(obj_as_f32);
            match op.operator.as_str() {
                "q" => stack.push(gs.clone()),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        gs = prev;
                    }
                }
                "cm" => {
                    if let Some(m) = operands_as_matrix(operands) {
                        gs.ctm = mul_matrix(m, gs.ctm);
                    }
                }
                // Path construction (coordinates fixed by the CTM at this point).
                "m" | "l" => {
                    if let (Some(x), Some(y)) = (num(0), num(1)) {
                        let p = transform_point(gs.ctm, x, y);
                        if op.operator == "m" {
                            path.move_to(local_index, p);
                        } else {
                            path.line_to(local_index, p);
                        }
                    }
                }
                "c" | "v" | "y" => {
                    let coords: Vec<f32> = operands.iter().filter_map(obj_as_f32).collect();
                    let needed = if op.operator == "c" { 6 } else { 4 };
                    if coords.len() >= needed {
                        let pts: Vec<(f32, f32)> = coords[..needed]
                            .chunks_exact(2)
                            .map(|c| transform_point(gs.ctm, c[0], c[1]))
                            .collect();
                        for p in &pts[..pts.len() - 1] {
                            path.touch(local_index, *p);
                        }
                        path.line_to(local_index, pts[pts.len() - 1]);
                    }
                }
                "h" => path.close(),
                "re" => {
                    if let (Some(x), Some(y), Some(w), Some(h)) = (num(0), num(1), num(2), num(3)) {
                        let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
                            .map(|(px, py)| transform_point(gs.ctm, px, py));
                        path.move_to(local_index, corners[0]);
                        for corner in &corners[1..] {
                            path.line_to(local_index, *corner);
                        }
                        path.close();
                    }
                }
                "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" => {
                    let operator = op.operator.as_str();
                    if matches!(operator, "s" | "b" | "b*") {
                        path.close();
                    }
                    let stroked = matches!(operator, "S" | "s" | "B" | "B*" | "b" | "b*");
                    let filled = matches!(operator, "f" | "F" | "f*" | "B" | "B*" | "b" | "b*");
                    let finished = std::mem::take(&mut path);
                    self.finish_path(finished, stroked, filled, local_index, form_do);
                }
                // Text object and state.
                "BT" => gs.set_line(IDENTITY),
                "Tf" => {
                    if let Some(Ok(name)) = operands.first().map(Object::as_name) {
                        gs.font_name = String::from_utf8_lossy(name).into_owned();
                        gs.font = self.lookup_font(resources, name);
                    }
                    if let Some(size) = num(1) {
                        gs.font_size = size;
                    }
                }
                "TL" => gs.leading = num(0).unwrap_or(gs.leading),
                "Tc" => gs.char_spacing = num(0).unwrap_or(gs.char_spacing),
                "Tw" => gs.word_spacing = num(0).unwrap_or(gs.word_spacing),
                "Tz" => gs.h_scale = num(0).map_or(gs.h_scale, |tz| tz / 100.0),
                "Ts" => gs.rise = num(0).unwrap_or(gs.rise),
                "Tm" => {
                    if let Some(m) = operands_as_matrix(operands) {
                        gs.set_line(m);
                    }
                }
                "Td" | "TD" => {
                    if let (Some(tx), Some(ty)) = (num(0), num(1)) {
                        if op.operator == "TD" {
                            gs.leading = -ty;
                        }
                        gs.set_line(mul_matrix(translation(tx, ty), gs.line_matrix));
                    }
                }
                "T*" => gs.next_line(),
                "Tj" | "'" | "\"" | "TJ" => {
                    if op.operator == "\"" {
                        gs.word_spacing = num(0).unwrap_or(gs.word_spacing);
                        gs.char_spacing = num(1).unwrap_or(gs.char_spacing);
                    }
                    if op.operator == "'" || op.operator == "\"" {
                        gs.next_line();
                    }
                    self.show_text(&mut gs, op, op_index, form_do.is_some());
                }
                "Do" => {
                    if let Some(Ok(name)) = operands.first().map(Object::as_name) {
                        self.do_xobject(&gs, resources, name, op_index, form_do, depth);
                    }
                }
                _ => {}
            }
        }
    }

    fn finish_path(
        &mut self,
        path: PathBuilder,
        stroked: bool,
        filled: bool,
        paint_index: usize,
        form_do: Option<usize>,
    ) {
        let (Some(first_op), Some(bbox)) = (path.first_op, path.bbox) else {
            return;
        };
        if !(stroked || filled) || path.segments.is_empty() {
            return;
        }
        let (first_op_index, op_index) = match form_do {
            Some(do_index) => (do_index, do_index),
            None => {
                self.trace.path_ranges.insert(paint_index, first_op);
                (first_op, paint_index)
            }
        };
        self.elements.push(PdeElement::Path(PathElement {
            bbox,
            first_op_index,
            op_index,
            stroked,
            filled,
            segments: path.segments,
            in_form: form_do.is_some(),
        }));
    }

    /// Shows one string, advancing the text matrix. Returns the decoded text
    /// and the advance in (unscaled) text space.
    fn show_string(gs: &GState, font: &FontInfo, bytes: &[u8]) -> (String, f32) {
        let text = font.decode(bytes);
        let mut advance = 0.0;
        for code in font.codes(bytes) {
            let w0 = font.advance(code).unwrap_or(ESTIMATED_ADVANCE);
            let word = if code == 32 && !font.is_two_byte() {
                gs.word_spacing
            } else {
                0.0
            };
            advance += (w0 * gs.font_size + gs.char_spacing + word) * gs.h_scale;
        }
        (text, advance)
    }

    fn show_text(&mut self, gs: &mut GState, op: &Operation, op_index: usize, in_form: bool) {
        let font = gs.font();
        let show_tm = gs.text_matrix;
        let mut text = String::new();
        let mut advance = 0.0f32;
        // A wide `TJ` gap reads as a space, but only between shown strings.
        let mut pending_space = false;
        let items: &[Object] = match (op.operator.as_str(), op.operands.last()) {
            ("TJ", Some(Object::Array(items))) => items,
            ("TJ", _) => &[],
            (_, Some(last)) => std::slice::from_ref(last),
            (_, None) => &[],
        };
        for item in items {
            if let Ok(bytes) = item.as_str() {
                let (s, adv) = Self::show_string(gs, &font, bytes);
                if pending_space && !text.ends_with(' ') && !s.starts_with(' ') {
                    text.push(' ');
                }
                pending_space = false;
                text.push_str(&s);
                advance += adv;
            } else if let Some(kern) = obj_as_f32(item) {
                advance += -kern / 1000.0 * gs.font_size * gs.h_scale;
                if kern < TJ_SPACE_THRESHOLD && !text.is_empty() {
                    pending_space = true;
                }
            }
        }

        let trm = mul_matrix(show_tm, gs.ctm);
        let effective_size = (gs.font_size * (trm[2] * trm[2] + trm[3] * trm[3]).sqrt()).abs();
        gs.text_matrix = mul_matrix(translation(advance, 0.0), show_tm);
        gs.line_x += advance;

        if !in_form {
            let dir_len = (trm[0] * trm[0] + trm[1] * trm[1]).sqrt().max(1e-6);
            let normal = (-trm[1] / dir_len, trm[0] / dir_len);
            self.trace.text_ops.insert(
                op_index,
                TextOpTrace {
                    font: font.clone(),
                    font_size: gs.font_size,
                    h_scale: gs.h_scale,
                    ctm: gs.ctm,
                    line_matrix: gs.line_matrix,
                    show_tm,
                    line_x_after: gs.line_x,
                    baseline: trm[4] * normal.0 + trm[5] * normal.1,
                    effective_size,
                },
            );
        }

        if text.is_empty() {
            return;
        }
        let y0 = gs.rise;
        let y1 = gs.rise + gs.font_size;
        let corners = [(0.0, y0), (advance, y0), (advance, y1), (0.0, y1)]
            .map(|(x, y)| transform_point(trm, x, y));
        self.elements.push(PdeElement::TextRun(TextRun {
            text,
            font_name: gs.font_name.clone(),
            font_size: effective_size,
            bbox: bounds(&corners),
            op_index,
            in_form,
        }));
    }

    fn do_xobject(
        &mut self,
        gs: &GState,
        resources: Option<&'a Dictionary>,
        name: &[u8],
        op_index: usize,
        form_do: Option<usize>,
        depth: usize,
    ) {
        let entry = self.resource_entry(resources, b"XObject", name);
        let object_id = match entry {
            Some(Object::Reference(id)) => Some(*id),
            _ => None,
        };
        let stream = entry.and_then(|obj| self.deref(obj).as_stream().ok());
        let subtype = stream
            .and_then(|s| s.dict.get(b"Subtype").ok())
            .and_then(|obj| self.deref(obj).as_name().ok());

        if let (Some(stream), Some(b"Form")) = (stream, subtype) {
            let cyclic = object_id.is_some_and(|id| self.form_stack.contains(&id));
            if cyclic || depth >= MAX_FORM_DEPTH {
                return;
            }
            let Some(ops) = stream
                .get_plain_content()
                .ok()
                .and_then(|bytes| Content::decode(&bytes).ok())
            else {
                return;
            };
            let matrix = stream
                .dict
                .get(b"Matrix")
                .ok()
                .and_then(|obj| self.deref(obj).as_array().ok())
                .and_then(|arr| operands_as_matrix(arr))
                .unwrap_or(IDENTITY);
            let form_resources = stream
                .dict
                .get(b"Resources")
                .ok()
                .and_then(|obj| self.deref(obj).as_dict().ok())
                .or(resources);
            let mut inner = gs.clone();
            inner.ctm = mul_matrix(matrix, gs.ctm);
            if let Some(id) = object_id {
                self.form_stack.push(id);
            }
            self.run(
                &ops.operations,
                form_resources,
                inner,
                Some(form_do.unwrap_or(op_index)),
                depth + 1,
            );
            if object_id.is_some() {
                self.form_stack.pop();
            }
            return;
        }

        // Images, and XObjects that cannot be resolved, occupy the unit square.
        let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]
            .map(|(x, y)| transform_point(gs.ctm, x, y));
        self.elements.push(PdeElement::Image(ImagePlacement {
            xobject_name: String::from_utf8_lossy(name).into_owned(),
            bbox: bounds(&corners),
            op_index,
            in_form: form_do.is_some(),
        }));
    }
}

fn bounds(points: &[(f32, f32)]) -> Rect {
    points
        .iter()
        .map(|p| Rect::new(p.0, p.1, p.0, p.1))
        .reduce(Rect::union)
        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0))
}
