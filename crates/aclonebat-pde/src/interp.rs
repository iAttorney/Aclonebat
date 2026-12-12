//! Content-stream interpreter: tracks the graphics/text state and emits PDE
//! elements (text runs, painted paths, images) in user space, recursing into
//! Form XObjects.

use std::sync::Arc;

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Document, Object, ObjectId};

use crate::font::{FontInfo, FontResolver, kern_advance, string_advance};
use crate::{
    IDENTITY, ImagePlacement, PathElement, PdeElement, Rect, TextRun, mul_matrix, obj_as_f32,
    operands_as_matrix, transform_point, translation,
};

/// Maximum Form XObject nesting depth.
const MAX_FORM_DEPTH: usize = 12;

/// Kerning (in thousandths of an em) below which a `TJ` gap reads as a space.
const TJ_SPACE_THRESHOLD: f32 = -180.0;

#[derive(Debug, Clone)]
struct GState {
    ctm: [f32; 6],
    text_matrix: [f32; 6],
    line_matrix: [f32; 6],
    font: Option<Arc<FontInfo>>,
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
    }

    fn next_line(&mut self) {
        self.set_line(mul_matrix(translation(0.0, -self.leading), self.line_matrix));
    }

    fn font(&self) -> Arc<FontInfo> {
        self.font
            .clone()
            .unwrap_or_else(|| Arc::new(FontInfo::unknown(&self.font_name)))
    }
}

#[derive(Debug, Default)]
struct PathBuilder {
    first_op: Option<usize>,
    segments: Vec<[f32; 4]>,
    bbox: Option<Rect>,
    current: (f32, f32),
    start: (f32, f32),
    /// The path was marked for clipping by `W`/`W*`.
    clip: bool,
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
    fonts: FontResolver<'a>,
    elements: Vec<PdeElement>,
    form_stack: Vec<ObjectId>,
    /// Page-level `Do` operator currently being interpreted; `None` at page
    /// level, so elements drawn inside Forms report the page `Do` index.
    form_do: Option<usize>,
}

impl<'a> Interpreter<'a> {
    pub(crate) fn new(doc: &'a Document, cache: &'a mut crate::FontCache) -> Self {
        Self {
            doc,
            fonts: FontResolver::new(doc, cache),
            elements: Vec::new(),
            form_stack: Vec::new(),
            form_do: None,
        }
    }

    /// Interprets the page-level content stream.
    pub(crate) fn run_page(&mut self, ops: &[Operation], resources: Option<&'a Dictionary>) {
        self.run(ops, resources, GState::new(IDENTITY), 0);
    }

    pub(crate) fn finish(self) -> Vec<PdeElement> {
        self.elements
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

    fn run(
        &mut self,
        ops: &[Operation],
        resources: Option<&'a Dictionary>,
        initial: GState,
        depth: usize,
    ) {
        let mut gs = initial;
        let mut stack: Vec<GState> = Vec::new();
        let mut path = PathBuilder::default();

        for (op_index, op) in ops.iter().enumerate() {
            let operands = op.operands.as_slice();
            let num = |i: usize| operands.get(i).and_then(obj_as_f32);
            match op.operator.as_str() {
                "q" => stack.push(gs.clone()),
                "Q" => {
                    if let Some(prev) = stack.pop() {
                        // `q`/`Q` save the graphics state (including text state
                        // parameters) but not the text/line matrices.
                        let text_matrix = gs.text_matrix;
                        let line_matrix = gs.line_matrix;
                        gs = prev;
                        gs.text_matrix = text_matrix;
                        gs.line_matrix = line_matrix;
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
                            path.move_to(op_index, p);
                        } else {
                            path.line_to(op_index, p);
                        }
                    }
                }
                "c" | "v" | "y" => {
                    let coords: Vec<f32> = operands.iter().filter_map(obj_as_f32).collect();
                    let needed = if op.operator == "c" { 6 } else { 4 };
                    if coords.len() >= needed {
                        let points: Vec<(f32, f32)> = coords[..needed]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|c| transform_point(gs.ctm, c[0], c[1]))
                            .collect();
                        // Curves are approximated by the chords of their
                        // endpoint sequence; every point still extends the bbox.
                        for p in &points[..points.len() - 1] {
                            path.touch(op_index, *p);
                        }
                        path.line_to(op_index, points[points.len() - 1]);
                    }
                }
                "h" => path.close(),
                "re" => {
                    if let (Some(x), Some(y), Some(w), Some(h)) =
                        (num(0), num(1), num(2), num(3))
                    {
                        let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)]
                            .map(|(px, py)| transform_point(gs.ctm, px, py));
                        path.move_to(op_index, corners[0]);
                        for corner in &corners[1..] {
                            path.line_to(op_index, *corner);
                        }
                        path.close();
                    }
                }
                "W" | "W*" => path.clip = true,
                "S" | "s" | "f" | "F" | "f*" | "B" | "B*" | "b" | "b*" | "n" => {
                    let operator = op.operator.as_str();
                    if matches!(operator, "s" | "b" | "b*") {
                        path.close();
                    }
                    let stroked = matches!(operator, "S" | "s" | "B" | "B*" | "b" | "b*");
                    let filled = matches!(operator, "f" | "F" | "f*" | "B" | "B*" | "b" | "b*");
                    let finished = std::mem::take(&mut path);
                    // `W`/`W*` + `n` is a clip-only path: it paints nothing and
                    // must not show up as a graphic.
                    if finished.clip && !stroked && !filled {
                        continue;
                    }
                    self.push_path(finished, stroked, filled, op_index);
                }
                // Text object and state.
                "BT" => gs.set_line(IDENTITY),
                "Tf" => {
                    if let Some(Ok(name)) = operands.first().map(Object::as_name) {
                        gs.font_name = String::from_utf8_lossy(name).into_owned();
                        gs.font = self.fonts.resolve(resources, name);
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
                    self.show_text(&mut gs, op, self.form_do.unwrap_or(op_index));
                }
                "Do" => {
                    if let Some(Ok(name)) = operands.first().map(Object::as_name) {
                        self.do_xobject(&gs, resources, name, op_index, depth);
                    }
                }
                _ => {}
            }
        }
    }

    fn push_path(
        &mut self,
        path: PathBuilder,
        stroked: bool,
        filled: bool,
        op_index: usize,
    ) {
        let (Some(first_op), Some(bbox)) = (path.first_op, path.bbox) else {
            return;
        };
        if !(stroked || filled) || path.segments.is_empty() {
            return;
        }
        let (first_op_index, reported) = match self.form_do {
            Some(do_index) => (do_index, do_index),
            None => (first_op, op_index),
        };
        self.elements.push(PdeElement::Path(PathElement {
            bbox,
            first_op_index,
            op_index: reported,
            stroked,
            filled,
            segments: path.segments,
            in_form: self.form_do.is_some(),
        }));
    }

    fn show_text(&mut self, gs: &mut GState, op: &Operation, op_index: usize) {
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
                let shown = font.decode(bytes);
                if pending_space && !text.ends_with(' ') && !shown.starts_with(' ') {
                    text.push(' ');
                }
                pending_space = false;
                text.push_str(&shown);
                advance += string_advance(
                    &font,
                    bytes,
                    gs.font_size,
                    gs.char_spacing,
                    gs.word_spacing,
                    gs.h_scale,
                );
            } else if let Some(kern) = obj_as_f32(item) {
                advance += kern_advance(kern, gs.font_size, gs.h_scale);
                if kern < TJ_SPACE_THRESHOLD && !text.is_empty() {
                    pending_space = true;
                }
            }
        }

        let trm = mul_matrix(show_tm, gs.ctm);
        let effective_size = (gs.font_size * (trm[2] * trm[2] + trm[3] * trm[3]).sqrt()).abs();
        gs.text_matrix = mul_matrix(translation(advance, 0.0), show_tm);

        if text.is_empty() {
            return;
        }
        let (y0, y1) = (gs.rise, gs.rise + gs.font_size);
        let corners = [(0.0, y0), (advance, y0), (advance, y1), (0.0, y1)]
            .map(|(x, y)| transform_point(trm, x, y));
        self.elements.push(PdeElement::TextRun(TextRun {
            text,
            font_name: gs.font_name.clone(),
            font_size: effective_size,
            bbox: bounds(&corners),
            op_index,
            in_form: self.form_do.is_some(),
        }));
    }

    fn do_xobject(
        &mut self,
        gs: &GState,
        resources: Option<&'a Dictionary>,
        name: &[u8],
        op_index: usize,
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
            // Nested elements report the page-level `Do` that started the form.
            let previous_form_do = self.form_do;
            self.form_do = Some(previous_form_do.unwrap_or(op_index));
            self.run(&ops.operations, form_resources, inner, depth + 1);
            self.form_do = previous_form_do;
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
            op_index: self.form_do.unwrap_or(op_index),
            in_form: self.form_do.is_some(),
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
