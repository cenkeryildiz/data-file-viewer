//! Encoding widening for line replacement (`pdf_fonts.extend_encoding`): a non-embedded standard
//! text font in WinAnsi has no code for Turkish letters such as s-cedilla, so the page gets its own
//! copy of the font whose /Encoding adds /Differences, whose /Widths cover the new codes and whose
//! /ToUnicode names them. The original font object, every other resource and all existing codes
//! keep their meaning; a later edit may widen the page's copy again.
//! Word names the same faces as TrueType and lists a width only for the letters a document used: the letters typed
//! get their width too.
use crate::extend_tables::{GLYPHS, WIDTHS};
use crate::fallback::{font_dict, fonts, refused};
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_fonts::{Std14, pdf::Metrics};
use pdfcraft_model::Page;

/// WinAnsi leaves these codes undefined; control codes follow, as in `free_codes`.
pub(crate) const FREE: [u8; 6] = [0x7F, 0x81, 0x8D, 0x8F, 0x90, 0x9D];
type Added = (char, u8, &'static str);
/// The twelve text faces in `Std14` order.
const FACES: [Std14; 12] = [
    Std14::Helvetica, Std14::HelveticaBold, Std14::HelveticaOblique, Std14::HelveticaBoldOblique,
    Std14::TimesRoman, Std14::TimesBold, Std14::TimesItalic, Std14::TimesBoldItalic,
    Std14::Courier, Std14::CourierBold, Std14::CourierOblique, Std14::CourierBoldOblique,
];

#[derive(Debug, Clone)]
pub struct Extension {
    resource: String,
    /// Letters an earlier widening of this page's font already added (kept exactly).
    prior: Vec<Added>,
    assigned: Vec<Added>,
    /// WinAnsi letters whose width the font leaves at 0 or out of its list.
    filled: Vec<(char, u8)>,
    face: usize,
    /// An embedded TrueType subset extended from its full local font instead.
    embedded: Option<crate::subset_extend::Embedded>,
}

fn glyph(c: char) -> Option<(usize, &'static str)> {
    GLYPHS
        .iter()
        .position(|(u, _)| *u == c as u32)
        .map(|i| (i, GLYPHS[i].1))
}
pub(crate) fn used(document: &Document, page: &Page, code: u8) -> bool {
    let has = |o: &Object| matches!(o, Object::String(s) if s.bytes.contains(&code));
    crate::text_edit::pieces(document, page, None).is_ok_and(|pieces| {
        pieces.parse().ops.iter().any(|op| {
            op.operands.iter().any(|o| match o {
                Object::Array(a) => a.iter().any(has),
                other => has(other),
            })
        })
    })
}
pub(crate) fn resolved(document: &Document, font: &Dict, key: &[u8]) -> Option<Object> {
    font.get(key).map(|v| (*document.resolve(v)).clone())
}

/// A TrueType face Word names without embedding it, whose every listed width is the standard face's own: the
/// widths of its other letters are then known too (Arial Narrow and other relatives differ).
fn word_font(document: &Document, font: &Dict, face: Std14) -> bool {
    let plain = font.get(b"FontDescriptor").and_then(|v| document.dict(v)).is_some_and(|d| {
        !d.contains(b"FontFile") && !d.contains(b"FontFile2") && !d.contains(b"FontFile3") && d.int(b"Flags").is_some_and(|f| f & 32 != 0 && f & 4 == 0)
    });
    let first = font.int(b"FirstChar").and_then(|n| u8::try_from(n).ok());
    let (true, Some(Object::Array(widths)), Some(first)) = (plain && font.name(b"Subtype") == Some(b"TrueType"), resolved(document, font, b"Widths"), first) else {
        return false;
    };
    let mut listed = (first..=126).zip(&widths).filter_map(|(code, w)| w.as_f64().filter(|w| *w > 0.).map(|w| (code, w))).peekable();
    listed.peek().is_some() && listed.all(|(code, w)| (w - face.width(code)).abs() <= 2.)
}

impl Extension {
    /// `Ok(None)` when this font or text is outside the supported profile (the caller then keeps
    /// its `missing_glyph` refusal).
    // shortcut: only plain named-WinAnsi standard fonts, or this module's own earlier widening of
    // one; widen further when a real document needs embedded or differently encoded fonts.
    pub fn plan(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
    ) -> Result<Option<Self>, ErrorBody> {
        if let Some(embedded) =
            crate::subset_extend::Embedded::plan(document, page, resource, text, crate::local_fonts::system())?
        {
            return Ok(Some(Self::of(resource, embedded)));
        }
        let font = font_dict(document, page, resource)?;
        let base = String::from_utf8_lossy(font.name(b"BaseFont").unwrap_or(b"")).into_owned();
        let face = Std14::from_base_font(&base)
            .map(|f| f as usize)
            .filter(|f| *f < 12);
        let (prior, fresh) = match resolved(document, &font, b"Encoding") {
            Some(Object::Name(n)) if n == b"WinAnsiEncoding" => (Vec::new(), true),
            Some(Object::Dict(d)) if d.name(b"BaseEncoding") == Some(b"WinAnsiEncoding") => {
                (Self::earlier(document, &font, &d), false)
            }
            _ => return Ok(None),
        };
        let own_work = fresh != (font.contains(b"Widths") || font.contains(b"ToUnicode"));
        let (true, Some(face)) = (
            (font.name(b"Subtype") == Some(b"Type1") && !font.contains(b"FontDescriptor") && own_work
                || face.is_some_and(|f| word_font(document, &font, FACES[f])) && fresh != font.contains(b"ToUnicode"))
                && (fresh || !prior.is_empty()),
            face,
        ) else {
            return Ok(None);
        };
        let metrics = Metrics::from_dict(document, &font);
        let mut missing = Vec::new();
        for c in text.chars() {
            if !missing.contains(&c) && metrics.encode(&c.to_string()).is_none() {
                missing.push(c);
            }
        }
        let mut spare = FREE
            .into_iter()
            .chain((1u8..32).filter(|c| !matches!(c, 9 | 10 | 13)))
            .filter(|c| !prior.iter().any(|p| p.1 == *c) && !used(document, page, *c));
        let (mut assigned, mut filled) = (Vec::new(), Vec::new());
        for c in missing {
            if font.contains(b"Widths")
                && let Some(code) = pdfcraft_fonts::win_ansi_byte(c)
            {
                // A code already drawn at no width stands where its neighbours expect it.
                if FACES[face].width(code) <= 0. || used(document, page, code) {
                    return Ok(None);
                }
                filled.push((c, code));
                continue;
            }
            let (Some((_, name)), Some(code)) = (glyph(c), spare.next()) else {
                return Ok(None);
            };
            assigned.push((c, code, name));
        }
        // A document that parts its words another way (no-break spaces) lists no width for the plain space either.
        if (!assigned.is_empty() || !filled.is_empty())
            && font.contains(b"Widths")
            && text.contains(' ')
            && metrics.width(32) <= 0.
            && !used(document, page, 32)
        {
            filled.push((' ', 32));
        }
        Ok((!assigned.is_empty() || !filled.is_empty()).then(|| Self {
            resource: resource.to_owned(),
            prior,
            assigned,
            filled,
            face,
            embedded: None,
        }))
    }

    fn of(resource: &str, embedded: crate::subset_extend::Embedded) -> Self {
        Self { resource: resource.to_owned(), prior: Vec::new(), assigned: Vec::new(), filled: Vec::new(), face: 0, embedded: Some(embedded) }
    }
    /// The letters `text` lacks from the installed family `face`, though it looks different: for an offer, never unasked.
    pub fn near(document: &Document, page: &Page, resource: &str, text: &str, face: &str) -> Result<Option<Self>, ErrorBody> {
        let entries = crate::local_fonts::system().iter().filter(|e| e.family == face).cloned().collect::<Vec<_>>();
        let found = crate::subset_extend::Embedded::plan_within(document, page, resource, text, &entries, crate::subset_extend::NEAR)?;
        Ok(found.map(|e| Self::of(resource, e)))
    }

    /// The letters this module added before, or empty when the font is anyone else's work.
    fn earlier(document: &Document, font: &Dict, encoding: &Dict) -> Vec<Added> {
        let Some(Object::Array(items)) = resolved(document, encoding, b"Differences") else {
            return Vec::new();
        };
        let mut prior = Vec::new();
        for pair in items.chunks(2) {
            let [Object::Int(code), Object::Name(name)] = pair else {
                return Vec::new();
            };
            let found = GLYPHS.iter().find(|(_, g)| g.as_bytes() == name.as_slice());
            let (Some(&(u, glyph)), Ok(code)) = (found, u8::try_from(*code)) else {
                return Vec::new();
            };
            prior.push((char::from_u32(u).unwrap_or('\u{fffd}'), code, glyph));
        }
        let same = Self {
            resource: String::new(),
            prior: Vec::new(),
            assigned: prior.clone(),
            filled: Vec::new(),
            face: 0,
            embedded: None,
        };
        let map = match resolved(document, font, b"ToUnicode") {
            Some(Object::Stream(s)) => s.decoded().ok(),
            _ => None,
        };
        if map.is_some_and(|m| m == same.cmap()) && font.int(b"LastChar") == Some(255) {
            prior
        } else {
            Vec::new()
        }
    }

    fn all(&self) -> Vec<Added> {
        self.prior.iter().chain(&self.assigned).copied().collect()
    }

    pub fn chars(&self) -> Vec<char> {
        if let Some(embedded) = &self.embedded {
            return embedded.chars();
        }
        self.assigned.iter().map(|(c, _, _)| *c).chain(self.filled.iter().map(|(c, _)| *c)).collect()
    }

    /// The font as it must look once widened: also the check's expectation.
    fn widened(&self, document: &Document, font: &Dict) -> Dict {
        let mut font = font.clone();
        let all = self.all();
        let differences = all
            .iter()
            .flat_map(|(_, code, name)| [Object::Int(i64::from(*code)), Object::name(name)])
            .collect();
        let mut encoding = Dict::new();
        encoding.set(b"Type".to_vec(), Object::name("Encoding"));
        encoding.set(b"BaseEncoding".to_vec(), Object::name("WinAnsiEncoding"));
        encoding.set(b"Differences".to_vec(), Object::Array(differences));
        // Existing codes keep exactly the advance the reader already used for them.
        let std = Metrics::from_dict(document, &font);
        let old_first = font.int(b"FirstChar").and_then(|n| u8::try_from(n).ok());
        let old_widths = match resolved(document, &font, b"Widths") {
            Some(Object::Array(w)) => w,
            _ => Vec::new(),
        };
        // Codes outside the old list were drawn at this width: a space often is one of them.
        let unlisted = font.get(b"FontDescriptor").and_then(|v| document.dict(v)).and_then(|d| d.get(b"MissingWidth").and_then(Object::as_f64)).unwrap_or(0.);
        let first = all.iter().map(|a| a.1).min().unwrap_or(32).min(32);
        let widths = (first..=255u8)
            .map(|code| {
                Object::Int(match all.iter().find(|a| a.1 == code) {
                    Some((c, _, _)) => {
                        glyph(*c).map_or(0, |(i, _)| i64::from(WIDTHS[self.face][i]))
                    }
                    None if self.filled.iter().any(|f| f.1 == code) => FACES[self.face].width(code).round() as i64,
                    None if old_widths.is_empty() => {
                        (std.width(u32::from(code)) * 1000.).round() as i64
                    }
                    None => old_first
                        .and_then(|f| code.checked_sub(f))
                        .and_then(|i| old_widths.get(usize::from(i)))
                        .and_then(Object::as_f64)
                        .unwrap_or(unlisted)
                        .round() as i64,
                })
            })
            .collect();
        if !all.is_empty() {
            font.set(b"Encoding".to_vec(), Object::Dict(encoding));
        }
        font.set(b"FirstChar".to_vec(), Object::Int(i64::from(first)));
        font.set(b"LastChar".to_vec(), Object::Int(255));
        font.set(b"Widths".to_vec(), Object::Array(widths));
        font.remove(b"ToUnicode");
        font
    }

    /// A /ToUnicode for the added codes only: the viewer's glyph names are the AGL ones, while the
    /// readers here take the meaning from this map.
    fn cmap(&self) -> Vec<u8> {
        let all = self.all();
        let mut out = String::from(
            "/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n/CMapName /Adobe-Identity-UCS def /CMapType 2 def\n1 begincodespacerange <00> <FF> endcodespacerange\n",
        );
        out += &format!("{} beginbfchar\n", all.len());
        for (c, code, _) in &all {
            out += &format!("<{code:02X}> <{:04X}>\n", *c as u32);
        }
        out += "endbfchar\nendcmap CMapName currentdict /CMap defineresource pop end end\n";
        out.into_bytes()
    }

    /// Give the page its own widened copy of the font under the same resource name.
    pub fn install(&self, document: &mut Document, page: &Page) -> Result<(), ErrorBody> {
        if let Some(embedded) = &self.embedded {
            return embedded.install(document, page);
        }
        let unavailable = || {
            refused(
                "source_font_unavailable",
                "The source font could not be widened safely; nothing was changed.",
            )
        };
        let font = font_dict(document, page, &self.resource)?;
        let mut widened = self.widened(document, &font);
        if !self.all().is_empty() {
            let map = document.add(Object::Stream(Stream::flate(Dict::new(), &self.cmap())));
            widened.set(b"ToUnicode".to_vec(), Object::Ref(map));
        }
        let object = document.add(Object::Dict(widened));
        let mut resources = page
            .dict
            .get(b"Resources")
            .and_then(|v| document.dict(v))
            .ok_or_else(unavailable)?;
        let mut all = fonts(document, page)?;
        all.set(self.resource.as_bytes().to_vec(), Object::Ref(object));
        resources.set(b"Font".to_vec(), Object::Dict(all));
        document
            .update_dict(page.obj, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources))
            })
            .map_err(|_| unavailable())
    }

    /// Only this page's one font entry may differ, and only by exactly the planned widening.
    pub fn preserved(&self, before: &Document, a: &Page, after: &Document, b: &Page) -> bool {
        if let Some(embedded) = &self.embedded {
            return embedded.preserved(before, a, after, b);
        }
        let (Some(mut left), Some(mut right)) = (
            crate::fallback::resource_snapshot(before, a),
            crate::fallback::resource_snapshot(after, b),
        ) else {
            return false;
        };
        let (Some(Object::Dict(mut old)), Some(Object::Dict(mut new))) =
            (left.remove(b"Font"), right.remove(b"Font"))
        else {
            return false;
        };
        let key = self.resource.as_bytes();
        let (Some(was), Some(mut now)) = (
            old.remove(key).and_then(|v| before.dict(&v)),
            new.remove(key).and_then(|v| after.dict(&v)),
        ) else {
            return false;
        };
        let map = match resolved(after, &now, b"ToUnicode") {
            Some(Object::Stream(s)) => s.decoded().ok(),
            _ => None,
        };
        now.remove(b"ToUnicode");
        left == right
            && old == new
            && map == (!self.all().is_empty()).then(|| self.cmap())
            && self.widened(before, &was) == now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page in a face as Word writes it: widths only for the letters of "abc".
    fn word_page(base: &str, a: i64) -> (Document, Page) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., 300.).unwrap();
        let mut descriptor = Dict::new();
        descriptor.set(b"Type".to_vec(), Object::name("FontDescriptor"));
        descriptor.set(b"Flags".to_vec(), Object::Int(32));
        let mut font = Dict::new();
        for (key, name) in [("Type", "Font"), ("Subtype", "TrueType"), ("BaseFont", base), ("Encoding", "WinAnsiEncoding")] {
            font.set(key.as_bytes().to_vec(), Object::name(name));
        }
        font.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        font.set(b"FirstChar".to_vec(), Object::Int(97));
        font.set(b"LastChar".to_vec(), Object::Int(99));
        font.set(b"Widths".to_vec(), Object::Array([a, 0, 444].map(Object::Int).to_vec()));
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::Dict(font));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        document.update_dict(page, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        (document, page)
    }

    #[test]
    fn letters_word_lists_no_width_for_are_typed_in_its_own_font() {
        let (mut document, _) = word_page("Times New Roman", 444);
        // Letters WinAnsi has, then one it lacks, then another of the first kind in the font widened before.
        for (text, widths) in [("b€Q", vec![500., 500., 722.]), ("ağ", vec![444., 500.]), ("ağö", vec![444., 500., 500.])] {
            let page = pdfcraft_model::pages(&document).remove(0);
            assert_eq!(crate::fallback::prove(&document, &page, "F1", text).err().unwrap().reason, "missing_glyph");
            let plan = Extension::plan(&document, &page, "F1", text).unwrap().unwrap();
            let before = document.clone();
            plan.install(&mut document, &page).unwrap();
            let after = pdfcraft_model::pages(&document).remove(0);
            assert!(plan.preserved(&before, &page, &document, &after));
            let metrics = crate::fallback::prove(&document, &after, "F1", text).unwrap();
            let codes = metrics.encode(text).unwrap();
            assert_eq!(codes.iter().map(|c| (metrics.width(u32::from(*c)) * 1000.).round()).collect::<Vec<_>>(), widths);
        }
    }

    #[test]
    fn the_space_between_new_words_gets_its_width_too() {
        let (mut document, page) = word_page("Times New Roman", 444);
        Extension::plan(&document, &page, "F1", "a Q").unwrap().unwrap().install(&mut document, &page).unwrap();
        let after = pdfcraft_model::pages(&document).remove(0);
        let metrics = crate::fallback::prove(&document, &after, "F1", "a Q").unwrap();
        assert_eq!((metrics.width(32) * 1000.).round(), 250.);
    }

    #[test]
    fn a_space_the_font_does_not_list_keeps_its_missing_width() {
        let (mut document, page) = word_page("Times New Roman", 444);
        let mut font = font_dict(&document, &page, "F1").unwrap();
        let mut descriptor = font.get(b"FontDescriptor").and_then(|v| document.dict(v)).unwrap();
        descriptor.set(b"MissingWidth".to_vec(), Object::Int(250));
        font.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        let (mut fonts, mut resources) = (Dict::new(), Dict::new());
        fonts.set(b"F1".to_vec(), Object::Dict(font));
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        document.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        Extension::plan(&document, &page, "F1", "a b").unwrap().unwrap().install(&mut document, &page).unwrap();
        let after = pdfcraft_model::pages(&document).remove(0);
        let metrics = Metrics::from_dict(&document, &font_dict(&document, &after, "F1").unwrap());
        assert_eq!([32, 97, 98].map(|c| (metrics.width(c) * 1000.).round()), [250., 444., 500.]);
    }

    #[test]
    fn a_face_with_other_widths_is_not_taken_for_the_standard_one() {
        let (document, page) = word_page("Times New Roman Condensed", 380);
        assert!(Extension::plan(&document, &page, "F1", "bQ").unwrap().is_none());
    }
}
