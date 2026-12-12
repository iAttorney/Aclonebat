//! Minimal PDF font model used by extraction and write-back.
//!
//! Provides code -> Unicode decoding (ToUnicode CMap, simple-font
//! `/Encoding` + `/Differences`), Unicode -> code encoding (the reverse of
//! the same maps) and glyph advance widths (`/Widths` or CID `/W`).

use std::sync::OnceLock;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use lopdf::content::Content;
use lopdf::{Dictionary, Document, Encoding, Object, ObjectId};

/// Fallback advance (fraction of the font size) when a font has no widths.
pub(crate) const ESTIMATED_ADVANCE: f32 = 0.55;

/// Largest bfrange expanded from a ToUnicode CMap.
const MAX_CMAP_RANGE: u32 = 0x1_0000;

#[derive(Debug)]
enum Widths {
    Simple {
        first_char: u32,
        widths: Vec<f32>,
        missing: f32,
    },
    Cid {
        map: BTreeMap<u32, f32>,
        default: f32,
    },
    Unknown,
}

/// Decoding/encoding/metrics for one font resource.
#[derive(Debug)]
pub(crate) struct FontInfo {
    /// Resource name (e.g. `F1`), used in error messages.
    pub(crate) name: String,
    /// Font was not found in the resources: decode as lossy UTF-8.
    unknown: bool,
    two_byte: bool,
    /// Byte code -> char for simple fonts (base encoding + Differences).
    simple_table: Option<[Option<char>; 256]>,
    to_unicode: BTreeMap<u32, String>,
    widths: Widths,
    /// Glyph-space -> text-space factor (0.001, or FontMatrix[0] for Type3).
    width_scale: f32,
    reverse: OnceLock<HashMap<char, u32>>,
}

impl FontInfo {
    /// A placeholder for font names missing from the resources.
    pub(crate) fn unknown(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            unknown: true,
            two_byte: false,
            simple_table: None,
            to_unicode: BTreeMap::new(),
            widths: Widths::Unknown,
            width_scale: 0.001,
            reverse: OnceLock::new(),
        }
    }

    pub(crate) fn load(doc: &Document, name: &str, font: &Dictionary) -> Self {
        let subtype = name_of(doc, font.get(b"Subtype").ok()).unwrap_or_default();
        let two_byte = subtype == "Type0";
        let mut to_unicode = font
            .get(b"ToUnicode")
            .ok()
            .and_then(|obj| deref(doc, obj).as_stream().ok())
            .and_then(|stream| stream.get_plain_content().ok())
            .map(|bytes| parse_to_unicode(&bytes))
            .unwrap_or_default();
        if two_byte
            && to_unicode.is_empty()
            && let Ok(Encoding::UnicodeMapEncoding(cmap)) = font.get_font_encoding(doc)
        {
            // lopdf's own parser as a fallback for CMaps our tokenizer rejects.
            for code in 0..=u16::MAX {
                if let Some(units) = cmap.get(code) {
                    to_unicode.insert(u32::from(code), String::from_utf16_lossy(&units));
                }
            }
        }
        let simple_table = (!two_byte).then(|| simple_encoding_table(doc, font, &subtype));
        let widths = if two_byte {
            cid_widths(doc, font)
        } else {
            simple_widths(doc, font)
        };
        let width_scale = if subtype == "Type3" {
            font.get(b"FontMatrix")
                .ok()
                .and_then(|obj| deref(doc, obj).as_array().ok())
                .and_then(|m| m.first())
                .and_then(|v| num(doc, v))
                .unwrap_or(0.001)
        } else {
            0.001
        };
        Self {
            name: name.to_owned(),
            unknown: false,
            two_byte,
            simple_table,
            to_unicode,
            widths,
            width_scale,
            reverse: OnceLock::new(),
        }
    }

    pub(crate) fn is_two_byte(&self) -> bool {
        self.two_byte
    }

    /// Splits a shown string into character codes.
    pub(crate) fn codes(&self, bytes: &[u8]) -> Vec<u32> {
        if self.two_byte {
            bytes
                .chunks(2)
                .map(|c| c.iter().fold(0u32, |acc, b| (acc << 8) | u32::from(*b)))
                .collect()
        } else {
            bytes.iter().map(|b| u32::from(*b)).collect()
        }
    }

    pub(crate) fn decode(&self, bytes: &[u8]) -> String {
        if self.unknown {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut out = String::new();
        for code in self.codes(bytes) {
            if let Some(text) = self.decode_code(code) {
                out.push_str(&text);
            } else if self.two_byte {
                out.push('\u{FFFD}');
            }
        }
        out
    }

    fn decode_code(&self, code: u32) -> Option<String> {
        if let Some(text) = self.to_unicode.get(&code) {
            return Some(text.clone());
        }
        let table = self.simple_table.as_ref()?;
        let ch = table.get(usize::try_from(code).ok()?).copied().flatten()?;
        Some(ch.to_string())
    }

    /// Advance of one code in text space per unit font size, if the font
    /// declares widths for it.
    pub(crate) fn advance(&self, code: u32) -> Option<f32> {
        let glyph_units = match &self.widths {
            Widths::Simple {
                first_char,
                widths,
                missing,
            } => code
                .checked_sub(*first_char)
                .and_then(|i| widths.get(i as usize).copied())
                .unwrap_or(*missing),
            Widths::Cid { map, default } => map.get(&code).copied().unwrap_or(*default),
            Widths::Unknown => return None,
        };
        Some(glyph_units * self.width_scale)
    }

    /// Encodes `text` into the font's byte codes, or returns the first
    /// character that the font cannot represent.
    pub(crate) fn encode(&self, text: &str) -> Result<Vec<u8>, char> {
        if self.unknown {
            return match text.chars().find(|c| !(c.is_ascii_graphic() || *c == ' ')) {
                Some(ch) => Err(ch),
                None => Ok(text.as_bytes().to_vec()),
            };
        }
        let reverse = self.reverse.get_or_init(|| self.build_reverse());
        let mut out = Vec::with_capacity(text.len() * 2);
        for ch in text.chars() {
            let code = *reverse.get(&ch).ok_or(ch)?;
            if self.two_byte {
                out.extend_from_slice(&[(code >> 8) as u8, code as u8]);
            } else {
                out.push(code as u8);
            }
        }
        Ok(out)
    }

    fn build_reverse(&self) -> HashMap<char, u32> {
        let mut reverse = HashMap::new();
        if self.two_byte {
            for (code, text) in &self.to_unicode {
                if let Some(ch) = single_char(text) {
                    reverse.entry(ch).or_insert(*code);
                }
            }
            return reverse;
        }
        for code in 0u32..256 {
            if let Widths::Simple {
                first_char, widths, ..
            } = &self.widths
                && !widths.is_empty()
                && (code < *first_char || code >= *first_char + widths.len() as u32)
            {
                // Outside the declared glyph range: the (subset) font
                // most likely has no glyph for this code.
                continue;
            }
            if let Some(ch) = self.decode_code(code).as_deref().and_then(single_char) {
                reverse.entry(ch).or_insert(code);
            }
        }
        reverse
    }
}

/// Horizontal advance (in unscaled text space) of one shown byte string.
///
/// Implements the PDF glyph-displacement formula
/// `(w0 * font_size + char_spacing + word_spacing) * h_scale`, where
/// `word_spacing` only applies to the single-byte space code.
pub(crate) fn string_advance(
    font: &FontInfo,
    bytes: &[u8],
    font_size: f32,
    char_spacing: f32,
    word_spacing: f32,
    h_scale: f32,
) -> f32 {
    let mut advance = 0.0;
    for code in font.codes(bytes) {
        let width = font.advance(code).unwrap_or(ESTIMATED_ADVANCE);
        let word = if code == 32 && !font.is_two_byte() {
            word_spacing
        } else {
            0.0
        };
        advance += (width * font_size + char_spacing + word) * h_scale;
    }
    advance
}

/// Horizontal advance (in unscaled text space) produced by one `TJ`
/// adjustment number: thousandths of an em, positive numbers tighten.
pub(crate) fn kern_advance(kern: f32, font_size: f32, h_scale: f32) -> f32 {
    -kern / 1000.0 * font_size * h_scale
}

/// Parsed indirect font resources for one document. Object IDs are local
/// to that document. Discard the cache if font resources are rewritten.
#[derive(Debug, Default)]
pub struct FontCache(HashMap<ObjectId, Arc<FontInfo>>);

/// Resolves font resource names to cached [`FontInfo`]s while interpreting a
/// page or rewriting its content stream.
pub(crate) struct FontResolver<'a> {
    doc: &'a Document,
    cache: &'a mut FontCache,
    // Direct dictionaries have no object ID. Their addresses are stable
    // only during this resolver's immutable borrow of the document.
    direct: HashMap<*const Dictionary, Arc<FontInfo>>,
}

impl<'a> FontResolver<'a> {
    pub(crate) fn new(doc: &'a Document, cache: &'a mut FontCache) -> Self {
        Self {
            doc,
            cache,
            direct: HashMap::new(),
        }
    }

    /// Looks up `/Font/<name>` in `resources`; returns `None` when the font is
    /// missing (callers then fall back to [`FontInfo::unknown`]).
    pub(crate) fn resolve(
        &mut self,
        resources: Option<&'a Dictionary>,
        name: &[u8],
    ) -> Option<Arc<FontInfo>> {
        let font_entries = resources?.get(b"Font").ok()?;
        let fonts = deref(self.doc, font_entries).as_dict().ok()?;
        let entry = fonts.get(name).ok()?;
        if let Object::Reference(id) = entry {
            if let Some(font) = self.cache.0.get(id) {
                return Some(Arc::clone(font));
            }
            let dict = self.doc.get_dictionary(*id).ok()?;
            let font = Arc::new(FontInfo::load(self.doc, &String::from_utf8_lossy(name), dict));
            self.cache.0.insert(*id, Arc::clone(&font));
            return Some(font);
        }
        let dict = entry.as_dict().ok()?;
        let font = self.direct.entry(std::ptr::from_ref(dict)).or_insert_with(|| {
            Arc::new(FontInfo::load(self.doc, &String::from_utf8_lossy(name), dict))
        });
        Some(Arc::clone(font))
    }
}

fn single_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    let ch = chars.next()?;
    chars.next().is_none().then_some(ch)
}

fn deref<'a>(doc: &'a Document, obj: &'a Object) -> &'a Object {
    doc.dereference(obj).map(|(_, o)| o).unwrap_or(obj)
}

fn num(doc: &Document, obj: &Object) -> Option<f32> {
    match deref(doc, obj) {
        Object::Integer(v) => Some(*v as f32),
        Object::Real(v) => Some(*v),
        _ => None,
    }
}

fn name_of(doc: &Document, obj: Option<&Object>) -> Option<String> {
    let name = deref(doc, obj?).as_name().ok()?;
    Some(String::from_utf8_lossy(name).into_owned())
}

/// Copies one of lopdf's built-in single-byte encodings (looked up by name).
fn base_encoding(doc: &Document, name: &str) -> Option<[Option<char>; 256]> {
    let mut probe = Dictionary::new();
    probe.set("Type", Object::Name(b"Font".to_vec()));
    probe.set("Encoding", Object::Name(name.as_bytes().to_vec()));
    match probe.get_font_encoding(doc).ok()? {
        Encoding::OneByteEncoding(table) => {
            let mut out = [None; 256];
            for (slot, unit) in out.iter_mut().zip(table.iter()) {
                *slot = unit.and_then(|u| char::from_u32(u32::from(u)));
            }
            Some(out)
        }
        _ => None,
    }
}

fn simple_encoding_table(doc: &Document, font: &Dictionary, subtype: &str) -> [Option<char>; 256] {
    let default_base = if subtype == "Type1" || subtype == "MMType1" {
        "StandardEncoding"
    } else {
        "WinAnsiEncoding"
    };
    let encoding = font.get(b"Encoding").ok().map(|obj| deref(doc, obj));
    let (base_name, differences) = match encoding {
        Some(Object::Name(name)) => (String::from_utf8_lossy(name).into_owned(), None),
        Some(Object::Dictionary(dict)) => (
            name_of(doc, dict.get(b"BaseEncoding").ok())
                .unwrap_or_else(|| default_base.to_owned()),
            dict.get(b"Differences")
                .ok()
                .and_then(|obj| deref(doc, obj).as_array().ok()),
        ),
        _ => (default_base.to_owned(), None),
    };
    let mut table = base_encoding(doc, &base_name)
        .or_else(|| base_encoding(doc, default_base))
        .unwrap_or([None; 256]);
    if let Some(differences) = differences {
        let mut code: usize = 0;
        for item in differences {
            match deref(doc, item) {
                Object::Integer(c) => code = usize::try_from(*c).unwrap_or(usize::MAX),
                Object::Name(glyph) => {
                    if let Some(slot) = table.get_mut(code) {
                        *slot = glyph_to_char(&String::from_utf8_lossy(glyph));
                    }
                    code = code.saturating_add(1);
                }
                _ => {}
            }
        }
    }
    table
}

fn simple_widths(doc: &Document, font: &Dictionary) -> Widths {
    let Some(widths) = font
        .get(b"Widths")
        .ok()
        .and_then(|obj| deref(doc, obj).as_array().ok())
    else {
        return Widths::Unknown;
    };
    let first_char = font
        .get(b"FirstChar")
        .ok()
        .and_then(|v| num(doc, v))
        .unwrap_or(0.0)
        .max(0.0) as u32;
    let missing = font
        .get(b"FontDescriptor")
        .ok()
        .and_then(|obj| deref(doc, obj).as_dict().ok())
        .and_then(|fd| fd.get(b"MissingWidth").ok())
        .and_then(|v| num(doc, v))
        .unwrap_or(0.0);
    Widths::Simple {
        first_char,
        widths: widths
            .iter()
            .map(|w| num(doc, w).unwrap_or(missing))
            .collect(),
        missing,
    }
}

fn cid_widths(doc: &Document, font: &Dictionary) -> Widths {
    let descendant = font
        .get(b"DescendantFonts")
        .ok()
        .and_then(|obj| deref(doc, obj).as_array().ok())
        .and_then(|arr| arr.first())
        .and_then(|obj| deref(doc, obj).as_dict().ok());
    let Some(descendant) = descendant else {
        return Widths::Cid {
            map: BTreeMap::new(),
            default: 1000.0,
        };
    };
    let default = descendant
        .get(b"DW")
        .ok()
        .and_then(|v| num(doc, v))
        .unwrap_or(1000.0);
    let mut map = BTreeMap::new();
    if let Some(w) = descendant
        .get(b"W")
        .ok()
        .and_then(|obj| deref(doc, obj).as_array().ok())
    {
        let mut i = 0;
        while i < w.len() {
            let Some(first) = num(doc, &w[i]) else {
                break;
            };
            let first = first.max(0.0) as u32;
            match w.get(i + 1).map(|obj| deref(doc, obj)) {
                Some(Object::Array(list)) => {
                    for (offset, width) in list.iter().enumerate() {
                        if let Some(width) = num(doc, width) {
                            map.insert(first + offset as u32, width);
                        }
                    }
                    i += 2;
                }
                Some(last) => {
                    let (Some(last), Some(width)) =
                        (num(doc, last), w.get(i + 2).and_then(|v| num(doc, v)))
                    else {
                        break;
                    };
                    let last = (last.max(0.0) as u32).min(first + MAX_CMAP_RANGE);
                    for code in first..=last {
                        map.insert(code, width);
                    }
                    i += 3;
                }
                None => break,
            }
        }
    }
    Widths::Cid { map, default }
}

/// Parses `bfchar`/`bfrange` sections of a ToUnicode CMap using lopdf's
/// content tokenizer (CMaps share PostScript-like operand/operator syntax).
fn parse_to_unicode(bytes: &[u8]) -> BTreeMap<u32, String> {
    let mut map = BTreeMap::new();
    let Ok(content) = Content::decode(bytes) else {
        return map;
    };
    for op in &content.operations {
        match op.operator.as_str() {
            "endbfchar" => {
                for pair in op.operands.as_chunks::<2>().0 {
                    if let (Ok(src), Ok(dst)) = (pair[0].as_str(), pair[1].as_str()) {
                        map.insert(be_code(src), utf16be(dst));
                    }
                }
            }
            "endbfrange" => {
                for triple in op.operands.as_chunks::<3>().0 {
                    let (Ok(lo), Ok(hi)) = (triple[0].as_str(), triple[1].as_str()) else {
                        continue;
                    };
                    let (lo, hi) = (be_code(lo), be_code(hi));
                    if hi < lo || hi - lo > MAX_CMAP_RANGE {
                        continue;
                    }
                    match &triple[2] {
                        Object::Array(items) => {
                            for (code, item) in (lo..=hi).zip(items) {
                                if let Ok(dst) = item.as_str() {
                                    map.insert(code, utf16be(dst));
                                }
                            }
                        }
                        other => {
                            let Ok(dst) = other.as_str() else { continue };
                            let mut units: Vec<u16> = dst
                                .as_chunks::<2>()
                                .0
                                .iter()
                                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                                .collect();
                            let Some(last) = units.last().copied() else {
                                continue;
                            };
                            for code in lo..=hi {
                                if let Some(slot) = units.last_mut() {
                                    *slot = last.wrapping_add((code - lo) as u16);
                                }
                                map.insert(code, String::from_utf16_lossy(&units));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    map
}

fn be_code(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .take(4)
        .fold(0u32, |acc, b| (acc << 8) | u32::from(*b))
}

fn utf16be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

/// Resolves an Adobe glyph name to a character (common Latin names plus the
/// `uniXXXX` / `uXXXX` conventions).
fn glyph_to_char(name: &str) -> Option<char> {
    let base = name.split('.').next().unwrap_or(name);
    let mut chars = base.chars();
    if let (Some(ch), None) = (chars.next(), chars.next())
        && ch.is_ascii_alphabetic()
    {
        return Some(ch);
    }
    if let Some(hex) = base.strip_prefix("uni").filter(|h| h.len() == 4) {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    if let Some(hex) = base
        .strip_prefix('u')
        .filter(|h| (4..=6).contains(&h.len()))
    {
        return u32::from_str_radix(hex, 16).ok().and_then(char::from_u32);
    }
    GLYPH_NAMES
        .iter()
        .find(|(glyph, _)| *glyph == base)
        .map(|(_, ch)| *ch)
}

const GLYPH_NAMES: &[(&str, char)] = &[
    ("space", ' '),
    ("exclam", '!'),
    ("quotedbl", '"'),
    ("numbersign", '#'),
    ("dollar", '$'),
    ("percent", '%'),
    ("ampersand", '&'),
    ("quotesingle", '\''),
    ("parenleft", '('),
    ("parenright", ')'),
    ("asterisk", '*'),
    ("plus", '+'),
    ("comma", ','),
    ("hyphen", '-'),
    ("period", '.'),
    ("slash", '/'),
    ("zero", '0'),
    ("one", '1'),
    ("two", '2'),
    ("three", '3'),
    ("four", '4'),
    ("five", '5'),
    ("six", '6'),
    ("seven", '7'),
    ("eight", '8'),
    ("nine", '9'),
    ("colon", ':'),
    ("semicolon", ';'),
    ("less", '<'),
    ("equal", '='),
    ("greater", '>'),
    ("question", '?'),
    ("at", '@'),
    ("bracketleft", '['),
    ("backslash", '\\'),
    ("bracketright", ']'),
    ("asciicircum", '^'),
    ("underscore", '_'),
    ("grave", '`'),
    ("braceleft", '{'),
    ("bar", '|'),
    ("braceright", '}'),
    ("asciitilde", '~'),
    ("quoteleft", '\u{2018}'),
    ("quoteright", '\u{2019}'),
    ("quotedblleft", '\u{201C}'),
    ("quotedblright", '\u{201D}'),
    ("quotesinglbase", '\u{201A}'),
    ("quotedblbase", '\u{201E}'),
    ("endash", '\u{2013}'),
    ("emdash", '\u{2014}'),
    ("bullet", '\u{2022}'),
    ("ellipsis", '\u{2026}'),
    ("dagger", '\u{2020}'),
    ("daggerdbl", '\u{2021}'),
    ("trademark", '\u{2122}'),
    ("copyright", '\u{00A9}'),
    ("registered", '\u{00AE}'),
    ("degree", '\u{00B0}'),
    ("fi", '\u{FB01}'),
    ("fl", '\u{FB02}'),
    ("Euro", '\u{20AC}'),
    ("sterling", '\u{00A3}'),
    ("yen", '\u{00A5}'),
    ("cent", '\u{00A2}'),
    ("section", '\u{00A7}'),
    ("paragraph", '\u{00B6}'),
    ("periodcentered", '\u{00B7}'),
    ("minus", '\u{2212}'),
    ("multiply", '\u{00D7}'),
    ("divide", '\u{00F7}'),
    ("plusminus", '\u{00B1}'),
    ("guillemotleft", '\u{00AB}'),
    ("guillemotright", '\u{00BB}'),
    ("exclamdown", '\u{00A1}'),
    ("questiondown", '\u{00BF}'),
    ("nbspace", '\u{00A0}'),
    ("Agrave", 'À'),
    ("Aacute", 'Á'),
    ("Acircumflex", 'Â'),
    ("Atilde", 'Ã'),
    ("Adieresis", 'Ä'),
    ("Aring", 'Å'),
    ("AE", 'Æ'),
    ("Ccedilla", 'Ç'),
    ("Egrave", 'È'),
    ("Eacute", 'É'),
    ("Ecircumflex", 'Ê'),
    ("Edieresis", 'Ë'),
    ("Igrave", 'Ì'),
    ("Iacute", 'Í'),
    ("Icircumflex", 'Î'),
    ("Idieresis", 'Ï'),
    ("Ntilde", 'Ñ'),
    ("Ograve", 'Ò'),
    ("Oacute", 'Ó'),
    ("Ocircumflex", 'Ô'),
    ("Otilde", 'Õ'),
    ("Odieresis", 'Ö'),
    ("Oslash", 'Ø'),
    ("Ugrave", 'Ù'),
    ("Uacute", 'Ú'),
    ("Ucircumflex", 'Û'),
    ("Udieresis", 'Ü'),
    ("Yacute", 'Ý'),
    ("germandbls", 'ß'),
    ("agrave", 'à'),
    ("aacute", 'á'),
    ("acircumflex", 'â'),
    ("atilde", 'ã'),
    ("adieresis", 'ä'),
    ("aring", 'å'),
    ("ae", 'æ'),
    ("ccedilla", 'ç'),
    ("egrave", 'è'),
    ("eacute", 'é'),
    ("ecircumflex", 'ê'),
    ("edieresis", 'ë'),
    ("igrave", 'ì'),
    ("iacute", 'í'),
    ("icircumflex", 'î'),
    ("idieresis", 'ï'),
    ("ntilde", 'ñ'),
    ("ograve", 'ò'),
    ("oacute", 'ó'),
    ("ocircumflex", 'ô'),
    ("otilde", 'õ'),
    ("odieresis", 'ö'),
    ("oslash", 'ø'),
    ("ugrave", 'ù'),
    ("uacute", 'ú'),
    ("ucircumflex", 'û'),
    ("udieresis", 'ü'),
    ("yacute", 'ý'),
    ("ydieresis", 'ÿ'),
];

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    #[test]
    fn differences_override_base_encoding_and_round_trip() {
        let doc = Document::with_version("1.5");
        let font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "Encoding" => dictionary! {
                "BaseEncoding" => "WinAnsiEncoding",
                "Differences" => vec![65.into(), Object::Name(b"eacute".to_vec())],
            },
        };
        let info = FontInfo::load(&doc, "F1", &font);
        assert_eq!(info.decode(b"AB"), "éB");
        assert_eq!(info.encode("éB"), Ok(vec![65, 66]));
        assert_eq!(info.encode("\u{4E2D}"), Err('\u{4E2D}'));
    }

    #[test]
    fn widths_and_spacing_drive_the_advance() {
        let doc = Document::with_version("1.5");
        // Advances 500 and 250 -> 0.5 em and 0.25 em at size 10.
        let font = dictionary! {
            "Type" => "Font",
            "Subtype" => "Type1",
            "Encoding" => "WinAnsiEncoding",
            "FirstChar" => 65,
            "Widths" => vec![500.into(), 250.into()],
        };
        let info = FontInfo::load(&doc, "F1", &font);
        assert_eq!(info.advance(65), Some(0.5));
        // Code 67 is outside /Widths: falls back to MissingWidth (0).
        assert_eq!(info.advance(67), Some(0.0));
        assert_eq!(string_advance(&info, b"AB", 10.0, 0.0, 0.0, 1.0), 7.5);
        // Character spacing adds to every glyph, word spacing to spaces only.
        assert_eq!(string_advance(&info, b"A B", 10.0, 1.0, 2.0, 1.0), 12.5);
        // Horizontal scaling scales the whole displacement.
        assert_eq!(string_advance(&info, b"AB", 10.0, 0.0, 0.0, 0.5), 3.75);
        assert_eq!(kern_advance(-250.0, 10.0, 1.0), 2.5);
    }

    #[test]
    fn to_unicode_parser_handles_bfchar_and_bfrange() {
        let cmap = b"1 begincodespacerange <0000> <FFFF> endcodespacerange
2 beginbfchar <0001> <0041> <0002> <00E9> endbfchar
1 beginbfrange <0010> <0012> <0061> endbfrange";
        let map = parse_to_unicode(cmap);
        assert_eq!(map.get(&1).map(String::as_str), Some("A"));
        assert_eq!(map.get(&2).map(String::as_str), Some("é"));
        assert_eq!(map.get(&0x12).map(String::as_str), Some("c"));
    }
}
