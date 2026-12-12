//! Content-stream interpreter: tracks graphics/text state and emits
//! positioned elements (text, images, painted paths) in user space,
//! recursing into Form XObjects.

use std::collections::HashMap;
use std::sync::Arc;

use lopdf::content::{Content, Operation};
use lopdf::{Dictionary, Object, ObjectId};

use crate::font::Font;
use crate::pdf::Pdf;
use crate::{Error, Rect};

pub(crate) type Matrix = [f32; 6];
pub(crate) const IDENTITY: Matrix = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
const MAX_FORM_DEPTH: usize = 12;
/// `TJ` kerning (thousandths of an em) below which a gap reads as a space.
const TJ_SPACE: f32 = -180.0;
pub(crate) const PAINT_OPS: [&str; 10] = ["S", "s", "f", "F", "f*", "B", "B*", "b", "b*", "n"];
pub(crate) const PATH_OPS: [&str; 6] = ["m", "l", "c", "v", "y", "re"];

pub(crate) fn mul(a: Matrix, b: Matrix) -> Matrix {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}

pub(crate) fn translation(tx: f32, ty: f32) -> Matrix {
    [1.0, 0.0, 0.0, 1.0, tx, ty]
}

pub(crate) fn apply(m: Matrix, (x, y): (f32, f32)) -> (f32, f32) {
    (x * m[0] + y * m[2] + m[4], x * m[1] + y * m[3] + m[5])
}

fn matrix(operands: &[Object]) -> Option<Matrix> {
    let nums: Vec<f32> = operands.iter().filter_map(|o| o.as_float().ok()).collect();
    nums.try_into().ok()
}

/// Graphics and text state in front of one operator.
#[derive(Debug, Clone)]
pub(crate) struct State {
    pub ctm: Matrix,
    /// Line matrix; the text matrix is `translation(advance, 0) × line`.
    pub line: Matrix,
    /// Glyph advance (text space) since the line matrix was last set.
    pub advance: f32,
    pub font: Arc<Font>,
    pub size: f32,
    pub leading: f32,
    pub char_spacing: f32,
    pub word_spacing: f32,
    pub h_scale: f32,
    pub rise: f32,
}

impl State {
    fn new(font: Arc<Font>) -> Self {
        Self {
            ctm: IDENTITY,
            line: IDENTITY,
            advance: 0.0,
            font,
            size: 12.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            h_scale: 1.0,
            rise: 0.0,
        }
    }

    pub fn text_matrix(&self) -> Matrix {
        mul(translation(self.advance, 0.0), self.line)
    }

    fn set_line(&mut self, m: Matrix) {
        self.line = m;
        self.advance = 0.0;
    }

    fn next_line(&mut self) {
        self.set_line(mul(translation(0.0, -self.leading), self.line));
    }

    /// `q`/`Q` save the graphics state but not the text position.
    fn restore(&mut self, saved: Self) {
        let (line, advance) = (self.line, self.advance);
        *self = saved;
        self.line = line;
        self.advance = advance;
    }

    /// Text-space advance of one shown string (PDF glyph displacement).
    fn string_advance(&self, bytes: &[u8]) -> f32 {
        let simple = !self.font.two_byte();
        self.font
            .codes(bytes)
            .into_iter()
            .map(|code| {
                let word = if simple && code == 32 { self.word_spacing } else { 0.0 };
                (self.font.glyph_width(code) * self.size + self.char_spacing + word) * self.h_scale
            })
            .sum()
    }

    fn kern_advance(&self, kern: f32) -> f32 {
        -kern / 1000.0 * self.size * self.h_scale
    }

    /// Advance of a text-showing operator.
    pub fn shown_advance(&self, op: &Operation) -> f32 {
        shown_items(op)
            .iter()
            .map(|item| match item.as_str() {
                Ok(bytes) => self.string_advance(bytes),
                Err(_) => item.as_float().map_or(0.0, |k| self.kern_advance(k)),
            })
            .sum()
    }

    /// Text-state operators (`TL Tc Tw Tz Ts Tm Td TD T* BT`).
    fn text_state(&mut self, op: &Operation) {
        let num = |i: usize| op.operands.get(i).and_then(|o| o.as_float().ok());
        match op.operator.as_str() {
            "BT" => self.set_line(IDENTITY),
            "TL" => self.leading = num(0).unwrap_or(self.leading),
            "Tc" => self.char_spacing = num(0).unwrap_or(self.char_spacing),
            "Tw" => self.word_spacing = num(0).unwrap_or(self.word_spacing),
            "Tz" => self.h_scale = num(0).map_or(self.h_scale, |tz| tz / 100.0),
            "Ts" => self.rise = num(0).unwrap_or(self.rise),
            "Tm" => {
                if let Some(m) = matrix(&op.operands) {
                    self.set_line(m);
                }
            }
            "Td" | "TD" => {
                if let (Some(tx), Some(ty)) = (num(0), num(1)) {
                    if op.operator == "TD" {
                        self.leading = -ty;
                    }
                    self.set_line(mul(translation(tx, ty), self.line));
                }
            }
            "T*" => self.next_line(),
            _ => {}
        }
    }
}

pub(crate) fn is_text_show(op: &Operation) -> bool {
    matches!(op.operator.as_str(), "Tj" | "TJ" | "'" | "\"")
}

/// Strings and kerns shown by a text operator.
pub(crate) fn shown_items(op: &Operation) -> &[Object] {
    match (op.operator.as_str(), op.operands.last()) {
        ("TJ", Some(Object::Array(items))) => items,
        ("TJ", _) | (_, None) => &[],
        (_, Some(last)) => std::slice::from_ref(last),
    }
}

/// Decoded page stream plus the state in front of every operator.
#[derive(Debug, Clone)]
pub(crate) struct Program {
    pub ops: Vec<Operation>,
    pub states: Vec<State>,
}

/// Which operators produced an element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Page-level operators `first..=last` (a path spans construction to paint).
    Page { first: usize, last: usize },
    /// Drawn inside a Form XObject started by the page-level `Do` at this index.
    Form(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Paint {
    Stroke,
    Fill,
    StrokeFill,
}

impl Paint {
    pub fn strokes(self) -> bool {
        matches!(self, Self::Stroke | Self::StrokeFill)
    }

    pub fn fills(self) -> bool {
        matches!(self, Self::Fill | Self::StrokeFill)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Shape {
    Text {
        text: String,
        font: String,
        size: f32,
    },
    Image,
    /// Straight segments `[x0, y0, x1, y1]`; curves are approximated by chords.
    Path {
        paint: Paint,
        segments: Vec<[f32; 4]>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Element {
    pub bbox: Rect,
    pub origin: Origin,
    pub shape: Shape,
}

impl Element {
    /// Page operators an edit may rewrite (none for Form XObject content).
    pub fn ops(&self) -> Vec<usize> {
        match self.origin {
            Origin::Page { first, last } => (first..=last).collect(),
            Origin::Form(_) => Vec::new(),
        }
    }
}

/// Interprets one page into its program and painted elements.
pub(crate) fn interpret(pdf: &Pdf, page_id: ObjectId) -> Result<(Program, Vec<Element>), Error> {
    let ops = Content::decode(&pdf.doc.get_page_content(page_id)?)?.operations;
    let resources = pdf.inherited(page_id, b"Resources").and_then(|o| o.as_dict().ok());
    let mut interp = Interpreter { pdf, fonts: HashMap::new(), elements: Vec::new(), forms: Vec::new() };
    let unknown = Arc::new(Font::unknown(""));
    let states = interp.run(&ops, resources, State::new(unknown), None);
    Ok((Program { ops, states }, interp.elements))
}

#[derive(Default)]
struct PathBuilder {
    first: Option<usize>,
    segments: Vec<[f32; 4]>,
    points: Vec<(f32, f32)>,
    current: (f32, f32),
    start: (f32, f32),
}

impl PathBuilder {
    fn touch(&mut self, index: usize, p: (f32, f32)) {
        self.first.get_or_insert(index);
        self.points.push(p);
    }

    fn move_to(&mut self, index: usize, p: (f32, f32)) {
        self.touch(index, p);
        self.current = p;
        self.start = p;
    }

    fn line_to(&mut self, index: usize, p: (f32, f32)) {
        self.touch(index, p);
        self.segments.push([self.current.0, self.current.1, p.0, p.1]);
        self.current = p;
    }

    fn close(&mut self) {
        if self.first.is_some() && self.current != self.start {
            self.segments.push([self.current.0, self.current.1, self.start.0, self.start.1]);
        }
        self.current = self.start;
    }

    fn construct(&mut self, index: usize, op: &Operation, ctm: Matrix) {
        let nums: Vec<f32> = op.operands.iter().filter_map(|o| o.as_float().ok()).collect();
        let points: Vec<(f32, f32)> = nums.as_chunks::<2>().0.iter().map(|&[x, y]| apply(ctm, (x, y))).collect();
        match (op.operator.as_str(), nums.as_slice(), points.as_slice()) {
            ("m", _, &[p, ..]) => self.move_to(index, p),
            ("l", _, &[p, ..]) | ("v" | "y", _, &[_, p, ..]) | ("c", _, &[_, _, p, ..]) => {
                // Control points still extend the bbox.
                for &control in points.iter().take_while(|&&q| q != p) {
                    self.touch(index, control);
                }
                self.line_to(index, p);
            }
            ("re", &[x, y, w, h, ..], _) => {
                let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)].map(|c| apply(ctm, c));
                self.move_to(index, corners[0]);
                for corner in &corners[1..] {
                    self.line_to(index, *corner);
                }
                self.close();
            }
            ("h", _, _) => self.close(),
            _ => {}
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FontKey {
    Object(ObjectId),
    Direct(usize),
}

struct Interpreter<'a> {
    pdf: &'a Pdf,
    /// Fonts by object id, or by dictionary address for direct fonts (stable
    /// while the document is borrowed).
    fonts: HashMap<FontKey, Arc<Font>>,
    elements: Vec<Element>,
    /// Active Form XObjects, for cycle detection.
    forms: Vec<Option<ObjectId>>,
}

impl<'a> Interpreter<'a> {
    /// Runs `ops`; records the state before every operator at page level.
    fn run(
        &mut self,
        ops: &[Operation],
        res: Option<&'a Dictionary>,
        mut gs: State,
        form: Option<usize>,
    ) -> Vec<State> {
        let mut states = Vec::with_capacity(if form.is_none() { ops.len() } else { 0 });
        let mut stack: Vec<State> = Vec::new();
        let mut path = PathBuilder::default();
        for (index, op) in ops.iter().enumerate() {
            if form.is_none() {
                states.push(gs.clone());
            }
            let origin = |first| form.map_or(Origin::Page { first, last: index }, Origin::Form);
            match op.operator.as_str() {
                "q" => stack.push(gs.clone()),
                "Q" => {
                    if let Some(saved) = stack.pop() {
                        gs.restore(saved);
                    }
                }
                "cm" => {
                    if let Some(m) = matrix(&op.operands) {
                        gs.ctm = mul(m, gs.ctm);
                    }
                }
                "Tf" => {
                    if let Some(font) = op.operands.first().and_then(|o| o.as_name().ok()) {
                        gs.font = self.font(res, font);
                    }
                    gs.size = op.operands.get(1).and_then(|o| o.as_float().ok()).unwrap_or(gs.size);
                }
                "Tj" | "TJ" | "'" | "\"" => self.show_text(&mut gs, op, origin(index)),
                "Do" => self.draw_xobject(&gs, res, op, origin(index)),
                "h" | "m" | "l" | "c" | "v" | "y" | "re" => path.construct(index, op, gs.ctm),
                paint if PAINT_OPS.contains(&paint) => {
                    let finished = std::mem::take(&mut path);
                    let first = finished.first.unwrap_or(index);
                    self.paint(finished, paint, origin(first));
                }
                _ => gs.text_state(op),
            }
        }
        states
    }

    fn font(&mut self, res: Option<&'a Dictionary>, name: &[u8]) -> Arc<Font> {
        let label = String::from_utf8_lossy(name);
        let entry = res
            .and_then(|r| r.get(b"Font").ok())
            .and_then(|f| self.pdf.deref(f).as_dict().ok())
            .and_then(|fonts| fonts.get(name).ok());
        let Some(entry) = entry else { return Arc::new(Font::unknown(&label)) };
        let key = if let Object::Reference(id) = entry {
            FontKey::Object(*id)
        } else {
            FontKey::Direct(std::ptr::from_ref(entry) as usize)
        };
        if let Some(font) = self.fonts.get(&key) {
            return Arc::clone(font);
        }
        let font = match self.pdf.deref(entry).as_dict() {
            Ok(dict) => Font::load(&self.pdf.doc, &label, dict),
            Err(_) => Font::unknown(&label),
        };
        Arc::clone(self.fonts.entry(key).or_insert_with(|| Arc::new(font)))
    }

    fn paint(&mut self, path: PathBuilder, operator: &str, origin: Origin) {
        let mut path = path;
        if matches!(operator, "s" | "b" | "b*") {
            path.close();
        }
        let stroke = matches!(operator, "S" | "s" | "B" | "B*" | "b" | "b*");
        let fill = matches!(operator, "f" | "F" | "f*" | "B" | "B*" | "b" | "b*");
        let paint = match (stroke, fill) {
            (true, true) => Paint::StrokeFill,
            (true, false) => Paint::Stroke,
            (false, true) => Paint::Fill,
            // `n` ends a clip-only path: nothing is painted.
            (false, false) => return,
        };
        if path.segments.is_empty() {
            return;
        }
        let bbox = Rect::around(&path.points);
        self.elements.push(Element { bbox, origin, shape: Shape::Path { paint, segments: path.segments } });
    }

    fn show_text(&mut self, gs: &mut State, op: &Operation, origin: Origin) {
        if op.operator == "\"" {
            let num = |i: usize| op.operands.get(i).and_then(|o| o.as_float().ok());
            gs.word_spacing = num(0).unwrap_or(gs.word_spacing);
            gs.char_spacing = num(1).unwrap_or(gs.char_spacing);
        }
        if matches!(op.operator.as_str(), "'" | "\"") {
            gs.next_line();
        }
        let mut text = String::new();
        let mut pending_space = false;
        for item in shown_items(op) {
            if let Ok(bytes) = item.as_str() {
                let shown = gs.font.decode(bytes);
                if pending_space && !text.ends_with(' ') && !shown.starts_with(' ') {
                    text.push(' ');
                }
                pending_space = false;
                text.push_str(&shown);
            } else if item.as_float().is_ok_and(|kern| kern < TJ_SPACE) && !text.is_empty() {
                pending_space = true;
            }
        }
        let advance = gs.shown_advance(op);
        let trm = mul(gs.text_matrix(), gs.ctm);
        gs.advance += advance;
        if text.is_empty() {
            return;
        }
        let size = (gs.size * trm[2].hypot(trm[3])).abs();
        let (y0, y1) = (gs.rise, gs.rise + gs.size);
        let corners = [(0.0, y0), (advance, y0), (advance, y1), (0.0, y1)].map(|c| apply(trm, c));
        let shape = Shape::Text { text, font: gs.font.name.clone(), size };
        self.elements.push(Element { bbox: Rect::around(&corners), origin, shape });
    }

    fn draw_xobject(&mut self, gs: &State, res: Option<&'a Dictionary>, op: &Operation, origin: Origin) {
        let page_do = match origin {
            Origin::Form(page_do) | Origin::Page { first: page_do, .. } => page_do,
        };
        let Some(name) = op.operands.first().and_then(|o| o.as_name().ok()) else { return };
        let entry = res
            .and_then(|r| r.get(b"XObject").ok())
            .and_then(|x| self.pdf.deref(x).as_dict().ok())
            .and_then(|x| x.get(name).ok());
        let Some(stream) = entry.and_then(|e| self.pdf.deref(e).as_stream().ok()) else { return };
        let is_form = stream.dict.get(b"Subtype").and_then(Object::as_name).is_ok_and(|s| s == b"Form");
        if !is_form {
            let corners = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)].map(|c| apply(gs.ctm, c));
            self.elements.push(Element { bbox: Rect::around(&corners), origin, shape: Shape::Image });
            return;
        }
        let id = entry.and_then(|e| e.as_reference().ok());
        if id.is_some_and(|id| self.forms.contains(&Some(id))) || self.forms.len() >= MAX_FORM_DEPTH {
            return;
        }
        let Ok(ops) = stream.get_plain_content().and_then(|bytes| Content::decode(&bytes)) else { return };
        let form_matrix = stream
            .dict
            .get(b"Matrix")
            .ok()
            .and_then(|m| self.pdf.deref(m).as_array().ok())
            .and_then(|m| matrix(m))
            .unwrap_or(IDENTITY);
        let form_res = stream.dict.get(b"Resources").ok().and_then(|r| self.pdf.deref(r).as_dict().ok()).or(res);
        let mut inner = gs.clone();
        inner.ctm = mul(form_matrix, gs.ctm);
        self.forms.push(id);
        self.run(&ops.operations, form_res, inner, Some(page_do));
        self.forms.pop();
    }
}
