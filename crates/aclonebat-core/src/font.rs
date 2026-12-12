//! Minimal font model: code -> Unicode (ToUnicode, simple `/Encoding` +
//! `/Differences`), Unicode -> code (the reverse map) and glyph widths.

use std::collections::HashMap;
use std::sync::OnceLock;

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Encoding, Object};

use crate::Error;

/// Advance (fraction of the font size) for fonts without widths.
const ESTIMATED_ADVANCE: f32 = 0.55;
/// Largest code range expanded from a CMap `bfrange` or CID `/W` entry.
const MAX_RANGE: u32 = 0x1_0000;

#[derive(Debug)]
enum Kind {
    /// Missing from the resources: shown bytes are read as UTF-8.
    Unknown,
    /// One byte per code, with a base encoding plus `/Differences`.
    Simple(Box<[Option<char>; 256]>),
    /// Type0: two bytes per code, text only through ToUnicode.
    Composite,
}

#[derive(Debug)]
struct Widths {
    /// Glyph-space widths per code.
    by_code: HashMap<u32, f32>,
    default: f32,
    /// Glyph space -> text space (0.001, or `/FontMatrix[0]` for Type3).
    scale: f32,
}

#[derive(Debug)]
pub(crate) struct Font {
    pub name: String,
    kind: Kind,
    to_unicode: HashMap<u32, String>,
    widths: Option<Widths>,
    reverse: OnceLock<HashMap<char, u32>>,
}

impl Font {
    pub fn unknown(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            kind: Kind::Unknown,
            to_unicode: HashMap::new(),
            widths: None,
            reverse: OnceLock::new(),
        }
    }

    pub fn load(doc: &Document, name: &str, font: &Dictionary) -> Self {
        let subtype = get(doc, font, b"Subtype").and_then(|o| o.as_name().ok()).unwrap_or_default();
        let composite = subtype == b"Type0";
        let mut to_unicode = get(doc, font, b"ToUnicode")
            .and_then(|o| o.as_stream().ok())
            .and_then(|s| s.get_plain_content().ok())
            .map(|bytes| parse_to_unicode(&bytes))
            .unwrap_or_default();
        if composite
            && to_unicode.is_empty()
            && let Ok(Encoding::UnicodeMapEncoding(cmap)) = font.get_font_encoding(doc)
        {
            // lopdf's parser as a fallback for CMaps our tokenizer rejects.
            for code in 0..=u16::MAX {
                if let Some(units) = cmap.get(code) {
                    to_unicode.insert(u32::from(code), String::from_utf16_lossy(&units));
                }
            }
        }
        let (kind, widths) = if composite {
            (Kind::Composite, cid_widths(doc, font))
        } else {
            let type1 = matches!(subtype, b"Type1" | b"MMType1");
            (Kind::Simple(Box::new(simple_table(doc, font, type1))), simple_widths(doc, font))
        };
        let scale = if subtype == b"Type3" { type3_scale(doc, font) } else { 0.001 };
        Self {
            name: name.to_owned(),
            kind,
            to_unicode,
            widths: widths.map(|(by_code, default)| Widths { by_code, default, scale }),
            reverse: OnceLock::new(),
        }
    }

    pub fn two_byte(&self) -> bool {
        matches!(self.kind, Kind::Composite)
    }

    pub fn codes(&self, bytes: &[u8]) -> Vec<u32> {
        if self.two_byte() {
            bytes.chunks(2).map(be_code).collect()
        } else {
            bytes.iter().map(|&b| u32::from(b)).collect()
        }
    }

    pub fn decode(&self, bytes: &[u8]) -> String {
        if matches!(self.kind, Kind::Unknown) {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut out = String::new();
        for code in self.codes(bytes) {
            match self.decode_code(code) {
                Some(text) => out.push_str(&text),
                None if self.two_byte() => out.push('\u{FFFD}'),
                None => {}
            }
        }
        out
    }

    fn decode_code(&self, code: u32) -> Option<String> {
        if let Some(text) = self.to_unicode.get(&code) {
            return Some(text.clone());
        }
        let Kind::Simple(table) = &self.kind else { return None };
        table.get(usize::try_from(code).ok()?).copied().flatten().map(String::from)
    }

    /// Advance of one code in text space per unit font size.
    pub fn glyph_width(&self, code: u32) -> f32 {
        self.widths.as_ref().map_or(ESTIMATED_ADVANCE, |w| w.by_code.get(&code).copied().unwrap_or(w.default) * w.scale)
    }

    /// Encodes `text` into this font's codes, failing on the first
    /// character the font cannot show.
    pub fn encode(&self, text: &str) -> Result<Vec<u8>, Error> {
        let unencodable = |ch| Error::Unencodable { font: self.name.clone(), ch };
        if matches!(self.kind, Kind::Unknown) {
            return match text.chars().find(|c| !(c.is_ascii_graphic() || *c == ' ')) {
                Some(ch) => Err(unencodable(ch)),
                None => Ok(text.as_bytes().to_vec()),
            };
        }
        let reverse = self.reverse.get_or_init(|| self.reverse_map());
        let mut out = Vec::with_capacity(text.len() * 2);
        for ch in text.chars() {
            let code = *reverse.get(&ch).ok_or_else(|| unencodable(ch))?;
            let [_, _, hi, lo] = code.to_be_bytes();
            if self.two_byte() {
                out.push(hi);
            }
            out.push(lo);
        }
        Ok(out)
    }

    fn reverse_map(&self) -> HashMap<char, u32> {
        let codes: Vec<u32> = if self.two_byte() {
            self.to_unicode.keys().copied().collect()
        } else {
            // A subset font has no glyph outside its declared widths.
            let declared =
                |code: &u32| self.widths.as_ref().is_none_or(|w| w.by_code.is_empty() || w.by_code.contains_key(code));
            (0..256).filter(declared).collect()
        };
        let mut reverse = HashMap::new();
        for code in codes {
            if let Some(ch) = self.decode_code(code).as_deref().and_then(single_char) {
                let best = reverse.entry(ch).or_insert(code);
                *best = (*best).min(code);
            }
        }
        reverse
    }
}

fn get<'a>(doc: &'a Document, dict: &'a Dictionary, key: &[u8]) -> Option<&'a Object> {
    let object = dict.get(key).ok()?;
    Some(doc.dereference(object).map_or(object, |(_, o)| o))
}

fn num(doc: &Document, object: &Object) -> Option<f32> {
    doc.dereference(object).map_or(object, |(_, o)| o).as_float().ok()
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    chars.next().filter(|_| chars.next().is_none())
}

fn be_code(bytes: &[u8]) -> u32 {
    bytes.iter().take(4).fold(0, |acc, &b| (acc << 8) | u32::from(b))
}

fn utf16be(bytes: &[u8]) -> Vec<u16> {
    bytes.as_chunks::<2>().0.iter().map(|&pair| u16::from_be_bytes(pair)).collect()
}

fn type3_scale(doc: &Document, font: &Dictionary) -> f32 {
    get(doc, font, b"FontMatrix")
        .and_then(|o| o.as_array().ok())
        .and_then(|m| m.first())
        .and_then(|v| num(doc, v))
        .unwrap_or(0.001)
}

/// One of lopdf's built-in single-byte encodings, looked up by name.
fn base_encoding(doc: &Document, name: &[u8]) -> Option<[Option<char>; 256]> {
    let mut probe = Dictionary::new();
    probe.set("Type", Object::Name(b"Font".to_vec()));
    probe.set("Encoding", Object::Name(name.to_vec()));
    let Ok(Encoding::OneByteEncoding(table)) = probe.get_font_encoding(doc) else { return None };
    let mut out = [None; 256];
    for (slot, unit) in out.iter_mut().zip(table.iter()) {
        *slot = unit.and_then(|u| char::from_u32(u32::from(u)));
    }
    Some(out)
}

fn simple_table(doc: &Document, font: &Dictionary, type1: bool) -> [Option<char>; 256] {
    let default: &[u8] = if type1 { b"StandardEncoding" } else { b"WinAnsiEncoding" };
    let encoding = get(doc, font, b"Encoding");
    let dict = encoding.and_then(|o| o.as_dict().ok());
    let base = match (encoding.and_then(|o| o.as_name().ok()), dict) {
        (Some(name), _) => name,
        (None, Some(d)) => get(doc, d, b"BaseEncoding").and_then(|o| o.as_name().ok()).unwrap_or(default),
        (None, None) => default,
    };
    let mut table = base_encoding(doc, base).or_else(|| base_encoding(doc, default)).unwrap_or([None; 256]);
    let differences = dict.and_then(|d| get(doc, d, b"Differences")).and_then(|o| o.as_array().ok());
    let mut code = 0usize;
    for item in differences.into_iter().flatten() {
        if let Ok(start) = item.as_i64() {
            code = usize::try_from(start).unwrap_or(usize::MAX);
        } else if let Ok(glyph) = item.as_name() {
            if let Some(slot) = table.get_mut(code) {
                *slot = glyph_to_char(&String::from_utf8_lossy(glyph));
            }
            code = code.saturating_add(1);
        }
    }
    table
}

type WidthTable = (HashMap<u32, f32>, f32);

fn simple_widths(doc: &Document, font: &Dictionary) -> Option<WidthTable> {
    let widths = get(doc, font, b"Widths")?.as_array().ok()?;
    let first = get(doc, font, b"FirstChar").and_then(|o| o.as_float().ok()).unwrap_or(0.0).max(0.0) as u32;
    let missing = get(doc, font, b"FontDescriptor")
        .and_then(|o| o.as_dict().ok())
        .and_then(|fd| get(doc, fd, b"MissingWidth"))
        .and_then(|o| o.as_float().ok())
        .unwrap_or(0.0);
    let by_code = (first..).zip(widths).map(|(code, w)| (code, num(doc, w).unwrap_or(missing))).collect();
    Some((by_code, missing))
}

/// CID widths from the descendant font's `/W` (`c [w…]` and `c1 c2 w` forms).
fn cid_widths(doc: &Document, font: &Dictionary) -> Option<WidthTable> {
    let descendant = get(doc, font, b"DescendantFonts")?
        .as_array()
        .ok()?
        .first()
        .and_then(|o| doc.dereference(o).ok())
        .and_then(|(_, o)| o.as_dict().ok())?;
    let default = get(doc, descendant, b"DW").and_then(|o| o.as_float().ok()).unwrap_or(1000.0);
    let mut by_code = HashMap::new();
    let items: Vec<&Object> = get(doc, descendant, b"W")
        .and_then(|o| o.as_array().ok())
        .map(|w| w.iter().map(|o| doc.dereference(o).map_or(o, |(_, o)| o)).collect())
        .unwrap_or_default();
    let mut rest = items.as_slice();
    while let [first, tail @ ..] = rest {
        let first = first.as_float().unwrap_or(0.0).max(0.0) as u32;
        match tail {
            [Object::Array(list), more @ ..] => {
                for (code, w) in (first..).zip(list) {
                    by_code.insert(code, num(doc, w).unwrap_or(default));
                }
                rest = more;
            }
            [last, width, more @ ..] => {
                let last = (last.as_float().unwrap_or(0.0).max(0.0) as u32).min(first + MAX_RANGE);
                let width = width.as_float().unwrap_or(default);
                by_code.extend((first..=last).map(|code| (code, width)));
                rest = more;
            }
            _ => break,
        }
    }
    Some((by_code, default))
}

/// Parses `bfchar`/`bfrange` sections of a ToUnicode CMap with lopdf's
/// content tokenizer (CMaps share PostScript operand/operator syntax).
fn parse_to_unicode(bytes: &[u8]) -> HashMap<u32, String> {
    let mut map = HashMap::new();
    let operations = Content::decode(bytes).map(|c| c.operations).unwrap_or_default();
    for op in operations {
        match op.operator.as_str() {
            "endbfchar" => {
                for [src, dst] in op.operands.as_chunks::<2>().0 {
                    if let (Ok(src), Ok(dst)) = (src.as_str(), dst.as_str()) {
                        map.insert(be_code(src), String::from_utf16_lossy(&utf16be(dst)));
                    }
                }
            }
            "endbfrange" => {
                for [lo, hi, dst] in op.operands.as_chunks::<3>().0 {
                    bf_range(&mut map, lo, hi, dst);
                }
            }
            _ => {}
        }
    }
    map
}

fn bf_range(map: &mut HashMap<u32, String>, lo: &Object, hi: &Object, dst: &Object) {
    let (Ok(lo), Ok(hi)) = (lo.as_str(), hi.as_str()) else { return };
    let (lo, hi) = (be_code(lo), be_code(hi));
    if hi < lo || hi - lo > MAX_RANGE {
        return;
    }
    if let Ok(items) = dst.as_array() {
        for (code, item) in (lo..=hi).zip(items) {
            if let Ok(bytes) = item.as_str() {
                map.insert(code, String::from_utf16_lossy(&utf16be(bytes)));
            }
        }
        return;
    }
    let Ok(bytes) = dst.as_str() else { return };
    let mut units = utf16be(bytes);
    let Some(&last) = units.last() else { return };
    for (offset, code) in (lo..=hi).enumerate() {
        if let Some(slot) = units.last_mut() {
            *slot = last.wrapping_add(offset as u16);
        }
        map.insert(code, String::from_utf16_lossy(&units));
    }
}

/// Adobe glyph name -> character: single letters, `uniXXXX`, `uXXXX[XX]`
/// and the common Latin names.
fn glyph_to_char(name: &str) -> Option<char> {
    let base = name.split('.').next().unwrap_or(name);
    if let Some(ch) = single_char(base).filter(char::is_ascii_alphabetic) {
        return Some(ch);
    }
    let hex = base
        .strip_prefix("uni")
        .filter(|h| h.len() == 4)
        .or_else(|| base.strip_prefix('u').filter(|h| (4..=6).contains(&h.len())));
    if let Some(hex) = hex {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    GLYPH_NAMES.iter().find(|(glyph, _)| *glyph == base).map(|&(_, ch)| ch)
}

#[rustfmt::skip]
const GLYPH_NAMES: &[(&str, char)] = &[
    ("space", ' '), ("exclam", '!'), ("quotedbl", '"'), ("numbersign", '#'), ("dollar", '$'),
    ("percent", '%'), ("ampersand", '&'), ("quotesingle", '\''), ("parenleft", '('),
    ("parenright", ')'), ("asterisk", '*'), ("plus", '+'), ("comma", ','), ("hyphen", '-'),
    ("period", '.'), ("slash", '/'), ("zero", '0'), ("one", '1'), ("two", '2'), ("three", '3'),
    ("four", '4'), ("five", '5'), ("six", '6'), ("seven", '7'), ("eight", '8'), ("nine", '9'),
    ("colon", ':'), ("semicolon", ';'), ("less", '<'), ("equal", '='), ("greater", '>'),
    ("question", '?'), ("at", '@'), ("bracketleft", '['), ("backslash", '\\'),
    ("bracketright", ']'), ("asciicircum", '^'), ("underscore", '_'), ("grave", '`'),
    ("braceleft", '{'), ("bar", '|'), ("braceright", '}'), ("asciitilde", '~'),
    ("quoteleft", '‘'), ("quoteright", '’'), ("quotedblleft", '“'), ("quotedblright", '”'),
    ("quotesinglbase", '‚'), ("quotedblbase", '„'), ("endash", '–'), ("emdash", '—'),
    ("bullet", '•'), ("ellipsis", '…'), ("dagger", '†'), ("daggerdbl", '‡'), ("trademark", '™'),
    ("copyright", '©'), ("registered", '®'), ("degree", '°'), ("fi", 'ﬁ'), ("fl", 'ﬂ'),
    ("Euro", '€'), ("sterling", '£'), ("yen", '¥'), ("cent", '¢'), ("section", '§'),
    ("paragraph", '¶'), ("periodcentered", '·'), ("minus", '−'), ("multiply", '×'),
    ("divide", '÷'), ("plusminus", '±'), ("guillemotleft", '«'), ("guillemotright", '»'),
    ("exclamdown", '¡'), ("questiondown", '¿'), ("nbspace", '\u{A0}'),
    ("Agrave", 'À'), ("Aacute", 'Á'), ("Acircumflex", 'Â'), ("Atilde", 'Ã'), ("Adieresis", 'Ä'),
    ("Aring", 'Å'), ("AE", 'Æ'), ("Ccedilla", 'Ç'), ("Egrave", 'È'), ("Eacute", 'É'),
    ("Ecircumflex", 'Ê'), ("Edieresis", 'Ë'), ("Igrave", 'Ì'), ("Iacute", 'Í'),
    ("Icircumflex", 'Î'), ("Idieresis", 'Ï'), ("Ntilde", 'Ñ'), ("Ograve", 'Ò'), ("Oacute", 'Ó'),
    ("Ocircumflex", 'Ô'), ("Otilde", 'Õ'), ("Odieresis", 'Ö'), ("Oslash", 'Ø'), ("Ugrave", 'Ù'),
    ("Uacute", 'Ú'), ("Ucircumflex", 'Û'), ("Udieresis", 'Ü'), ("Yacute", 'Ý'),
    ("germandbls", 'ß'), ("agrave", 'à'), ("aacute", 'á'), ("acircumflex", 'â'), ("atilde", 'ã'),
    ("adieresis", 'ä'), ("aring", 'å'), ("ae", 'æ'), ("ccedilla", 'ç'), ("egrave", 'è'),
    ("eacute", 'é'), ("ecircumflex", 'ê'), ("edieresis", 'ë'), ("igrave", 'ì'), ("iacute", 'í'),
    ("icircumflex", 'î'), ("idieresis", 'ï'), ("ntilde", 'ñ'), ("ograve", 'ò'), ("oacute", 'ó'),
    ("ocircumflex", 'ô'), ("otilde", 'õ'), ("odieresis", 'ö'), ("oslash", 'ø'), ("ugrave", 'ù'),
    ("uacute", 'ú'), ("ucircumflex", 'û'), ("udieresis", 'ü'), ("yacute", 'ý'), ("ydieresis", 'ÿ'),
];
