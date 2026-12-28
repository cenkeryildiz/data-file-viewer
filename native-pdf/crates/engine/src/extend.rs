//! Encoding widening for line replacement (`pdf_fonts.extend_encoding`): a non-embedded standard
//! text font in WinAnsi has no code for Turkish letters such as s-cedilla, so the page gets its own
//! copy of the font whose /Encoding adds /Differences, whose /Widths cover the new codes and whose
//! /ToUnicode names them. The original font object, every other resource and all existing codes
//! keep their meaning; a later edit may widen the page's copy again.
//! Word names the same faces as TrueType and lists a width only for the letters a document used: the letters typed
//! get their width too. A Word face with no standard twin takes the widths from the installed face of its name, once every
//! width the font lists is that face's own.
use crate::extend_tables::{GLYPHS, WIDTHS};
use crate::fallback::{font_dict, fonts, refused};
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_fonts::{Std14, pdf::Metrics};
use pdfcraft_model::Page;

/// WinAnsi leaves these codes undefined; control codes follow, as in `free_codes`.
pub(crate) const FREE: [u8; 6] = [0x7F, 0x81, 0x8D, 0x8F, 0x90, 0x9D];
type Added = (char, u8, String);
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
    /// A standard font without WinAnsi codes: its own encoding stays, the new letters follow it.
    foreign: bool,
    /// WinAnsi letters whose width the font leaves at 0 or out of its list.
    filled: Vec<(char, u8)>,
    face: usize,
    /// Widths of the new codes read from the installed face; empty where the standard face gives them.
    measured: Vec<(u8, i64)>,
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
/// Which codes the page draws in this font; when its content does not tell the fonts apart, in any font.
pub(crate) fn drawn_codes(document: &Document, page: &Page, resource: &str) -> impl Fn(u8) -> bool {
    let own = crate::subset_extend::page_codes(document, page, resource);
    move |code| own.as_ref().map_or_else(|| used(document, page, code), |own| own[usize::from(code)])
}
/// The standard face's own advance of `c`, or `None` for a character it is not known to have.
fn advance(face: usize, c: char) -> Option<i64> {
    let listed = || glyph(c).map(|(i, _)| i64::from(WIDTHS[face][i]));
    pdfcraft_fonts::win_ansi_byte(c).map(|b| FACES[face].width(b).round() as i64).filter(|w| *w > 0).or_else(listed)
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
    // Word also lists a filler width for control codes, which draw nothing.
    let mut listed = (first..=126).zip(&widths).filter(|(code, _)| *code >= 32).filter_map(|(code, w)| w.as_f64().filter(|w| *w > 0.).map(|w| (code, w))).peekable();
    listed.peek().is_some() && listed.all(|(code, w)| (w - face.width(code)).abs() <= 2.)
}

/// The advance, in thousandths, of a letter in the installed face a Word font names without embedding it.
type Advances = Box<dyn Fn(char) -> Option<i64>>;

/// That face, only when at least ten widths the font lists are all its own: the widths of its other letters are then known.
fn installed_word_font(document: &Document, font: &Dict, entries: &[crate::local_fonts::Entry]) -> Option<Advances> {
    use skrifa::{MetadataProvider, instance::{LocationRef, Size}, raw::TableProvider};
    let plain = font.get(b"FontDescriptor").and_then(|v| document.dict(v)).is_some_and(|d| {
        !d.contains(b"FontFile") && !d.contains(b"FontFile2") && !d.contains(b"FontFile3") && d.int(b"Flags").is_some_and(|f| f & 32 != 0 && f & 4 == 0)
    });
    let first = font.int(b"FirstChar").and_then(|n| u8::try_from(n).ok())?;
    let Some(Object::Array(widths)) = resolved(document, font, b"Widths").filter(|_| plain && font.name(b"Subtype") == Some(b"TrueType")) else {
        return None;
    };
    let base = String::from_utf8_lossy(font.name(b"BaseFont")?).into_owned();
    let entry = crate::subset_extend::installed(entries, &base).filter(|e| !e.restricted)?;
    let bytes = crate::local_fonts::read(entry)?;
    let advance: Advances = Box::new(move |c| {
        let face = skrifa::FontRef::new(&bytes).ok()?;
        let upem = f64::from(face.head().ok()?.units_per_em());
        let units = face.glyph_metrics(Size::unscaled(), LocationRef::default()).advance_width(face.charmap().map(c)?)?;
        Some((f64::from(units) * 1000. / upem).round() as i64)
    });
    let listed = (first..=126).zip(&widths).filter(|(code, _)| *code >= 32).filter_map(|(code, w)| w.as_f64().filter(|w| *w > 0.).map(|w| (code, w))).collect::<Vec<_>>();
    (listed.len() >= 10 && listed.iter().all(|(code, w)| advance(char::from(*code)).is_some_and(|a| (w - a as f64).abs() <= 2.))).then_some(advance)
}

/// The Adobe name of a letter, as viewers look it up in the standard faces.
fn letter_name(c: char) -> Option<String> {
    let listed = glyph(c).map(|(_, name)| name.to_owned());
    listed.or_else(|| read_fonts::ps::agl::char_to_name(c, &mut [0; 32]).map(str::to_owned))
}

impl Extension {
    /// `Ok(None)` when this font or text is outside the supported profile (the caller then keeps
    /// its `missing_glyph` refusal).
    // shortcut: besides embedded subsets, only plain named-WinAnsi standard or installed-face fonts, or this module's own
    // earlier widening of one; widen further when a real document needs differently encoded ones.
    pub fn plan(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
    ) -> Result<Option<Self>, ErrorBody> {
        Self::plan_with(document, page, resource, text, crate::local_fonts::system())
    }
    /// `plan` with the local faces given.
    pub fn plan_with(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
        entries: &[crate::local_fonts::Entry],
    ) -> Result<Option<Self>, ErrorBody> {
        if let Some(embedded) = crate::subset_extend::Embedded::plan(document, page, resource, text, entries)? {
            return Ok(Some(Self::of(resource, embedded)));
        }
        let font = font_dict(document, page, resource)?;
        let base = String::from_utf8_lossy(font.name(b"BaseFont").unwrap_or(b"")).into_owned();
        let face = Std14::from_base_font(&base)
            .map(|f| f as usize)
            .filter(|f| *f < 12);
        let drawn = drawn_codes(document, page, resource);
        if let Some(face) = face
            && let Some(plan) = Self::foreign(document, &font, resource, text, face, &drawn)
        {
            return Ok(plan);
        }
        let (prior, fresh) = match resolved(document, &font, b"Encoding") {
            Some(Object::Name(n)) if n == b"WinAnsiEncoding" => (Vec::new(), true),
            Some(Object::Dict(d)) if d.name(b"BaseEncoding") == Some(b"WinAnsiEncoding") => {
                (Self::earlier(document, &font, &d), false)
            }
            _ => return Ok(None),
        };
        let own_work = fresh != (font.contains(b"Widths") || font.contains(b"ToUnicode"));
        let standard = face.is_some_and(|f| {
            font.name(b"Subtype") == Some(b"Type1") && !font.contains(b"FontDescriptor") && own_work
                || word_font(document, &font, FACES[f]) && fresh != font.contains(b"ToUnicode")
        });
        let installed = (!standard && fresh != font.contains(b"ToUnicode")).then(|| installed_word_font(document, &font, entries)).flatten();
        if !(standard || installed.is_some()) || !(fresh || !prior.is_empty()) {
            return Ok(None);
        }
        let face = face.unwrap_or(0);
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
            .filter(|c| !prior.iter().any(|p| p.1 == *c) && !drawn(*c));
        let (mut assigned, mut filled, mut measured) = (Vec::new(), Vec::new(), Vec::new());
        for c in missing {
            if font.contains(b"Widths")
                && let Some(code) = pdfcraft_fonts::win_ansi_byte(c)
            {
                // A code already drawn at no width stands where its neighbours expect it.
                let width = installed.as_ref().map_or_else(|| Some(FACES[face].width(code).round() as i64), |of| of(c));
                let Some(width) = width.filter(|w| *w > 0 && !drawn(code)) else {
                    return Ok(None);
                };
                if installed.is_some() {
                    measured.push((code, width));
                }
                filled.push((c, code));
                continue;
            }
            let (Some((_, name)), Some(code)) = (glyph(c), spare.next()) else {
                return Ok(None);
            };
            if let Some(of) = &installed {
                let Some(width) = of(c) else { return Ok(None) };
                measured.push((code, width));
            }
            assigned.push((c, code, name.to_owned()));
        }
        // A document that parts its words another way (no-break spaces) lists no width for the plain space either.
        if (!assigned.is_empty() || !filled.is_empty())
            && font.contains(b"Widths")
            && text.contains(' ')
            && metrics.width(32) <= 0.
            && !drawn(32)
        {
            filled.push((' ', 32));
            if let Some(of) = &installed {
                let Some(width) = of(' ') else { return Ok(None) };
                measured.push((32, width));
            }
        }
        Ok((!assigned.is_empty() || !filled.is_empty()).then(|| Self {
            resource: resource.to_owned(),
            prior,
            assigned,
            foreign: false,
            filled,
            face,
            measured,
            embedded: None,
        }))
    }

    /// New letters for a standard font (named only, no descriptor) with the built-in encoding or a list of its own.
    /// `None` when the font is of another kind, `Some(None)` when its letters cannot be added safely.
    fn foreign(document: &Document, font: &Dict, resource: &str, text: &str, face: usize, drawn: &impl Fn(u8) -> bool) -> Option<Option<Self>> {
        let own = match resolved(document, font, b"Encoding") {
            None => true,
            Some(Object::Dict(d)) => d.name(b"BaseEncoding").is_none_or(|b| b == b"StandardEncoding" || b == b"WinAnsiEncoding" && Self::earlier(document, font, &d).is_empty()),
            _ => false,
        };
        if !own || font.name(b"Subtype") != Some(b"Type1") || font.contains(b"FontDescriptor") {
            return None;
        }
        let metrics = Metrics::from_dict(document, font);
        let mut this = Self { resource: resource.to_owned(), prior: Vec::new(), assigned: Vec::new(), foreign: true, filled: Vec::new(), face, measured: Vec::new(), embedded: None };
        if let Some(Object::Stream(map)) = resolved(document, font, b"ToUnicode") {
            this.prior = Self::added_before(&map.decoded().ok()?)?;
            if map.decoded().ok()? != this.cmap() {
                return None;
            }
        }
        // Text already on the page keeps its place only where the width of each drawn code is certain.
        if !font.contains(b"Widths") && (0..=255u8).any(|code| drawn(code) && this.standing(&metrics, code).is_none()) {
            return Some(None);
        }
        let mut spare = FREE
            .into_iter()
            .chain(128..=255)
            .chain((1u8..32).filter(|c| !matches!(c, 9 | 10 | 13)))
            .filter(|c| metrics.text_of(u32::from(*c)).is_none() && !drawn(*c));
        for c in text.chars() {
            if metrics.encode(c.encode_utf8(&mut [0; 4])).is_some() || this.assigned.iter().any(|a| a.0 == c) {
                continue;
            }
            let (Some(name), Some(_), Some(code)) = (letter_name(c), advance(face, c), spare.next()) else { return Some(None) };
            this.assigned.push((c, code, name));
        }
        Some((!this.assigned.is_empty()).then_some(this))
    }
    /// The letters named by a /ToUnicode that `cmap` wrote.
    fn added_before(map: &[u8]) -> Option<Vec<Added>> {
        let map = std::str::from_utf8(map).ok()?;
        let rows = map.split_once("beginbfchar\n")?.1.split_once("endbfchar")?.0;
        rows.lines()
            .map(|row| {
                let (code, meaning) = row.strip_prefix('<')?.strip_suffix('>')?.split_once("> <")?;
                let c = char::from_u32(u32::from_str_radix(meaning, 16).ok()?)?;
                Some((c, u8::from_str_radix(code, 16).ok()?, letter_name(c)?))
            })
            .collect()
    }
    /// The width a code of the unwidened standard font is drawn at.
    fn standing(&self, metrics: &Metrics, code: u8) -> Option<i64> {
        let text = metrics.text_of(u32::from(code))?;
        let mut chars = text.chars();
        let c = chars.next().filter(|_| chars.next().is_none())?;
        advance(self.face, c)
    }
    /// `widened` for a `foreign` font.
    fn widened_foreign(&self, document: &Document, font: &Dict) -> Dict {
        let metrics = Metrics::from_dict(document, font);
        let mut encoding = match resolved(document, font, b"Encoding") {
            Some(Object::Dict(d)) => d,
            _ => Dict::new(),
        };
        let mut differences = match resolved(document, &encoding, b"Differences") {
            Some(Object::Array(items)) => items,
            _ => Vec::new(),
        };
        differences.extend(self.assigned.iter().flat_map(|(_, code, name)| [Object::Int(i64::from(*code)), Object::name(name)]));
        encoding.set(b"Type".to_vec(), Object::name("Encoding"));
        encoding.set(b"Differences".to_vec(), Object::Array(differences));
        let listed = font.contains(b"Widths");
        let widths = (0..=255u8)
            .map(|code| {
                let new = self.assigned.iter().find(|a| a.1 == code).and_then(|a| advance(self.face, a.0));
                let stood = || if listed { None } else { self.standing(&metrics, code) };
                Object::Int(new.or_else(stood).unwrap_or_else(|| (metrics.width(u32::from(code)) * 1000.).round() as i64))
            })
            .collect();
        let mut font = font.clone();
        font.set(b"Encoding".to_vec(), Object::Dict(encoding));
        font.set(b"FirstChar".to_vec(), Object::Int(0));
        font.set(b"LastChar".to_vec(), Object::Int(255));
        font.set(b"Widths".to_vec(), Object::Array(widths));
        font.remove(b"ToUnicode");
        font
    }

    fn of(resource: &str, embedded: crate::subset_extend::Embedded) -> Self {
        Self { resource: resource.to_owned(), prior: Vec::new(), assigned: Vec::new(), foreign: false, filled: Vec::new(), face: 0, measured: Vec::new(), embedded: Some(embedded) }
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
            prior.push((char::from_u32(u).unwrap_or('\u{fffd}'), code, glyph.to_owned()));
        }
        let same = Self {
            resource: String::new(),
            prior: Vec::new(),
            assigned: prior.clone(),
            foreign: false,
            filled: Vec::new(),
            face: 0,
            measured: Vec::new(),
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
        self.prior.iter().chain(&self.assigned).cloned().collect()
    }

    pub fn chars(&self) -> Vec<char> {
        if let Some(embedded) = &self.embedded {
            return embedded.chars();
        }
        self.assigned.iter().map(|(c, _, _)| *c).chain(self.filled.iter().map(|(c, _)| *c)).collect()
    }

    /// The font as it must look once widened: also the check's expectation.
    fn widened(&self, document: &Document, font: &Dict) -> Dict {
        if self.foreign {
            return self.widened_foreign(document, font);
        }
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
                if let Some((_, width)) = self.measured.iter().find(|m| m.0 == code) {
                    return Object::Int(*width);
                }
                // Letters added earlier from an installed face stay at the widths the font lists for them.
                Object::Int(match all.iter().find(|a| a.1 == code).filter(|_| self.measured.is_empty()) {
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
    fn a_word_face_without_a_standard_twin_takes_the_installed_faces_widths() {
        use crate::subset_extend::fixtures::{Dir, INTER};
        use skrifa::{MetadataProvider, raw::TableProvider};
        let face = skrifa::FontRef::new(INTER).unwrap();
        let upem = f64::from(face.head().unwrap().units_per_em());
        let of = |c: char| {
            let gid = face.charmap().map(c).unwrap();
            f64::from(face.glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default()).advance_width(gid).unwrap()) * 1000. / upem
        };
        let dir = Dir::new("word-face");
        dir.put("Inter.ttf", INTER);
        let entries = crate::local_fonts::scan(std::slice::from_ref(&dir.0));
        for (off, widened) in [(0., true), (40., false)] {
            let (mut document, page) = word_page("Times New Roman", 444);
            let mut font = font_dict(&document, &page, "F1").unwrap();
            font.set(b"BaseFont".to_vec(), Object::name(&entries[0].postscript));
            font.set(b"LastChar".to_vec(), Object::Int(108));
            font.set(b"Widths".to_vec(), Object::Array(('a'..='l').map(|c| Object::Real(of(c) + off)).collect()));
            let fonts = Dict::from_iter([(b"F1".to_vec(), Object::Dict(font))]);
            let resources = Dict::from_iter([(b"Font".to_vec(), Object::Dict(fonts))]);
            document.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
            let page = pdfcraft_model::pages(&document).remove(0);
            let plan = Extension::plan_with(&document, &page, "F1", "a9ğ", &entries).unwrap();
            assert_eq!(plan.is_some(), widened);
            let Some(plan) = plan else { continue };
            let before = document.clone();
            plan.install(&mut document, &page).unwrap();
            let after = pdfcraft_model::pages(&document).remove(0);
            assert!(plan.preserved(&before, &page, &document, &after));
            let metrics = crate::fallback::prove(&document, &after, "F1", "a9ğ").unwrap();
            for (c, code) in "a9ğ".chars().zip(metrics.encode("a9ğ").unwrap()) {
                assert!((metrics.width(u32::from(code)) * 1000. - of(c)).abs() <= 0.5);
            }
        }
    }

    /// The page's font F1 with `keys` set (or removed) and `content` drawn.
    fn changed(document: &mut Document, keys: &[(&str, Option<Object>)], content: &[u8]) -> Page {
        let page = pdfcraft_model::pages(document).remove(0);
        let mut font = font_dict(document, &page, "F1").unwrap();
        for (key, value) in keys {
            match value {
                Some(value) => font.set(key.as_bytes().to_vec(), value.clone()),
                None => drop(font.remove(key.as_bytes())),
            }
        }
        let other = Dict::from_iter([(b"Type".to_vec(), Object::name("Font")), (b"Subtype".to_vec(), Object::name("Type0"))]);
        let fonts = Dict::from_iter([(b"F1".to_vec(), Object::Dict(font)), (b"F2".to_vec(), Object::Dict(other))]);
        let resources = Dict::from_iter([(b"Font".to_vec(), Object::Dict(fonts))]);
        let stream = document.add(Object::Stream(Stream::flate(Dict::new(), content)));
        document
            .update_dict(page.obj, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources));
                d.set(b"Contents".to_vec(), Object::Ref(stream));
            })
            .unwrap();
        pdfcraft_model::pages(document).remove(0)
    }

    #[test]
    fn a_code_only_another_font_draws_is_free() {
        let (mut document, _) = word_page("Times New Roman", 444);
        let page = changed(&mut document, &[], b"BT /F1 12 Tf (ac) Tj /F2 12 Tf (\x01Q) Tj ET");
        assert!(Extension::plan(&document, &page, "F1", "aQ").unwrap().is_some());
        let page = changed(&mut document, &[], b"BT /F1 12 Tf (acQ) Tj ET");
        assert!(Extension::plan(&document, &page, "F1", "aQ").unwrap().is_none());
    }

    #[test]
    fn filler_widths_of_control_codes_say_nothing_about_the_face() {
        let (mut document, _) = word_page("Times New Roman", 444);
        let widths = (0..=99).map(|code| Object::Int(match code { 0..=31 => 778, 97 | 99 => 444, 98 => 500, _ => 0 })).collect();
        let page = changed(&mut document, &[("FirstChar", Some(Object::Int(0))), ("Widths", Some(Object::Array(widths)))], b"BT /F1 12 Tf (abc) Tj ET");
        assert!(Extension::plan(&document, &page, "F1", "bQ").unwrap().is_some());
    }

    #[test]
    fn a_standard_font_with_its_own_encoding_takes_letters_and_keeps_its_codes() {
        let own = |first: i64, name: &str| {
            Object::Dict(Dict::from_iter([
                (b"Type".to_vec(), Object::name("Encoding")),
                (b"Differences".to_vec(), Object::Array(vec![Object::Int(first), Object::name(name)])),
            ]))
        };
        for encoding in [None, Some(own(2, "Zcaron"))] {
            let (mut document, _) = word_page("Times-Roman", 444);
            let plain = [("Subtype", Some(Object::name("Type1"))), ("FontDescriptor", None), ("FirstChar", None), ("LastChar", None), ("Widths", None), ("Encoding", encoding)];
            let mut page = changed(&mut document, &plain, b"BT /F1 12 Tf (abc') Tj ET");
            let old = Metrics::from_dict(&document, &font_dict(&document, &page, "F1").unwrap());
            // The second letter goes into the font widened for the first.
            for text in ["ağ", "ğ€"] {
                let plan = Extension::plan(&document, &page, "F1", text).unwrap().unwrap();
                let before = document.clone();
                plan.install(&mut document, &page).unwrap();
                let after = pdfcraft_model::pages(&document).remove(0);
                assert!(plan.preserved(&before, &page, &document, &after));
                crate::fallback::prove(&document, &after, "F1", text).unwrap();
                page = after;
            }
            let new = Metrics::from_dict(&document, &font_dict(&document, &page, "F1").unwrap());
            for code in *b"abcxyzABC.," {
                assert_eq!(old.text_of(code.into()), new.text_of(code.into()));
                assert!((old.width(code.into()) - new.width(code.into())).abs() < 0.0006, "{code}");
            }
            // Code 39 is the curly apostrophe here: it is drawn 333 wide, though the reader takes the straight one's 180.
            assert_eq!((new.text_of(39).as_deref(), (new.width(39) * 1000.).round()), (Some("\u{2019}"), 333.));
            let code = new.encode("ğ€").unwrap();
            assert_eq!(code.iter().map(|c| (new.width(u32::from(*c)) * 1000.).round()).collect::<Vec<_>>(), [500., 500.]);
        }
    }

    #[test]
    fn a_standard_font_drawing_an_unknown_code_is_left_alone() {
        let (mut document, _) = word_page("Times-Roman", 444);
        let plain = [("Subtype", Some(Object::name("Type1"))), ("FontDescriptor", None), ("FirstChar", None), ("LastChar", None), ("Widths", None), ("Encoding", None)];
        let page = changed(&mut document, &plain, b"BT /F1 12 Tf (abc\x01) Tj ET");
        assert!(Extension::plan(&document, &page, "F1", "ağ").unwrap().is_none());
    }

    #[test]
    fn a_face_with_other_widths_is_not_taken_for_the_standard_one() {
        let (document, page) = word_page("Times New Roman Condensed", 380);
        assert!(Extension::plan(&document, &page, "F1", "bQ").unwrap().is_none());
    }
}
