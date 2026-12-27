//! Simple name-keyed CFF1 fonts in a WinAnsi PDF font. Keep the original program's
//! outline and advance for every held glyph; embed only a permitted full local face.
use super::{Added, Embedded, Entry, MAX_NEW, ProgramKind, program_of, resolved, type1};
use crate::fallback::{font_dict, prove, refused};
use crate::local_fonts;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_fonts::{embedding, pdf::Metrics, win_ansi_byte};
use pdfcraft_model::Page;
use skrifa::raw::{
    FontRead, FontRef,
    model::pen::PathElement,
    ps::cff::{CffFontRef, Subfont},
    types::{GlyphId, Tag},
};
use std::collections::BTreeMap;

pub(super) type Names<'a> = BTreeMap<&'a str, GlyphId>;
pub(super) fn open(data: &[u8]) -> Option<CffFontRef<'_>> {
    let table = skrifa::raw::tables::cff::Cff::read(data.into()).ok()?;
    if table.names().count() != 1 || table.top_dicts().count() != 1 {
        return None;
    }
    let font = CffFontRef::new_cff(data, 0, None).ok()?;
    (!font.is_cid() && font.num_glyphs() <= 4096).then_some(font)
}
pub(super) fn names<'a>(font: &CffFontRef<'a>) -> Option<Names<'a>> {
    let charset = font.charset()?;
    let mut names = BTreeMap::new();
    for id in 0..font.num_glyphs() {
        let gid = GlyphId::new(id);
        let name = std::str::from_utf8(font.string(charset.string_id(gid).ok()?)?).ok()?;
        if names.insert(name, gid).is_some() {
            return None;
        }
    }
    Some(names)
}
/// The glyph names a program holds, also one `open` or `names` finds too irregular to extend.
pub(super) fn held(data: &[u8]) -> Option<std::collections::HashSet<Vec<u8>>> {
    let font = CffFontRef::new_cff(data, 0, None).ok().filter(|f| !f.is_cid())?;
    let charset = font.charset()?;
    Some((0..font.num_glyphs()).filter_map(|id| Some(font.string(charset.string_id(GlyphId::new(id)).ok()?)?.to_vec())).collect())
}
fn glyph(font: &CffFontRef, sub: &Subfont, gid: GlyphId) -> Option<(Vec<PathElement>, f32)> {
    let mut path = Vec::new();
    let width = font.draw(sub, gid, &[], None, &mut path).ok()??;
    (path.len() <= 100_000 && width.is_finite()).then_some((path, width))
}
fn same_fonts(a: &CffFontRef, b: &CffFontRef) -> Option<()> {
    if type1::face(a.metadata()?.name()?) != type1::face(b.metadata()?.name()?)
        || a.matrix() != b.matrix()
        || a.upem() != b.upem()
    {
        return None;
    }
    let (a_names, b_names) = (names(a)?, names(b)?);
    let (a_sub, b_sub) = (a.subfont(0, &[]).ok()?, b.subfont(0, &[]).ok()?);
    for (name, gid) in a_names {
        if glyph(a, &a_sub, gid)? != glyph(b, &b_sub, *b_names.get(name)?)? {
            return None;
        }
    }
    Some(())
}
pub(super) fn same_face(old: &[u8], new: &[u8]) -> Option<()> {
    same_fonts(&open(old)?, &open(new)?)
}

fn glyph_name(metrics: &Metrics, code: u8, name_buf: &mut [u8; 32]) -> Option<char> {
    let text = metrics.text_of(u32::from(code))?;
    let c = text.chars().next()?;
    (text.chars().eq([c])
        && win_ansi_byte(c) == Some(code)
        && read_fonts::ps::agl::char_to_name(c, name_buf).is_some())
    .then_some(c)
}

pub(super) fn plan(
    document: &Document,
    page: &Page,
    resource: &str,
    text: &str,
    desc: &Dict,
    entries: &[Entry],
) -> Result<Option<Embedded>, ErrorBody> {
    let font = font_dict(document, page, resource)?;
    if font.name(b"Encoding") != Some(b"WinAnsiEncoding")
        || desc.contains(b"FontFile")
        || desc.contains(b"FontFile2")
    {
        return Ok(None);
    }
    if !matches!(resolved(document, desc, b"FontFile3"), Some(Object::Stream(s)) if s.dict.name(b"Subtype") == Some(b"Type1C"))
    {
        return Ok(None);
    }
    let metrics = Metrics::from_dict(document, &font);
    let name = type1::face(&metrics.base_font);
    let full = match entries.iter().find(|e| e.postscript == name) {
        Some(entry) => local_fonts::read(entry),
        None => local_fonts::tex_otf(name),
    };
    let (Some(old), Some(full)) = (program_of(document, desc, b"FontFile3"), full) else {
        return Ok(None);
    };
    if FontRef::new(&full).is_ok_and(|font| !local_fonts::editable(&font))
    {
        return Err(refused(
            "source_font_license",
            "The original CFF font prohibits editable embedding; nothing was changed.",
        ));
    }
    if embedding::validate(&full).is_err() {
        return Ok(None);
    }
    let Some(program) = FontRef::new(&full)
        .ok()
        .and_then(|f| f.table_data(Tag::new(b"CFF ")))
        .map(|d| d.as_bytes().to_vec())
    else {
        return Ok(None);
    };
    let (Some(a), Some(b)) = (open(&old), open(&program)) else {
        return Ok(None);
    };
    // The widths below are read as thousandths of an em.
    if b.upem() != 1000 || same_fonts(&a, &b).is_none() {
        return Ok(None);
    }
    let (Some(a_names), Some(b_names), Ok(sub), Some(used)) = (
        names(&a),
        names(&b),
        b.subfont(0, &[]),
        type1::used_codes(document, page, resource),
    ) else {
        return Ok(None);
    };
    let mut charset = match resolved(document, desc, b"CharSet") {
        Some(Object::String(s)) => Some(s.bytes),
        None => None,
        _ => return Ok(None),
    };
    let mut buf = [0; 32];
    for code in 0..=255u8 {
        if used[usize::from(code)] {
            let Some(c) = glyph_name(&metrics, code, &mut buf) else {
                return Ok(None);
            };
            let Some(name) = read_fonts::ps::agl::char_to_name(c, &mut buf) else {
                return Ok(None);
            };
            if !a_names.contains_key(name) {
                return Ok(None);
            }
        }
    }
    let mut added: Vec<Added> = Vec::new();
    for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
        if added.iter().any(|a| a.c == c) || prove(document, page, resource, &c.to_string()).is_ok()
        {
            continue;
        }
        let Some(code) = win_ansi_byte(c) else {
            return Ok(None);
        };
        if glyph_name(&metrics, code, &mut buf) != Some(c) || used[usize::from(code)] {
            return Ok(None);
        }
        let Some(name) = read_fonts::ps::agl::char_to_name(c, &mut buf) else {
            return Ok(None);
        };
        let Some(gid) = b_names.get(name) else {
            return Ok(None);
        };
        let Some((_, width)) = glyph(&b, &sub, *gid) else {
            return Ok(None);
        };
        if width <= 0. || gid.to_u32() == 0 || added.len() >= MAX_NEW {
            return Ok(None);
        }
        if let Some(charset) = &mut charset
            && !charset.split(|b| *b == b'/').any(|n| n == name.as_bytes())
        {
            charset.push(b'/');
            charset.extend_from_slice(name.as_bytes());
        }
        added.push(Added {
            c,
            code: code.into(),
            name: name.to_owned(),
            width: f64::from(width),
            fresh: false,
        });
    }
    Ok((!added.is_empty()).then_some(Embedded {
        resource: resource.to_owned(),
        program,
        added,
        kind: ProgramKind::Cff(charset),
        builtin: Vec::new(),
    }))
}

/// Every glyph of the program by name, and the glyph names of its own encoding.
pub(super) fn drawn(program: &[u8]) -> Option<super::outline::Program> {
    let font = open(program)?;
    let (held, sub) = (names(&font)?, font.subfont(0, &[]).ok()?);
    let glyphs = held.iter().map(|(name, gid)| Some(((*name).to_owned(), glyph(&font, &sub, *gid)?))).collect::<Option<BTreeMap<_, _>>>()?;
    let by_glyph: BTreeMap<_, _> = held.iter().map(|(name, gid)| (*gid, *name)).collect();
    let codes = match font.encoding() {
        Some(encoding) => (0..=255u8).filter_map(|code| Some((code, by_glyph.get(&encoding.map(code)?).filter(|n| **n != ".notdef")?.to_string()))).collect(),
        None => Vec::new(),
    };
    Some((glyphs, codes, font.upem()))
}
