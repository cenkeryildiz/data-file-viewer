//! The Type 0 profile: a CIDFontType2 subset under Identity-H with CID = GID. Glyphs come from the same
//! donor machinery as the simple TrueType profile; the new codes are the appended glyph ids.
use super::*;

pub(super) fn descendant(document: &Document, font: &Dict) -> Option<Dict> {
    match resolved(document, font, b"DescendantFonts")? {
        Object::Array(a) if a.len() == 1 => document.dict(&a[0]),
        _ => None,
    }
}

/// The CIDFont with a /W entry for each added code; every earlier entry is kept.
pub(super) fn widened(document: &Document, face: &Dict, added: &[Added]) -> Option<Dict> {
    let mut widths = match resolved(document, face, b"W") {
        Some(Object::Array(w)) => w,
        None => Vec::new(),
        _ => return None,
    };
    for a in added {
        widths.push(Object::Int(a.code.into()));
        widths.push(Object::Array(vec![Object::Real((a.width * 100.).round() / 100.)]));
    }
    let mut face = face.clone();
    face.set(b"W".to_vec(), Object::Array(widths));
    Some(face)
}

/// As `super::readback`, plus: each new code is the glyph the new program maps its character to. The
/// old program's own cmap is left out of the comparison, since a CIDFont is never read through it.
pub(super) fn readback(original: &[u8], extended: &[u8], added: &[Added]) -> bool {
    let Some(mut tables) = split(original) else { return false };
    tables.remove(b"cmap");
    let Ok(font) = FontRef::new(extended) else { return false };
    super::readback(&join(&mut tables), extended, added)
        && added.iter().all(|a| font.charmap().map(a.c).is_some_and(|g| g.to_u32() == u32::from(a.code)))
}

// shortcut: CID = GID TrueType only. A CIDToGIDMap stream, an embedded CMap, or CID-keyed CFF
// (CIDFontType0C) keeps `missing_glyph`; widen when such a document needs new characters.
pub(super) fn plan(
    document: &Document,
    resource: &str,
    text: &str,
    font: &Dict,
    entries: &[Entry],
    limit: f64,
) -> Result<Option<Embedded>, ErrorBody> {
    if font.name(b"Encoding") != Some(b"Identity-H") || !matches!(resolved(document, font, b"ToUnicode"), Some(Object::Stream(_))) {
        return Ok(None);
    }
    let Some(face) = descendant(document, font) else { return Ok(None); };
    let identity = match resolved(document, &face, b"CIDToGIDMap") {
        None => true,
        Some(Object::Name(n)) => n == b"Identity",
        _ => false,
    };
    if face.name(b"Subtype") != Some(b"CIDFontType2") || !identity {
        return Ok(None);
    }
    let metrics = Metrics::from_dict(document, font);
    let mut missing = Vec::new();
    for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
        if !missing.contains(&c) && metrics.encode(&c.to_string()).is_none() {
            missing.push(c);
        }
    }
    if missing.is_empty() {
        return Ok(None);
    }
    let original = super::installed(entries, &metrics.base_font);
    if original.is_some_and(|e| e.restricted) {
        return Err(refused(
            "source_font_license",
            "The original font's embedding permissions prohibit extending its subset; nothing was changed.",
        )
        .detail("font", serde_json::json!(metrics.base_font)));
    }
    let Some(subset) = descriptor(document, &face).and_then(|d| program_of(document, &d, b"FontFile2")) else {
        return Ok(None);
    };
    // Such subsets often carry no cmap: state the one the PDF declares (code = CID = GID), which is
    // also what the original face is then compared against.
    let Some(mut tables) = split(&subset) else { return Ok(None); };
    let Some(count) = glyph_count(&tables) else { return Ok(None); };
    let mut pairs = BTreeMap::new();
    for gid in 1..u16::try_from(count).unwrap_or(u16::MAX) {
        let Some(meaning) = metrics.text_of(gid.into()) else { continue };
        let mut chars = meaning.chars();
        if let (Some(c), None) = (chars.next(), chars.next()) {
            pairs.entry(u32::from(c)).or_insert(gid);
        }
    }
    tables.insert(*b"cmap", cmap(&pairs));
    let mapped = join(&mut tables);
    let from_original = original
        .and_then(local_fonts::read)
        .filter(|full| embedding::validate(full).is_ok())
        .and_then(|full| extend_program(&mapped, &full, &missing, false));
    let built = match from_original {
        Some(built) => built,
        None => {
            let name = crate::fallback::plain_name(&metrics.base_font);
            if crate::fallback::math_name(&name) {
                return Ok(None);
            }
            let class = crate::fallback::want(document, &face, &metrics, &name);
            match donor_program(&mapped, &crate::fallback::family(&metrics.base_font), class, &missing, entries, limit)? {
                Some(built) => built,
                None => return Ok(None),
            }
        }
    };
    let (program, widths) = built;
    let Ok(extended) = FontRef::new(&program) else { return Ok(None); };
    let mut added = Vec::new();
    for (c, width) in missing.into_iter().zip(widths) {
        let code = extended.charmap().map(c).and_then(|g| u16::try_from(g.to_u32()).ok());
        // A code /ToUnicode already explains must not change its meaning.
        let Some(code) = code.filter(|g| *g != 0 && metrics.text_of(u32::from(*g)).is_none()) else {
            return Ok(None);
        };
        added.push(Added { c, code, name: String::new(), width, fresh: true });
    }
    Ok(readback(&subset, &program, &added).then_some(Embedded {
        resource: resource.to_owned(),
        program,
        added,
        kind: ProgramKind::Cid,
        builtin: Vec::new(),
    }))
}
