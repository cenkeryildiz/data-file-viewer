//! Simple embedded Type1 fonts with a built-in encoding (pdfTeX). Only original,
//! licensed local programs whose existing outlines and code meanings match are accepted.
use super::{Added, Embedded, MAX_NEW, resolved};
use crate::fallback::{font_dict, prove, refused};
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object, PdfString};
use pdfcraft_fonts::pdf::Metrics;
use pdfcraft_model::Page;
use skrifa::raw::{model::pen::PathElement, ps::type1::Type1Font};
use std::{collections::{BTreeMap, HashSet}, path::PathBuf};

#[derive(Debug, Clone)]
pub(super) struct Type1Data {
    pub lengths: [usize; 3],
    pub charset: Option<Vec<u8>>,
}

pub(super) fn face(name: &str) -> &str {
    name.split_once('+')
        .filter(|(p, _)| p.len() == 6 && p.bytes().all(|b| b.is_ascii_uppercase()))
        .map_or(name, |(_, n)| n)
}

fn find_source(name: &str) -> Option<Vec<u8>> {
    if name.is_empty()
        || name.len() > 80
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let mut dirs: Vec<PathBuf> = std::env::var_os("DFV_FONT_DIRS")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    if std::env::var_os("DFV_FONT_DIRS").is_none() {
        dirs.extend(crate::local_fonts::tex_font_dirs(
            "fonts/type1/public/amsfonts/cm",
        ));
    }
    let file = format!("{}.pfb", name.to_ascii_lowercase());
    dirs.into_iter().find_map(|dir| {
        let path = dir.join(&file);
        let meta = path.metadata().ok()?;
        (meta.is_file() && meta.len() <= 16 << 20)
            .then(|| std::fs::read(path).ok())
            .flatten()
    })
}

/// The PDF stream holds the segments without their PFB record headers.
fn segments(bytes: &[u8]) -> Option<(Vec<u8>, [usize; 3])> {
    let mut at = 0usize;
    let mut lengths = [0; 3];
    let mut raw = Vec::with_capacity(bytes.len());
    for (i, kind) in [1, 2, 1].into_iter().enumerate() {
        if bytes.get(at..at + 2)? != [0x80, kind] {
            return None;
        }
        let size = u32::from_le_bytes(bytes.get(at + 2..at + 6)?.try_into().ok()?) as usize;
        at += 6;
        let end = at.checked_add(size)?;
        raw.extend(bytes.get(at..end)?);
        lengths[i] = size;
        at = end;
    }
    (bytes.get(at..)? == [0x80, 3]).then_some((raw, lengths))
}

fn glyph(font: &Type1Font, gid: skrifa::raw::types::GlyphId) -> Option<(Vec<PathElement>, f32)> {
    let mut path = Vec::new();
    let width = font.draw(gid, None, &mut path).ok()??;
    (path.len() <= 100_000 && width.is_finite()).then_some((path, width))
}

pub(super) fn same_face(old: &[u8], new: &[u8]) -> Option<()> {
    same_fonts(&Type1Font::new(old).ok()?, &Type1Font::new(new).ok()?)
}

fn same_fonts(a: &Type1Font, b: &Type1Font) -> Option<()> {
    if face(a.name()?) != face(b.name()?)
        || a.upem() != b.upem()
        || a.matrix() != b.matrix()
        || a.num_glyphs() > 4096
        || b.num_glyphs() > 4096
    {
        return None;
    }
    let names: BTreeMap<_, _> = b.glyph_names().map(|(gid, name)| (name, gid)).collect();
    for (gid, name) in a.glyph_names() {
        if glyph(a, gid)? != glyph(b, *names.get(name)?)? {
            return None;
        }
    }
    let (ae, be) = (a.encoding()?, b.encoding()?);
    for code in 0..=255u8 {
        if let Some(name) = ae.glyph_name(code).filter(|n| *n != ".notdef") {
            if be.glyph_name(code) != Some(name) {
                return None;
            }
        }
    }
    Some(())
}

// A page may use several subsets of different faces; only this resource's
// own bytes constrain the new program. Forms need a separate ownership proof.
pub(super) fn used_codes(document: &Document, page: &Page, resource: &str) -> Option<[bool; 256]> {
    let pieces = crate::text_edit::pieces(document, page, None).ok()?;
    if pieces.parse().ops.iter().any(|op| op.is("Do")) {
        return None;
    }
    page_codes(document, page, resource)
}

/// The codes the page's own content draws with this resource; what its forms draw is not read.
pub(crate) fn page_codes(document: &Document, page: &Page, resource: &str) -> Option<[bool; 256]> {
    let pieces = crate::text_edit::pieces(document, page, None).ok()?;
    let parsed = pieces.parse();
    let mut font = None;
    let mut stack = Vec::new();
    let mut used = [false; 256];
    for op in &parsed.ops {
        if op.is("q") {
            stack.push(font);
        }
        if op.is("Q") {
            font = stack.pop()?;
        }
        if op.is("Tf") {
            let Some(Object::Name(name)) = op.operands.first() else {
                return None;
            };
            font = Some(name.as_slice());
        }
        if (op.is("Tj") || op.is("TJ") || op.is("'") || op.is("\"")) && font? == resource.as_bytes()
        {
            let mut mark = |object: &Object| {
                if let Object::String(s) = object {
                    for code in &s.bytes {
                        used[usize::from(*code)] = true;
                    }
                }
            };
            for object in &op.operands {
                match object {
                    Object::Array(items) => items.iter().for_each(&mut mark),
                    other => mark(other),
                }
            }
        }
    }
    Some(used)
}

pub(super) fn plan(
    document: &Document,
    page: &Page,
    resource: &str,
    text: &str,
    desc: &Dict,
) -> Result<Option<Embedded>, ErrorBody> {
    let font = font_dict(document, page, resource)?;
    if font.contains(b"Encoding")
        || !font.contains(b"ToUnicode")
        || desc.contains(b"FontFile2")
        || desc.contains(b"FontFile3")
    {
        return Ok(None);
    }
    let Some(Object::String(set)) = resolved(document, desc, b"CharSet") else {
        return Ok(None);
    };
    let Some(old) = super::program_of(document, desc, b"FontFile") else {
        return Ok(None);
    };
    let metrics = Metrics::from_dict(document, &font);
    let Some(source) = find_source(face(&metrics.base_font)) else {
        return Ok(None);
    };
    let Some((program, lengths)) = segments(&source) else {
        return Ok(None);
    };
    // The full unmodified original is embedded. Only sources with an explicit OFL notice are accepted.
    if !program[..lengths[0]]
        .windows(b"SIL Open Font License".len())
        .any(|w| w == b"SIL Open Font License")
    {
        return Err(refused(
            "source_font_license",
            "The Type1 source does not declare supported embedding permissions; nothing was changed.",
        ));
    }
    let (Ok(a), Ok(b)) = (Type1Font::new(&old), Type1Font::new(&program)) else {
        return Ok(None);
    };
    if b.upem() != 1000 || same_fonts(&a, &b).is_none() || b.name() != Some(face(&metrics.base_font)) {
        return Ok(None);
    }
    let (Some(ae), Some(be)) = (a.encoding(), b.encoding()) else {
        return Ok(None);
    };
    let Some(used) = used_codes(document, page, resource) else {
        return Ok(None);
    };
    for code in 0..=255u8 {
        if ae.glyph_name(code).is_none_or(|n| n == ".notdef")
            && be.glyph_name(code).is_some_and(|n| n != ".notdef")
            && used[usize::from(code)]
        {
            return Ok(None);
        }
    }
    let mut charset = set.bytes;
    let mut added: Vec<Added> = Vec::new();
    for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
        if added.iter().any(|a| a.c == c) || prove(document, page, resource, &c.to_string()).is_ok()
        {
            continue;
        }
        let Some(code) = (0..=255u8).find(|code| {
            metrics
                .text_of(u32::from(*code))
                .is_some_and(|t| t.chars().eq([c]))
                && be
                    .glyph_name(*code)
                    .is_some_and(|n| read_fonts::ps::agl::name_to_char(n) == Some(c))
        }) else {
            return Ok(None);
        };
        let (Some(name), Some(gid)) = (be.glyph_name(code), be.map(code)) else {
            return Ok(None);
        };
        let Some((_, width)) = glyph(&b, gid) else {
            return Ok(None);
        };
        if added.len() >= MAX_NEW || width <= 0. || gid.to_u32() == 0 {
            return Ok(None);
        }
        if !charset.split(|b| *b == b'/').any(|n| n == name.as_bytes()) {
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
        kind: super::ProgramKind::Type1(Type1Data { lengths, charset: Some(charset) }),
        builtin: Vec::new(),
    }))
}

impl Type1Data {
    pub(super) fn set_descriptor(&self, desc: &mut Dict) {
        if let Some(charset) = &self.charset {
            desc.set(
                b"CharSet".to_vec(),
                Object::String(PdfString {
                    bytes: charset.clone(),
                    hex: false,
                }),
            );
        }
    }
}

pub(super) fn names(program: &[u8]) -> Option<HashSet<Vec<u8>>> {
    Some(Type1Font::new(program).ok()?.glyph_names().map(|(_, name)| name.as_bytes().to_vec()).collect())
}

/// Every glyph of the program by name, and the glyph names of its own encoding.
pub(super) fn drawn(program: &[u8]) -> Option<super::outline::Program> {
    let font = Type1Font::new(program).ok()?;
    if font.num_glyphs() > 4096 {
        return None;
    }
    let glyphs = font.glyph_names().map(|(gid, name)| Some((name.to_owned(), glyph(&font, gid)?))).collect::<Option<BTreeMap<_, _>>>()?;
    let encoding = font.encoding()?;
    let names = (0..=255u8).filter_map(|code| Some((code, encoding.glyph_name(code).filter(|n| glyphs.contains_key(*n) && *n != ".notdef")?.to_owned()))).collect();
    Some((glyphs, names, font.upem()))
}
