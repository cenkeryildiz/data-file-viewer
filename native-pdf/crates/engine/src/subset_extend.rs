//! Extension of an embedded simple TrueType subset with glyphs of its full local font
//! (`pdf_fonts.extend_subset`). The page gets its own copy of the font under the same resource
//! name: a new /FontFile2 holding every glyph, width and Unicode mapping of the subset plus the
//! missing characters (appended unhinted, composites with their components), /Widths and
//! /Encoding /Differences for them, and /ToUnicode lines. The original font objects stay. The glyphs
//! come from the original face when it is installed, else from a matching installed face
//! (`donor_program`), for the missing characters only.
use crate::extend::resolved;
use crate::extend_tables::GLYPHS;
use crate::fallback::{font_dict, fonts, refused};
use crate::local_fonts::{self, Entry};
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_fonts::{embedding, pdf::Metrics};
use pdfcraft_model::Page;
use skrifa::{FontRef, MetadataProvider};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
#[path = "subset_type1.rs"]
mod type1;
pub(crate) use type1::page_codes;
#[path = "subset_cff.rs"]
mod cff;
#[path = "subset_cid.rs"]
mod cid;
#[path = "subset_outline.rs"]
mod outline;

const FREE: [u8; 6] = [0x7F, 0x81, 0x8D, 0x8F, 0x90, 0x9D];
const MAX_NEW: usize = 32;
/// The /ToUnicode of a font that had none: this reader's glyph-name table lacks Latin Extended
/// names, so each fresh code states its meaning here (a /ToUnicode overrides per code).
const EMPTY_CMAP: &[u8] = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n/CMapName /Adobe-Identity-UCS def /CMapType 2 def\n1 begincodespacerange <00> <FF> endcodespacerange\nendcmap CMapName currentdict /CMap defineresource pop end end\n";

#[derive(Debug, Clone)]
struct Added {
    c: char,
    code: u16,
    name: String,
    /// Thousandths of an em.
    width: f64,
    /// A code the font had no meaning for (needs /Differences and /ToUnicode); else a WinAnsi code
    /// whose glyph the subset had left out.
    fresh: bool,
}

#[derive(Debug, Clone)]
pub struct Embedded {
    resource: String,
    program: Vec<u8>,
    added: Vec<Added>,
    kind: ProgramKind,
    /// The codes and glyph names of a program whose font dictionary has no /Encoding, which must be written out beside new ones.
    builtin: Vec<(u8, String)>,
}

#[derive(Debug, Clone)]
enum ProgramKind {
    TrueType,
    Type1(type1::Type1Data),
    Cff(Option<Vec<u8>>),
    /// A CIDFontType2 under Identity-H: the code is the glyph id.
    Cid,
}
impl ProgramKind {
    fn file_key(&self) -> &'static [u8] {
        match self { Self::TrueType | Self::Cid => b"FontFile2", Self::Type1(_) => b"FontFile", Self::Cff(_) => b"FontFile3" }
    }
    fn set_descriptor(&self, desc: &mut Dict) {
        match self {
            Self::Type1(data) => data.set_descriptor(desc),
            Self::Cff(Some(charset)) => desc.set(b"CharSet".to_vec(), Object::String(pdfcraft_cos::PdfString { bytes: charset.clone(), hex: false })),
            // A /CIDSet would no longer list every glyph.
            Self::Cid => {
                desc.remove(b"CIDSet");
            }
            _ => {}
        }
    }
}

// ---- sfnt tables -------------------------------------------------------------------------

pub(crate) type Tables = BTreeMap<[u8; 4], Vec<u8>>;
pub(crate) fn u16at(b: &[u8], o: usize) -> Option<u16> {
    b.get(o..o + 2).map(|s| u16::from_be_bytes([s[0], s[1]]))
}
fn u32at(b: &[u8], o: usize) -> Option<u32> {
    b.get(o..o + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}
pub(crate) fn put16(b: &mut [u8], o: usize, v: u16) {
    if let Some(s) = b.get_mut(o..o + 2) {
        s.copy_from_slice(&v.to_be_bytes());
    }
}
pub(crate) fn split(bytes: &[u8]) -> Option<Tables> {
    if !matches!(bytes.get(..4)?, [0, 1, 0, 0] | b"true") {
        return None;
    }
    let mut tables = Tables::new();
    for i in 0..usize::from(u16at(bytes, 4)?) {
        let r = 12 + 16 * i;
        let tag: [u8; 4] = bytes.get(r..r + 4)?.try_into().ok()?;
        let (off, len) = (u32at(bytes, r + 8)? as usize, u32at(bytes, r + 12)? as usize);
        tables.insert(tag, bytes.get(off..off.checked_add(len)?)?.to_vec());
    }
    Some(tables)
}
fn sum(b: &[u8]) -> u32 {
    b.chunks(4).fold(0u32, |a, c| {
        let mut w = [0u8; 4];
        w[..c.len()].copy_from_slice(c);
        a.wrapping_add(u32::from_be_bytes(w))
    })
}
pub(crate) fn join(tables: &mut Tables) -> Vec<u8> {
    if let Some(s) = tables.get_mut(b"head").and_then(|h| h.get_mut(8..12)) {
        s.fill(0);
    }
    let n = tables.len();
    let entry = (usize::BITS - 1 - n.leading_zeros()) as usize;
    let range = 16 << entry;
    let mut out = vec![0, 1, 0, 0];
    out.extend((n as u16).to_be_bytes());
    out.extend((range as u16).to_be_bytes());
    out.extend((entry as u16).to_be_bytes());
    out.extend(((16 * n - range) as u16).to_be_bytes());
    let mut at = 12 + 16 * n;
    let mut head_at = 0;
    for (tag, data) in tables.iter() {
        out.extend(tag);
        out.extend(sum(data).to_be_bytes());
        out.extend((at as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        if tag == b"head" {
            head_at = at;
        }
        at += data.len().div_ceil(4) * 4;
    }
    for data in tables.values() {
        out.extend(data);
        out.resize(out.len().div_ceil(4) * 4, 0);
    }
    let adjust = 0xB1B0_AFBAu32.wrapping_sub(sum(&out));
    out[head_at + 8..head_at + 12].copy_from_slice(&adjust.to_be_bytes());
    out
}
pub(crate) fn glyph_count(t: &Tables) -> Option<usize> {
    Some(usize::from(u16at(t.get(b"maxp")?, 4)?))
}
pub(crate) fn offsets(t: &Tables) -> Option<Vec<u32>> {
    let n = glyph_count(t)?;
    let (loca, long) = (t.get(b"loca")?, u16at(t.get(b"head")?, 50)? == 1);
    (0..=n)
        .map(|i| {
            if long {
                u32at(loca, 4 * i)
            } else {
                u16at(loca, 2 * i).map(|v| u32::from(v) * 2)
            }
        })
        .collect()
}
pub(crate) fn glyph<'a>(loca: &[u32], glyf: &'a [u8], g: usize) -> Option<&'a [u8]> {
    glyf.get(*loca.get(g)? as usize..*loca.get(g + 1)? as usize)
}
/// Advance and left side bearing of glyph `g`.
pub(crate) fn metric(t: &Tables, g: usize) -> Option<(u16, i16)> {
    let (hmtx, long) = (t.get(b"hmtx")?, usize::from(u16at(t.get(b"hhea")?, 34)?));
    if g < long {
        Some((u16at(hmtx, 4 * g)?, u16at(hmtx, 4 * g + 2)? as i16))
    } else {
        Some((u16at(hmtx, 4 * long.checked_sub(1)?)?, u16at(hmtx, 4 * long + 2 * (g - long))? as i16))
    }
}
/// Bytes of a component's arguments and optional transform.
fn component_len(flags: u16) -> usize {
    (if flags & 1 != 0 { 4 } else { 2 }) + if flags & 8 != 0 { 2 } else if flags & 0x40 != 0 { 4 } else if flags & 0x80 != 0 { 8 } else { 0 }
}
/// Component glyph ids of a composite glyph (none for simple or empty glyphs).
pub(crate) fn components(g: &[u8]) -> Option<Vec<u16>> {
    if g.is_empty() || (u16at(g, 0)? as i16) >= 0 {
        return Some(Vec::new());
    }
    let (mut o, mut out) = (10, Vec::new());
    loop {
        let flags = u16at(g, o)?;
        out.push(u16at(g, o + 2)?);
        o += 4 + component_len(flags);
        if flags & 0x20 == 0 {
            return Some(out);
        }
    }
}
/// Contours and points of a simple glyph.
fn size(g: &[u8]) -> Option<(u16, u16)> {
    let contours = u16at(g, 0)?;
    Some((contours, if contours == 0 { 0 } else { u16at(g, 8 + 2 * usize::from(contours))? + 1 }))
}
/// The glyph without instructions (the subset's hinting programs may be gone), components renumbered.
fn bare(g: &[u8], map: &dyn Fn(u16) -> Option<u16>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    if g.is_empty() {
        // nothing to draw (a space)
    } else if (u16at(g, 0)? as i16) >= 0 {
        let e = 10 + 2 * usize::from(u16at(g, 0)?);
        let instructions = usize::from(u16at(g, e)?);
        out.extend(g.get(..e)?);
        out.extend([0, 0]);
        out.extend(g.get(e + 2 + instructions..)?);
    } else {
        out.extend(g.get(..10)?);
        let mut o = 10;
        loop {
            let flags = u16at(g, o)?;
            let end = o + 4 + component_len(flags);
            out.extend((flags & !0x0100).to_be_bytes());
            out.extend(map(u16at(g, o + 2)?)?.to_be_bytes());
            out.extend(g.get(o + 4..end)?);
            o = end;
            if flags & 0x20 == 0 {
                break;
            }
        }
    }
    out.resize(out.len().div_ceil(2) * 2, 0);
    Some(out)
}
/// A format 4 (3,1) cmap holding exactly `pairs`.
pub(crate) fn cmap(pairs: &BTreeMap<u32, u16>) -> Vec<u8> {
    let mut segments: Vec<(u16, u16, u16)> = Vec::new();
    for (&c, &g) in pairs.iter().filter(|(c, _)| **c < 0xFFFF) {
        let delta = g.wrapping_sub(c as u16);
        match segments.last_mut() {
            Some((_, end, d)) if u32::from(*end) + 1 == c && *d == delta => *end = c as u16,
            _ => segments.push((c as u16, c as u16, delta)),
        }
    }
    segments.push((0xFFFF, 0xFFFF, 1));
    let count = segments.len();
    let entry = (usize::BITS - 1 - count.leading_zeros()) as usize;
    let mut sub = Vec::new();
    for v in [4, (16 + 8 * count) as u16, 0, (2 * count) as u16, (2 << entry) as u16, entry as u16, (2 * count - (2 << entry)) as u16] {
        sub.extend(v.to_be_bytes());
    }
    for s in &segments {
        sub.extend(s.1.to_be_bytes());
    }
    sub.extend([0, 0]);
    for s in &segments {
        sub.extend(s.0.to_be_bytes());
    }
    for s in &segments {
        sub.extend(s.2.to_be_bytes());
    }
    sub.resize(sub.len() + 2 * count, 0);
    let mut out = vec![0, 0, 0, 1, 0, 3, 0, 1, 0, 0, 0, 12];
    out.extend(sub);
    out
}

/// A subset whose only character map is the Mac (1,0) one, given the Unicode map that its
/// /MacRomanEncoding says it stands for (the code of a character is then its Mac code). Any other
/// program is returned as it is.
fn mac_mapped(subset: Vec<u8>, metrics: &Metrics) -> Option<Vec<u8>> {
    use skrifa::raw::TableProvider;
    let font = FontRef::new(&subset).ok()?;
    let table = font.cmap().ok()?;
    let records = table.encoding_records();
    if records.iter().any(|r| r.platform_id() as u16 != 1) {
        return Some(subset);
    }
    let mac = records.iter().find(|r| r.encoding_id() == 0)?.subtable(table.offset_data()).ok()?;
    let mut pairs = BTreeMap::new();
    for code in 32..=255u32 {
        let meaning = metrics.text_of(code);
        let mut chars = meaning.as_deref().unwrap_or("").chars();
        if let (Some(c), None, Some(g)) = (chars.next(), chars.next(), mac.map_codepoint(code))
            && g.to_u32() != 0
        {
            pairs.entry(u32::from(c)).or_insert(u16::try_from(g.to_u32()).ok()?);
        }
    }
    let mut tables = split(&subset)?;
    tables.insert(*b"cmap", cmap(&pairs));
    Some(join(&mut tables))
}

/// The subset's program plus glyphs for `chars` taken from `full`, and each character's width in
/// thousandths of an em. `None` when the subset is not a subset of `full` (the gate: every simple
/// glyph the subset's Unicode mapping reaches is byte-identical in `full`), or anything is outside
/// the supported profile: composites of composites, vertical metrics, characters above U+FFFF.
// shortcut: unhinted appended glyphs, one (3,1) cmap, no variable or CFF programs; widen when a
// real document needs them.
// With `donor` the glyphs come from another face of the same units per em: the gate is skipped (the
// subset's own glyphs are kept byte for byte either way) and `donor_fit` has judged the match.
fn extend_program(subset: &[u8], full: &[u8], chars: &[char], donor: bool) -> Option<(Vec<u8>, Vec<f64>)> {
    if chars.len() > MAX_NEW || chars.iter().any(|c| *c as u32 >= 0xFFFF) {
        return None;
    }
    let (mut st, ft) = (split(subset)?, split(full)?);
    if st.contains_key(b"vhea") || u16at(st.get(b"head")?, 18)? != u16at(ft.get(b"head")?, 18)? {
        return None;
    }
    let (sf, ff) = (FontRef::new(subset).ok()?, FontRef::new(full).ok()?);
    let (ls, lf) = (offsets(&st)?, offsets(&ft)?);
    let (gs, gf) = (st.get(b"glyf")?.clone(), ft.get(b"glyf")?);
    let n = glyph_count(&st)?;
    let mut pairs = BTreeMap::new();
    let mut matched = 0;
    for (u, gid) in sf.charmap().mappings() {
        let g = gid.to_u32() as usize;
        pairs.insert(u, u16::try_from(g).ok()?);
        if donor {
            continue;
        }
        let own = glyph(&ls, &gs, g)?;
        if own.len() < 10 || (u16at(own, 0)? as i16) < 0 {
            continue;
        }
        let theirs = ff.charmap().map(char::from_u32(u)?)?;
        // Compared without instructions, so a subset this module extended earlier passes too.
        let same = |g: &[u8]| bare(g, &Some);
        if same(glyph(&lf, gf, theirs.to_u32() as usize)?)? != same(own)? {
            return None;
        }
        matched += 1;
    }
    if (!donor && matched == 0) || pairs.keys().any(|u| *u >= 0xFFFF) {
        return None;
    }
    // Glyphs to append, components first; characters the subset already outlines are reused.
    let mut queue: Vec<u32> = Vec::new();
    let mut wanted = Vec::new();
    for c in chars {
        if let Some(g) = sf.charmap().map(*c).filter(|g| glyph(&ls, &gs, g.to_u32() as usize).is_some_and(|d| !d.is_empty())) {
            wanted.push((g.to_u32(), None));
            continue;
        }
        let g = ff.charmap().map(*c)?.to_u32();
        for part in components(glyph(&lf, gf, g as usize)?)? {
            if !components(glyph(&lf, gf, usize::from(part))?)?.is_empty() {
                return None;
            }
            if !queue.contains(&u32::from(part)) {
                queue.push(u32::from(part));
            }
        }
        if !queue.contains(&g) {
            queue.push(g);
        }
        wanted.push((g, Some(*c)));
    }
    let id = |g: u32| queue.iter().position(|q| *q == g).map(|i| n + i);
    let total = n + queue.len();
    let mut glyf = gs.get(..*ls.last()? as usize)?.to_vec();
    let mut loca: Vec<u32> = ls[..n].to_vec();
    let mut metrics: Vec<(u16, i16)> = (0..n).map(|g| metric(&st, g)).collect::<Option<_>>()?;
    let mut maxp = st.get(b"maxp")?.clone();
    let rise = |maxp: &mut Vec<u8>, at: usize, v: u16| {
        if let Some(old) = u16at(maxp, at) {
            put16(maxp, at, old.max(v));
        }
    };
    for g in &queue {
        loca.push(glyf.len() as u32);
        let raw = glyph(&lf, gf, *g as usize)?;
        let map = |part: u16| id(u32::from(part)).and_then(|i| u16::try_from(i).ok());
        glyf.extend(bare(raw, &map)?);
        metrics.push(metric(&ft, *g as usize)?);
        match components(raw)?.as_slice() {
            [] if raw.is_empty() => {}
            [] => {
                let (contours, points) = size(raw)?;
                rise(&mut maxp, 6, points);
                rise(&mut maxp, 8, contours);
            }
            parts => {
                let (mut points, mut contours) = (0u16, 0u16);
                for part in parts {
                    let (c, p) = size(glyph(&lf, gf, usize::from(*part))?)?;
                    (points, contours) = (points.saturating_add(p), contours.saturating_add(c));
                }
                rise(&mut maxp, 10, points);
                rise(&mut maxp, 12, contours);
                rise(&mut maxp, 28, parts.len() as u16);
                rise(&mut maxp, 30, 2);
            }
        }
    }
    loca.push(glyf.len() as u32);
    let long = glyf.len() > 0x1FFFE || u16at(st.get(b"head")?, 50)? == 1;
    let widths = wanted
        .iter()
        .map(|(g, fresh)| {
            let tables = if fresh.is_some() { &ft } else { &st };
            let upm = f64::from(u16at(tables.get(b"head")?, 18)?);
            Some(f64::from(metric(tables, *g as usize)?.0) * 1000. / upm)
        })
        .collect::<Option<Vec<_>>>()?;
    for ((g, fresh), c) in wanted.iter().zip(chars) {
        pairs.insert(*c as u32, u16::try_from(if fresh.is_some() { id(*g)? } else { *g as usize }).ok()?);
    }
    put16(&mut maxp, 4, u16::try_from(total).ok()?);
    let mut head = st.get(b"head")?.clone();
    put16(&mut head, 50, u16::from(long));
    let mut hhea = st.get(b"hhea")?.clone();
    put16(&mut hhea, 34, u16::try_from(total).ok()?);
    let widest = metrics.iter().map(|m| m.0).max().unwrap_or(0);
    put16(&mut hhea, 10, widest);
    let hmtx: Vec<u8> = metrics.iter().flat_map(|(a, l)| [a.to_be_bytes(), l.to_be_bytes()].concat()).collect();
    let loca: Vec<u8> = loca
        .iter()
        .flat_map(|o| if long { o.to_be_bytes().to_vec() } else { ((o / 2) as u16).to_be_bytes().to_vec() })
        .collect();
    if let Some(post) = st.get_mut(b"post").filter(|p| p.len() >= 32) {
        post.truncate(32);
        post[..4].copy_from_slice(&[0, 3, 0, 0]);
    }
    for gone in [b"hdmx", b"LTSH", b"VDMX"] {
        st.remove(gone);
    }
    st.insert(*b"head", head);
    st.insert(*b"hhea", hhea);
    st.insert(*b"maxp", maxp);
    st.insert(*b"hmtx", hmtx);
    st.insert(*b"glyf", glyf);
    st.insert(*b"loca", loca);
    st.insert(*b"cmap", cmap(&pairs));
    let program = join(&mut st);
    FontRef::new(&program).ok()?;
    Some((program, widths))
}

/// A donor face may differ from the source by at most this fraction in mean advance and in x-height
/// over the characters both draw (6% of a 5 pt x-height is 0.3 pt, below what reads as another face).
/// Bold/italic and serif/mono class must also agree.
const FIT: f64 = 0.06;
/// Ink per letter area, donor to source, that still reads as one weight. Light and Regular both count as "not bold", so
/// the class alone would set heavy letters among thin ones.
const SAME_WEIGHT: std::ops::RangeInclusive<f64> = 0.75..=1.33;
/// How far a face may differ when the person is shown it and asked first.
pub(crate) const NEAR: f64 = 0.3;
/// Lowercase letters without ascender or descender, whose top is the x-height.
const X_HEIGHT: &str = "acemnorsuvwxz";
/// Donors read per edit, taken nearest in proportions first (`nearest_first`); shortcut: a face that only its stroke
/// weight sets apart is not looked for beyond these.
const MAX_DONORS: usize = 16;

/// What ranks a local face as a donor: advance and top of each ASCII letter and digit, in em.
struct Shape {
    upem: u16,
    glyf: bool,
    letters: BTreeMap<char, (f64, f64)>,
}

fn top(path: &[skrifa::raw::model::pen::PathElement]) -> f64 {
    use skrifa::raw::model::pen::PathElement as E;
    path.iter().filter_map(|e| match *e {
        E::MoveTo { y, .. } | E::LineTo { y, .. } | E::QuadTo { y, .. } | E::CurveTo { y, .. } => Some(f64::from(y)),
        E::Close => None,
    }).fold(0., f64::max)
}

/// Read once per process and file: every installed face of a class is ranked on each edit.
fn shape(entry: &Entry) -> Option<Arc<Shape>> {
    static CACHE: LazyLock<Mutex<HashMap<PathBuf, Option<Arc<Shape>>>>> = LazyLock::new(Mutex::default);
    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.entry(entry.path.clone()).or_insert_with(|| {
        let bytes = local_fonts::read(entry)?;
        let font = FontRef::new(&bytes).ok()?;
        let upem = skrifa::raw::TableProvider::head(&font).ok()?.units_per_em();
        let letters = ('0'..='9').chain('A'..='Z').chain('a'..='z')
            .filter_map(|c| outline::donor_glyph(&font, 1000, c).map(|(path, width)| (c, (f64::from(width) / 1000., top(&path) / 1000.))))
            .collect();
        Some(Arc::new(Shape { upem, glyf: skrifa::raw::TableProvider::glyf(&font).is_ok(), letters }))
    }).clone()
}

/// Puts the donors in the order they are worth reading: the source's own family, then nearest in the advance and x-height
/// of the letters `own` (character, advance, top, in em). `resize` ranks a face that will be brought to size by its shape.
fn nearest_first(candidates: &mut Vec<&Entry>, own: &[(char, f64, f64)], related: &dyn Fn(&Entry) -> bool, resize: bool) {
    let off = |entry: &Entry| -> (bool, f64) {
        let Some(shape) = shape(entry) else { return (false, f64::INFINITY) };
        let (mut widths, mut small, mut large) = ([0.; 2], [0.; 2], [0.; 2]);
        for (c, width, height) in own {
            let Some(theirs) = shape.letters.get(c) else { continue };
            widths = [widths[0] + width, widths[1] + theirs.0];
            if X_HEIGHT.contains(*c) {
                small = [small[0] + height, small[1] + theirs.1];
            } else if c.is_ascii_uppercase() {
                large = [large[0] + height, large[1] + theirs.1];
            }
        }
        let heights = if small[0] > 0. { small } else { large };
        if widths[0] <= 0. || heights[0] <= 0. {
            return (false, f64::INFINITY);
        }
        let (width, height) = (widths[1] / widths[0], heights[1] / heights[0]);
        let off = (width - 1.).abs().max((height - 1.).abs());
        if resize && off > FIT && (height - 1.).abs() <= outline::RESIZE { (true, (width / height - 1.).abs()) } else { (false, off) }
    };
    let mut ranked: Vec<((bool, bool, f64), &Entry)> = candidates.iter().map(|e| {
        let (resized, off) = off(e);
        ((!related(e), resized, off), *e)
    }).collect();
    ranked.sort_by(|a, b| (a.0.0, a.0.1).cmp(&(b.0.0, b.0.1)).then(a.0.2.total_cmp(&b.0.2)));
    *candidates = ranked.into_iter().map(|r| r.1).collect();
}

/// Donor/source ratios of advance, x-height and stroke weight over the characters both outline, or `None` when the
/// donor is not a plain TrueType of the same units per em or they share no measurable character.
fn donor_fit(subset: &[u8], donor: &[u8]) -> Option<(f64, f64, f64)> {
    let (st, dt) = (split(subset)?, split(donor)?);
    if u16at(st.get(b"head")?, 18)? != u16at(dt.get(b"head")?, 18)? {
        return None;
    }
    let (ls, ld) = (offsets(&st)?, offsets(&dt)?);
    let (gs, gd) = (st.get(b"glyf")?, dt.get(b"glyf")?);
    let (sf, df) = (FontRef::new(subset).ok()?, FontRef::new(donor).ok()?);
    let top = |g: &[u8]| u16at(g, 8).map(|v| f64::from(v as i16));
    let (mut sw, mut dw, mut sx, mut dx, mut si, mut di) = (0., 0., 0., 0., 0., 0.);
    let upem = i32::from(u16at(st.get(b"head")?, 18)?);
    for (u, g) in sf.charmap().mappings() {
        let (Some(c), Some(theirs)) = (char::from_u32(u), char::from_u32(u).and_then(|c| df.charmap().map(c))) else { continue };
        let g = g.to_u32() as usize;
        let (own, other) = (glyph(&ls, gs, g)?, glyph(&ld, gd, theirs.to_u32() as usize)?);
        if own.len() < 10 || other.len() < 10 {
            continue;
        }
        sw += f64::from(metric(&st, g)?.0);
        dw += f64::from(metric(&dt, theirs.to_u32() as usize)?.0);
        if let (Some(ours), Some(theirs)) = (outline::donor_glyph(&sf, upem, c), outline::donor_glyph(&df, upem, c)) {
            (si, di) = (si + outline::ink(&ours.0), di + outline::ink(&theirs.0));
        }
        if X_HEIGHT.contains(c) {
            (sx, dx) = (sx + top(own)?, dx + top(other)?);
        }
    }
    (sw > 0. && sx > 0. && dx > 0. && si > 0.).then(|| (dw / sw, dx / sx, di / si / (dw / sw * dx / sx)))
}

/// Glyphs for `missing` from an installed face that matches the source: the same family where one
/// is installed, else one of the same class (serif/mono) and style. Licence: only faces whose fsType
/// allows editable embedding and subsetting. `Ok(None)` when no face draws every character;
/// `Err` when some face does but is measurably unlike the source (`limit`).
fn donor_program(
    subset: &[u8],
    family: &str,
    class: crate::fallback::Want,
    missing: &[char],
    entries: &[Entry],
    limit: f64,
) -> Result<Option<(Vec<u8>, Vec<f64>)>, ErrorBody> {
    let own = |e: &Entry| crate::fallback::family(&e.postscript) == family;
    let mut candidates: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            !e.restricted
                && e.bold == class.bold
                && e.italic == class.italic
                && (own(e) || (e.mono == class.mono && (class.mono || e.serif == Some(class.serif))))
        })
        .collect();
    let letters = donor_letters(subset);
    let upem = split(subset).and_then(|t| u16at(t.get(b"head")?, 18));
    candidates.retain(|e| shape(e).is_some_and(|s| s.glyf && Some(s.upem) == upem));
    nearest_first(&mut candidates, &letters, &own, false);
    let text: String = missing.iter().collect();
    let mut nearest: Option<(f64, f64, f64, String)> = None;
    let mut fitted = false;
    for entry in candidates.into_iter().take(MAX_DONORS) {
        let Some(bytes) = local_fonts::read(entry) else { continue };
        let open = FontRef::new(&bytes).ok().filter(|_| embedding::validate(&bytes).is_ok() && embedding::covers(&bytes, &text));
        // fsType bit 8 forbids subsetting, which taking glyphs from the face is.
        let allowed = open.as_ref().is_some_and(|f| !skrifa::raw::TableProvider::os2(f).is_ok_and(|t| t.fs_type() & 0x0100 != 0));
        let Some((width, height, weight)) = allowed.then(|| donor_fit(subset, &bytes)).flatten() else { continue };
        let off = (width - 1.).abs().max((height - 1.).abs());
        if off > limit || !SAME_WEIGHT.contains(&weight) {
            if nearest.as_ref().is_none_or(|n| off < (n.0 - 1.).abs().max((n.1 - 1.).abs())) {
                nearest = Some((width, height, weight, entry.family.clone()));
            }
            continue;
        }
        // The candidates come nearest first: the first that fits and can be built is taken.
        if let Some(built) = extend_program(subset, &bytes, missing, true) {
            return Ok(Some(built));
        }
        fitted = true;
    }
    match nearest {
        Some((width, height, weight, face)) if !fitted => Err(unlike(&face, [width, height, weight], missing)),
        _ => Ok(None),
    }
}

/// The subset's ASCII letters and digits as `nearest_first` compares them.
fn donor_letters(subset: &[u8]) -> Vec<(char, f64, f64)> {
    let read = || -> Option<Vec<(char, f64, f64)>> {
        let tables = split(subset)?;
        let (loca, glyf) = (offsets(&tables)?, tables.get(b"glyf")?);
        let upem = f64::from(u16at(tables.get(b"head")?, 18)?);
        let font = FontRef::new(subset).ok()?;
        Some(font.charmap().mappings().filter_map(|(u, g)| {
            let c = char::from_u32(u).filter(char::is_ascii_alphanumeric)?;
            let g = g.to_u32() as usize;
            let data = glyph(&loca, glyf, g).filter(|d| d.len() >= 10)?;
            Some((c, f64::from(metric(&tables, g)?.0) / upem, f64::from(u16at(data, 8)? as i16) / upem))
        }).collect())
    };
    read().unwrap_or_default()
}

fn unlike(face: &str, [width, height, weight]: [f64; 3], missing: &[char]) -> ErrorBody {
    refused(
        "fallback_visibly_different",
        "An installed font has the missing characters but would look different from this text (its width, x-height or stroke thickness is too far off); nothing was changed.",
    )
    .detail("donor", serde_json::json!(face))
    .detail("width_ratio", serde_json::json!((width * 1000.).round() / 1000.))
    .detail("x_height_ratio", serde_json::json!((height * 1000.).round() / 1000.))
    .detail("weight_ratio", serde_json::json!((weight * 1000.).round() / 1000.))
    .detail("missing", serde_json::json!(missing))
}

/// Independent readback of `extended` against `original`: every glyph stream and metric of the
/// original is byte-identical, every Unicode meaning kept, and each added character resolves to a
/// glyph of the stated advance.
fn readback(original: &[u8], extended: &[u8], added: &[Added]) -> bool {
    check(original, extended, added).unwrap_or(false)
}
fn check(original: &[u8], extended: &[u8], added: &[Added]) -> Option<bool> {
    let (a, b) = (split(original)?, split(extended)?);
    let (la, lb, n) = (offsets(&a)?, offsets(&b)?, glyph_count(&a)?);
    let (ga, gb) = (a.get(b"glyf")?, b.get(b"glyf")?);
    let same = (0..n).all(|g| glyph(&la, ga, g) == glyph(&lb, gb, g) && metric(&a, g) == metric(&b, g));
    let (fa, fb) = (FontRef::new(original).ok()?, FontRef::new(extended).ok()?);
    let now: std::collections::HashMap<u32, u32> = fb.charmap().mappings().map(|(u, g)| (u, g.to_u32())).collect();
    // Many subsets keep the whole character map and empty the glyphs left out: such a character may be given its glyph.
    let filled = |u: u32, g: usize| added.iter().any(|x| x.c as u32 == u) && glyph(&la, ga, g).is_some_and(<[u8]>::is_empty);
    let kept = fa.charmap().mappings().all(|(u, g)| now.get(&u) == Some(&g.to_u32()) || filled(u, g.to_u32() as usize));
    let upm = f64::from(u16at(b.get(b"head")?, 18)?);
    let drawn = added.iter().all(|x| {
        now.get(&(x.c as u32)).and_then(|g| metric(&b, *g as usize)).is_some_and(|(adv, _)| (f64::from(adv) * 1000. / upm - x.width).abs() < 0.01)
    });
    Some(same && kept && drawn && (n..=n + 2 * MAX_NEW).contains(&glyph_count(&b)?))
}

// ---- PDF side ----------------------------------------------------------------------------

fn name_of(c: char) -> String {
    GLYPHS
        .iter()
        .find(|(u, _)| *u == c as u32)
        .map_or_else(|| format!("uni{:04X}", c as u32), |(_, n)| (*n).to_owned())
}
fn descriptor(document: &Document, font: &Dict) -> Option<Dict> {
    font.get(b"FontDescriptor").and_then(|v| document.dict(v))
}
fn program_of(document: &Document, descriptor: &Dict, key: &[u8]) -> Option<Vec<u8>> {
    match resolved(document, descriptor, key)? {
        Object::Stream(s) => s.decoded_within(16 << 20).ok(),
        _ => None,
    }
}
/// The glyph names of the Type 1 or bare CFF program `descriptor` embeds.
pub(crate) fn held_names(document: &Document, descriptor: &Dict) -> Option<std::collections::HashSet<Vec<u8>>> {
    if let Some(program) = program_of(document, descriptor, b"FontFile") {
        return type1::names(&program);
    }
    let program = program_of(document, descriptor, b"FontFile3")?;
    cff::held(&program)
}
/// The characters of `text` a TrueType subset maps to a glyph it has emptied (producers that keep the full
/// character map): drawing one shows nothing.
pub(crate) fn emptied(document: &Document, font: &Dict, text: &str) -> Vec<char> {
    let program = || {
        let desc = descriptor(document, font).filter(|d| font.name(b"Subtype") == Some(b"TrueType") && d.int(b"Flags").is_none_or(|f| f & 4 == 0))?;
        program_of(document, &desc, b"FontFile2")
    };
    let Some(program) = program() else { return vec![] };
    let read = || {
        let tables = split(&program)?;
        let (loca, glyf) = (offsets(&tables)?, tables.get(b"glyf")?);
        let map = FontRef::new(&program).ok()?;
        let mut empty = vec![];
        for c in text.chars().filter(|c| !c.is_whitespace() && !matches!(c, '\u{ad}' | '\u{a0}')) {
            let blank = map.charmap().map(c).is_some_and(|g| glyph(&loca, glyf, g.to_u32() as usize).is_some_and(<[u8]>::is_empty));
            if blank && !empty.contains(&c) {
                empty.push(c);
            }
        }
        Some(empty)
    };
    read().unwrap_or_default()
}
// Integral reals are written as integers, so compare the representation written to the PDF.
pub(crate) fn same_dict(a: Dict, b: Dict) -> bool {
    let bytes = |d| {
        let mut out = Vec::new();
        pdfcraft_cos::serialize(&Object::Dict(d), &mut out);
        out
    };
    bytes(a) == bytes(b)
}
fn without(mut dict: Dict, keys: &[&[u8]]) -> Dict {
    for k in keys {
        dict.remove(k);
    }
    dict
}

impl Embedded {
    /// `Ok(None)` outside the supported profile (the caller keeps its `missing_glyph` refusal);
    /// `Err` when the original font is found but its fsType forbids embedding.
    // shortcut: simple non-symbolic WinAnsi TrueType with an embedded FontFile2, a full font whose
    // PostScript name equals /BaseFont; widen with the producers real documents come from.
    pub fn plan(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
        entries: &[Entry],
    ) -> Result<Option<Self>, ErrorBody> {
        Self::plan_within(document, page, resource, text, entries, FIT)
    }
    /// `plan` with letters from a face that differs by up to `limit`: above `FIT` only for an offer.
    pub fn plan_within(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
        entries: &[Entry],
        limit: f64,
    ) -> Result<Option<Self>, ErrorBody> {
        let font = font_dict(document, page, resource)?;
        if font.name(b"Subtype") == Some(b"Type0") {
            return cid::plan(document, resource, text, &font, entries, limit);
        }
        let Some(desc) = descriptor(document, &font) else { return Ok(None); };
        if font.name(b"Subtype") == Some(b"Type1") {
            // The installed original first; a face that measures the same for what it lacks or when there is none.
            let original = if desc.contains(b"FontFile") {
                type1::plan(document, page, resource, text, &desc)?
            } else if desc.contains(b"FontFile3") {
                cff::plan(document, page, resource, text, &desc, entries)?
            } else {
                return Ok(None);
            };
            return match original {
                Some(plan) => Ok(Some(plan)),
                None => outline::plan(document, page, resource, text, &desc, entries, limit),
            };
        }
        if font.name(b"Subtype") != Some(b"TrueType") || !desc.int(b"Flags").is_some_and(|f| f & 32 != 0 && f & 4 == 0) {
            return Ok(None);
        }
        let differences = match resolved(document, &font, b"Encoding") {
            Some(Object::Name(_)) => Vec::new(),
            Some(Object::Dict(d)) => match resolved(document, &d, b"Differences") {
                Some(Object::Array(items)) => items,
                None => Vec::new(),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let Some(encoding) = base_encoding(document, &font) else { return Ok(None); };
        let metrics = Metrics::from_dict(document, &font);
        let mut missing = emptied(document, &font, text);
        for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
            if !missing.contains(&c) && (metrics.encode(&c.to_string()).is_none() || c == '€' && crate::fallback::mac_currency(document, &font, &metrics)) {
                missing.push(c);
            }
        }
        let original = installed(entries, &metrics.base_font);
        if missing.is_empty() {
            return Ok(None);
        }
        if original.is_some_and(|e| e.restricted) {
            return Err(refused(
                "source_font_license",
                "The original font's embedding permissions prohibit extending its subset; nothing was changed.",
            )
            .detail("font", serde_json::json!(metrics.base_font)));
        }
        // A font that embeds nothing is drawn with whatever face a viewer has, so a program given to it would change all its
        // other text; the editor's preview offers the installed face for the edited paragraph instead (`fallback::Plan`).
        let Some(subset) = program_of(document, &desc, b"FontFile2") else { return Ok(None) };
        let subset = if encoding == b"MacRomanEncoding" && differences.is_empty() {
            match mac_mapped(subset, &metrics) {
                Some(mapped) => mapped,
                None => return Ok(None),
            }
        } else {
            subset
        };
        // The original face first (its own glyphs, identical design); a matching installed face only
        // for what the original lacks or when the original is not installed.
        let from_original = original
            .and_then(local_fonts::read)
            .filter(|full| embedding::validate(full).is_ok())
            .and_then(|full| extend_program(&subset, &full, &missing, false));
        let built = match from_original {
            Some(built) => built,
            None => {
                let name = crate::fallback::plain_name(&metrics.base_font);
                if crate::fallback::math_name(&name) {
                    return Ok(None);
                }
                let class = crate::fallback::want(document, &font, &metrics, &name);
                match donor_program(&subset, &crate::fallback::family(&metrics.base_font), class, &missing, entries, limit)? {
                    Some(built) => built,
                    None => return Ok(None),
                }
            }
        };
        let (program, widths) = built;
        let taken: Vec<i64> = differences.iter().filter_map(|o| if let Object::Int(n) = o { Some(*n) } else { None }).collect();
        let drawn = crate::extend::drawn_codes(document, page, resource);
        let mut spare = FREE
            .into_iter()
            .chain((1u8..32).filter(|c| !matches!(c, 9 | 10 | 13)))
            .filter(|c| !taken.contains(&i64::from(*c)) && metrics.text_of(u32::from(*c)).is_none() && !drawn(*c));
        let mut added: Vec<Added> = Vec::new();
        for (c, width) in missing.into_iter().zip(widths) {
            let known = (32u8..=255).find(|code| {
                !added.iter().any(|a| a.code == u16::from(*code)) && (c != '€' || *code != 0xDB || encoding != b"MacRomanEncoding") && metrics.text_of(u32::from(*code)).is_some_and(|t| t == c.to_string())
            });
            let (code, fresh) = match known.map(|k| (k, false)).or_else(|| spare.next().map(|k| (k, true))) {
                Some(found) => found,
                None => return Ok(None),
            };
            added.push(Added { c, code: code.into(), name: name_of(c), width, fresh });
        }
        let this = Self { resource: resource.to_owned(), program, added, kind: ProgramKind::TrueType, builtin: Vec::new() };
        // The widened font must itself prove every character; nothing is staged on failure.
        Ok(readback(&subset, &this.program, &this.added).then_some(this))
    }

    pub fn chars(&self) -> Vec<char> {
        self.added.iter().map(|a| a.c).collect()
    }

    /// The dictionary that holds /FontDescriptor and the widths: the CIDFont under a Type 0 font, else the font.
    fn face(&self, document: &Document, font: &Dict) -> Option<Dict> {
        match self.kind {
            ProgramKind::Cid => cid::descendant(document, font),
            _ => Some(font.clone()),
        }
    }

    /// That dictionary as it must look, except /FontDescriptor and /ToUnicode.
    fn widened(&self, document: &Document, font: &Dict) -> Option<Dict> {
        if matches!(self.kind, ProgramKind::Cid) {
            return cid::widened(document, font, &self.added);
        }
        let mut font = font.clone();
        let first = font.int(b"FirstChar")?;
        let old = match resolved(document, &font, b"Widths")? {
            Object::Array(w) if !w.is_empty() => w,
            _ => return None,
        };
        let codes = self.added.iter().map(|a| i64::from(a.code));
        let (low, high) = (codes.clone().min().map_or(first, |c| c.min(first)), codes.max().map_or(first, |c| c.max(first + old.len() as i64 - 1)));
        let widths = (low..=high)
            .map(|code| {
                match (self.added.iter().find(|a| i64::from(a.code) == code), code.checked_sub(first).and_then(|i| usize::try_from(i).ok()).and_then(|i| old.get(i))) {
                    (Some(a), _) => Object::Real((a.width * 100.).round() / 100.),
                    (None, Some(o)) => o.clone(),
                    _ => Object::Int(0),
                }
            })
            .collect();
        font.set(b"FirstChar".to_vec(), Object::Int(low));
        font.set(b"LastChar".to_vec(), Object::Int(high));
        font.set(b"Widths".to_vec(), Object::Array(widths));
        // A /Differences without a base lists every code the page may draw (`absent_from_subset` reads it so): a letter
        // that only the program's own encoding named is listed too.
        let listed = resolved_dict(document, &font).filter(|d| !d.contains(b"BaseEncoding")).and_then(|d| match resolved(document, &d, b"Differences") {
            Some(Object::Array(items)) => Some(items),
            _ => None,
        });
        let unlisted = |a: &Added| {
            listed.as_ref().is_some_and(|items| {
                let mut code = 0;
                !items.iter().any(|o| match o {
                    Object::Int(n) => {
                        code = *n;
                        false
                    }
                    _ => {
                        code += 1;
                        code - 1 == i64::from(a.code)
                    }
                })
            })
        };
        let written: Vec<&Added> = self.added.iter().filter(|a| a.fresh || unlisted(a)).collect();
        if !written.is_empty() {
            let mut encoding = resolved_dict(document, &font)?;
            let mut items = match resolved(document, &encoding, b"Differences") {
                Some(Object::Array(items)) => items,
                _ => self.builtin.iter().flat_map(|(code, name)| [Object::Int(i64::from(*code)), Object::name(name)]).collect(),
            };
            // Mac OS puts the euro where a PDF draws the currency sign: saying so leaves the new code the only euro.
            if self.added.iter().any(|a| a.c == '€' && a.fresh)
                && base_encoding(document, &font).is_some_and(|base| base == b"MacRomanEncoding")
                && !items.iter().any(|o| matches!(o, Object::Int(0xDB)))
            {
                items.extend([Object::Int(0xDB), Object::name("currency")]);
            }
            for a in written {
                items.extend([Object::Int(i64::from(a.code)), Object::name(&a.name)]);
            }
            encoding.set(b"Type".to_vec(), Object::name("Encoding"));
            if let Some(Object::Name(base)) = resolved(document, &font, b"Encoding") {
                encoding.set(b"BaseEncoding".to_vec(), Object::Name(base));
            }
            encoding.set(b"Differences".to_vec(), Object::Array(items));
            font.set(b"Encoding".to_vec(), Object::Dict(encoding));
        }
        Some(font)
    }

    /// The old /ToUnicode with a line for each fresh code; the same bytes when none is fresh.
    fn unicode(&self, old: &[u8]) -> Option<Vec<u8>> {
        let fresh: Vec<&Added> = self.added.iter().filter(|a| a.fresh).collect();
        if fresh.is_empty() {
            return Some(old.to_vec());
        }
        let end = old.windows(7).rposition(|w| w == b"endcmap")?;
        let mut out = old[..end].to_vec();
        out.extend(format!("{} beginbfchar\n", fresh.len()).bytes());
        for a in fresh {
            let digits = if matches!(self.kind, ProgramKind::Cid) { 4 } else { 2 };
            out.extend(format!("<{:0digits$X}> <{:04X}>\n", a.code, a.c as u32).bytes());
        }
        out.extend(b"endbfchar\n");
        out.extend(&old[end..]);
        Some(out)
    }

    /// Give the page its own extended copy of the font under the same resource name.
    pub fn install(&self, document: &mut Document, page: &Page) -> Result<(), ErrorBody> {
        let unavailable = || {
            refused(
                "source_font_unavailable",
                "The source font could not be extended safely; nothing was changed.",
            )
        };
        let font = font_dict(document, page, &self.resource)?;
        let face = self.face(document, &font).ok_or_else(unavailable)?;
        let mut widened = self.widened(document, &face).ok_or_else(unavailable)?;
        let mut desc = descriptor(document, &face).ok_or_else(unavailable)?;
        let mut dict = Dict::new();
        match &self.kind {
            ProgramKind::Type1(data) => {
                for (key, length) in [b"Length1", b"Length2", b"Length3"].into_iter().zip(data.lengths) {
                    dict.set(key.to_vec(), Object::Int(length as i64));
                }
            }
            ProgramKind::Cff(_) => dict.set(b"Subtype".to_vec(), Object::name("Type1C")),
            ProgramKind::TrueType | ProgramKind::Cid => dict.set(b"Length1".to_vec(), Object::Int(self.program.len() as i64)),
        }
        self.kind.set_descriptor(&mut desc);
        let key = self.kind.file_key();
        let program = document.add(Object::Stream(Stream::flate(dict, &self.program)));
        desc.set(key.to_vec(), Object::Ref(program));
        widened.set(b"FontDescriptor".to_vec(), Object::Ref(document.add(Object::Dict(desc))));
        if matches!(self.kind, ProgramKind::Cid) {
            let child = Object::Ref(document.add(Object::Dict(widened)));
            widened = font.clone();
            widened.set(b"DescendantFonts".to_vec(), Object::Array(vec![child]));
        }
        let old = match resolved(document, &font, b"ToUnicode") {
            Some(Object::Stream(s)) => Some(s.decoded().map_err(|_| unavailable())?),
            _ if self.added.iter().any(|a| a.fresh) => Some(EMPTY_CMAP.to_vec()),
            _ => None,
        };
        if let Some(old) = old {
            let map = self.unicode(&old).ok_or_else(unavailable)?;
            widened.set(b"ToUnicode".to_vec(), Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), &map)))));
        }
        let object = document.add(Object::Dict(widened));
        let mut resources = page.dict.get(b"Resources").and_then(|v| document.dict(v)).ok_or_else(unavailable)?;
        let mut all = fonts(document, page)?;
        all.set(self.resource.as_bytes().to_vec(), Object::Ref(object));
        resources.set(b"Font".to_vec(), Object::Dict(all));
        document
            .update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources)))
            .map_err(|_| unavailable())
    }

    /// Only this page's one font entry may differ, and only by exactly the planned extension.
    pub fn preserved(&self, before: &Document, a: &Page, after: &Document, b: &Page) -> bool {
        let (Some(mut left), Some(mut right)) = (crate::fallback::resource_snapshot(before, a), crate::fallback::resource_snapshot(after, b)) else {
            return false;
        };
        let (Some(Object::Dict(mut old)), Some(Object::Dict(mut new))) = (left.remove(b"Font"), right.remove(b"Font")) else {
            return false;
        };
        let key = self.resource.as_bytes();
        let (Some(was), Some(now)) = (old.remove(key).and_then(|v| before.dict(&v)), new.remove(key).and_then(|v| after.dict(&v))) else {
            return false;
        };
        let (Some(was_face), Some(now_face)) = (self.face(before, &was), self.face(after, &now)) else {
            return false;
        };
        let (Some(od), Some(nd)) = (descriptor(before, &was_face), descriptor(after, &now_face)) else {
            return false;
        };
        let file_key = self.kind.file_key();
        let (Some(was_program), Some(now_program)) = (program_of(before, &od, file_key), program_of(after, &nd, file_key)) else {
            return false;
        };
        let unicode = |document: &Document, font: &Dict| match resolved(document, font, b"ToUnicode") {
            Some(Object::Stream(s)) => s.decoded().ok(),
            _ => None,
        };
        let map_ok = match (unicode(before, &was), unicode(after, &now)) {
            (Some(o), Some(n)) => self.unicode(&o) == Some(n),
            (None, Some(n)) => self.added.iter().any(|a| a.fresh) && self.unicode(EMPTY_CMAP) == Some(n),
            (None, None) => !self.added.iter().any(|a| a.fresh),
            _ => false,
        };
        let mut expected = od.clone();
        self.kind.set_descriptor(&mut expected);
        let proof = match &self.kind {
            ProgramKind::Type1(data) => {
                let lengths_ok = match resolved(after, &nd, file_key) {
                    Some(Object::Stream(s)) => [b"Length1", b"Length2", b"Length3"].into_iter().zip(data.lengths).all(|(k, l)| s.dict.int(k) == Some(l as i64)),
                    _ => false,
                };
                lengths_ok && type1::same_face(&was_program, &now_program).is_some()
            }
            ProgramKind::Cff(_) => matches!(resolved(after, &nd, file_key), Some(Object::Stream(s)) if s.dict.name(b"Subtype") == Some(b"Type1C")) && cff::same_face(&was_program, &now_program).is_some(),
            ProgramKind::TrueType => readback(&was_program, &now_program, &self.added),
            ProgramKind::Cid => cid::readback(&was_program, &now_program, &self.added),
        } && same_dict(without(expected, &[file_key]), without(nd, &[file_key]));
        left == right
            && old == new
            && map_ok
            && now_program == self.program
            && proof
            && (!matches!(self.kind, ProgramKind::Cid)
                || same_dict(without(was, &[b"DescendantFonts", b"ToUnicode"]), without(now, &[b"DescendantFonts", b"ToUnicode"])))
            && self.widened(before, &was_face).is_some_and(|w| same_dict(without(w, &[b"FontDescriptor", b"ToUnicode"]), without(now_face, &[b"FontDescriptor", b"ToUnicode"])))
    }
}

/// The installed face a font name means: its PostScript name, or Windows' `Family` / `Family,BoldItalic`.
pub(crate) fn installed<'a>(entries: &'a [Entry], base_font: &str) -> Option<&'a Entry> {
    let key = embedding::face_key(base_font);
    let name = base_font.rsplit('+').next().unwrap_or(base_font);
    let (family, style) = name.split_once(',').unwrap_or((name, ""));
    let family = embedding::face_key(family);
    entries.iter().find(|e| embedding::face_key(&e.postscript) == key).or_else(|| {
        entries.iter().find(|e| {
            embedding::face_key(&e.family) == family && e.bold == style.contains("Bold") && e.italic == style.contains("Italic")
        })
    })
}

/// The named encoding a simple TrueType font's codes start from, when it is one this module widens.
fn base_encoding(document: &Document, font: &Dict) -> Option<Vec<u8>> {
    let name = match resolved(document, font, b"Encoding")? {
        Object::Name(n) => n,
        Object::Dict(d) => d.name(b"BaseEncoding")?.to_vec(),
        _ => return None,
    };
    matches!(name.as_slice(), b"WinAnsiEncoding" | b"MacRomanEncoding").then_some(name)
}

/// fsType bit 8 forbids subsetting.
fn may_subset(program: &[u8]) -> bool {
    FontRef::new(program).is_ok_and(|f| !skrifa::raw::TableProvider::os2(&f).is_ok_and(|t| t.fs_type() & 0x0100 != 0))
}

fn resolved_dict(document: &Document, font: &Dict) -> Option<Dict> {
    match resolved(document, font, b"Encoding") {
        Some(Object::Dict(d)) => Some(d),
        Some(Object::Name(_)) | None => Some(Dict::new()),
        _ => None,
    }
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    pub const INTER: &[u8] = include_bytes!("../../../assets/fonts/Inter-Regular.ttf");
    /// A scratch folder removed on drop, also after a failed assertion.
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("dfv-fonts-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        pub fn put(&self, name: &str, bytes: &[u8]) {
            std::fs::write(self.0.join(name), bytes).unwrap();
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    pub fn patched(edit: impl FnOnce(&mut Tables)) -> Vec<u8> {
        let mut tables = split(INTER).unwrap();
        edit(&mut tables);
        join(&mut tables)
    }
    /// fsType, panose family/serif style, bold, italic and fixed pitch of a copy of Inter.
    pub fn classed(t: &mut Tables, fs_type: u16, panose: [u8; 2], bold: bool, italic: bool, mono: bool) {
        let os2 = t.get_mut(b"OS/2").unwrap();
        put16(os2, 8, fs_type);
        os2[32..34].copy_from_slice(&panose);
        let selection = u16at(os2, 62).unwrap() & !0x21 | if bold { 0x20 } else { 0 } | u16::from(italic);
        put16(os2, 62, selection);
        put16(t.get_mut(b"head").unwrap(), 44, u16::from(bold) | (2 * u16::from(italic)));
        t.get_mut(b"post").unwrap()[12..16].copy_from_slice(&u32::from(mono).to_be_bytes());
    }
    /// What a gid-keeping subsetter leaves of Inter for `keep`: exact glyph slices, empty others.
    pub fn subset(keep: &[char]) -> Vec<u8> {
        subset_of(INTER, keep)
    }
    pub fn subset_of(full: &[u8], keep: &[char]) -> Vec<u8> {
        let mut t = split(full).unwrap();
        let font = FontRef::new(full).unwrap();
        let (loca, glyf) = (offsets(&t).unwrap(), t[b"glyf"].clone());
        let mut want = std::collections::BTreeSet::from([0usize]);
        let mut pairs = BTreeMap::new();
        for c in keep {
            let g = font.charmap().map(*c).unwrap().to_u32() as usize;
            want.insert(g);
            want.extend(components(glyph(&loca, &glyf, g).unwrap()).unwrap().into_iter().map(usize::from));
            pairs.insert(*c as u32, g as u16);
        }
        let (mut data, mut starts) = (Vec::new(), Vec::new());
        for g in 0..glyph_count(&t).unwrap() {
            starts.push(data.len() as u32);
            if want.contains(&g) {
                data.extend(glyph(&loca, &glyf, g).unwrap());
            }
        }
        starts.push(data.len() as u32);
        t.insert(*b"loca", starts.iter().flat_map(|o| o.to_be_bytes()).collect());
        t.insert(*b"glyf", data);
        t.insert(*b"cmap", cmap(&pairs));
        put16(t.get_mut(b"head").unwrap(), 50, 1);
        t.get_mut(b"post").unwrap().truncate(32);
        t.get_mut(b"post").unwrap()[..4].copy_from_slice(&[0, 3, 0, 0]);
        for gone in [b"GSUB", b"GPOS", b"GDEF", b"kern", b"hdmx", b"LTSH", b"VDMX", b"STAT"] {
            t.remove(gone);
        }
        join(&mut t)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;
    use crate::fallback;
    use std::sync::Arc;

    /// Path order would read the narrow face first; proportions put it last.
    #[test]
    fn donors_are_read_nearest_in_proportions_first() {
        let dir = Dir::new("ranked");
        let narrow = patched(|t| {
            let hmtx = t.get_mut(b"hmtx").unwrap();
            for at in (0..hmtx.len() - 3).step_by(4) {
                let advance = u16at(hmtx, at).unwrap() * 4 / 5;
                put16(hmtx, at, advance);
            }
        });
        dir.put("A-Narrow.ttf", &narrow);
        dir.put("B-Same.ttf", INTER);
        let entries = local_fonts::scan(std::slice::from_ref(&dir.0));
        let own = donor_letters(&subset(&['H', 'a', 'm', 'o', 'n']));
        let mut candidates: Vec<&Entry> = entries.iter().collect();
        nearest_first(&mut candidates, &own, &|_| false, false);
        assert!(candidates[0].path.ends_with("B-Same.ttf"));
    }

    fn document() -> Document {
        Document::open(Arc::new(include_bytes!("../../dfv-pdf/tests/fixtures/own_font_paragraph.pdf").to_vec())).unwrap()
    }
    /// Page 0 with a simple WinAnsi TrueType subset `program` under /Sub: widths for ASCII `kept`.
    fn with_font(doc: &mut Document, program: &[u8], kept: &str, to_unicode: bool) -> Page {
        with_named_font(doc, program, kept, to_unicode, "Inter-Regular")
    }
    fn with_named_font(doc: &mut Document, program: &[u8], kept: &str, to_unicode: bool, name: &str) -> Page {
        let name = format!("ABCDEF+{name}");
        let page = pdfcraft_model::pages(doc).remove(0);
        let tables = split(INTER).unwrap();
        let font = FontRef::new(INTER).unwrap();
        let upm = f64::from(u16at(&tables[b"head"], 18).unwrap());
        let widths = (32u8..=126)
            .map(|code| {
                let g = font.charmap().map(code as char).unwrap().to_u32() as usize;
                Object::Real(if kept.contains(code as char) { (f64::from(metric(&tables, g).unwrap().0) * 1000. / upm * 100.).round() / 100. } else { 0. })
            })
            .collect();
        let mut stream = Dict::new();
        stream.set(b"Length1".to_vec(), Object::Int(program.len() as i64));
        let file = doc.add(Object::Stream(Stream::flate(stream, program)));
        let mut desc = Dict::new();
        desc.set(b"Type".to_vec(), Object::name("FontDescriptor"));
        desc.set(b"FontName".to_vec(), Object::name(&name));
        desc.set(b"Flags".to_vec(), Object::Int(32));
        desc.set(b"FontBBox".to_vec(), Object::Array([-200, -300, 1200, 1000].map(Object::Int).to_vec()));
        desc.set(b"ItalicAngle".to_vec(), Object::Int(0));
        desc.set(b"Ascent".to_vec(), Object::Int(900));
        desc.set(b"Descent".to_vec(), Object::Int(-200));
        desc.set(b"CapHeight".to_vec(), Object::Int(700));
        desc.set(b"StemV".to_vec(), Object::Int(80));
        desc.set(b"FontFile2".to_vec(), Object::Ref(file));
        let desc = doc.add(Object::Dict(desc));
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("TrueType"));
        face.set(b"BaseFont".to_vec(), Object::name(&name));
        face.set(b"FirstChar".to_vec(), Object::Int(32));
        face.set(b"LastChar".to_vec(), Object::Int(126));
        face.set(b"Widths".to_vec(), Object::Array(widths));
        face.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        face.set(b"FontDescriptor".to_vec(), Object::Ref(desc));
        if to_unicode {
            let lines: String = kept.chars().map(|c| format!("<{:02X}> <{:04X}>\n", c as u32, c as u32)).collect();
            let map = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <00> <FF> endcodespacerange\n{} beginbfchar\n{lines}endbfchar\nendcmap CMapName currentdict /CMap defineresource pop end end\n", kept.chars().count());
            face.set(b"ToUnicode".to_vec(), Object::Ref(doc.add(Object::Stream(Stream::flate(Dict::new(), map.as_bytes())))));
        }
        let mut all = fonts(doc, &page).unwrap();
        all.set(b"Sub".to_vec(), Object::Dict(face));
        let mut resources = page.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        pdfcraft_model::pages(doc).remove(0)
    }
    /// Page 0 with a CIDFontType2 subset of `kept` under /Sub: Identity-H, CID = GID, and no cmap in the program.
    fn with_cid_font(doc: &mut Document, kept: &str) -> Page {
        let page = pdfcraft_model::pages(doc).remove(0);
        let mut tables = split(&subset(&kept.chars().collect::<Vec<_>>())).unwrap();
        tables.remove(b"cmap");
        let program = join(&mut tables);
        let font = FontRef::new(INTER).unwrap();
        let upm = f64::from(u16at(&tables[b"head"], 18).unwrap());
        let (mut widths, mut lines) = (Vec::new(), BTreeMap::new());
        for c in kept.chars() {
            let g = font.charmap().map(c).unwrap().to_u32() as u16;
            widths.push((g, (f64::from(metric(&tables, g.into()).unwrap().0) * 1000. / upm * 100.).round() / 100.));
            lines.insert(g, format!("<{g:04X}> <{:04X}>\n", c as u32));
        }
        widths.sort_by_key(|w| w.0);
        widths.dedup_by_key(|w| w.0);
        let map = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <0000> <FFFF> endcodespacerange\n{} beginbfchar\n{}endbfchar\nendcmap CMapName currentdict /CMap defineresource pop end end\n", lines.len(), lines.values().cloned().collect::<String>());
        let file = doc.add(Object::Stream(Stream::flate(Dict::new(), &program)));
        let mut desc = Dict::new();
        desc.set(b"Type".to_vec(), Object::name("FontDescriptor"));
        desc.set(b"Flags".to_vec(), Object::Int(4));
        desc.set(b"FontFile2".to_vec(), Object::Ref(file));
        let mut child = Dict::new();
        child.set(b"Type".to_vec(), Object::name("Font"));
        child.set(b"Subtype".to_vec(), Object::name("CIDFontType2"));
        child.set(b"BaseFont".to_vec(), Object::name("ABCDEF+Inter-Regular"));
        child.set(b"W".to_vec(), Object::Array(widths.iter().flat_map(|(g, w)| [Object::Int((*g).into()), Object::Array(vec![Object::Real(*w)])]).collect()));
        child.set(b"FontDescriptor".to_vec(), Object::Ref(doc.add(Object::Dict(desc))));
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("Type0"));
        face.set(b"BaseFont".to_vec(), Object::name("ABCDEF+Inter-Regular"));
        face.set(b"Encoding".to_vec(), Object::name("Identity-H"));
        face.set(b"DescendantFonts".to_vec(), Object::Array(vec![Object::Ref(doc.add(Object::Dict(child)))]));
        face.set(b"ToUnicode".to_vec(), Object::Ref(doc.add(Object::Stream(Stream::flate(Dict::new(), map.as_bytes())))));
        let mut all = fonts(doc, &page).unwrap();
        all.set(b"Sub".to_vec(), Object::Dict(face));
        let mut resources = page.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        pdfcraft_model::pages(doc).remove(0)
    }
    #[test]
    fn identity_h_cid_subset_gains_characters_twice_across_reopen() {
        let dir = Dir::new("cid");
        let entries = catalogue(&dir, "Inter-Regular.ttf", INTER);
        let mut doc = document();
        let mut page = with_cid_font(&mut doc, "Hello World");
        for text in ["Hello ş", "Hello ş€"] {
            assert_eq!(fallback::prove(&doc, &page, "Sub", text).unwrap_err().reason, "missing_glyph");
            let plan = Embedded::plan(&doc, &page, "Sub", text, &entries).unwrap().unwrap();
            let mut staged = doc.clone();
            plan.install(&mut staged, &page).unwrap();
            let widened = pdfcraft_model::pages(&staged).remove(0);
            assert!(plan.preserved(&doc, &page, &staged, &widened));
            doc = Document::open(Arc::new(pdfcraft_cos::write_full(&staged, &Default::default()).unwrap())).unwrap();
            page = pdfcraft_model::pages(&doc).remove(0);
            let metrics = fallback::prove(&doc, &page, "Sub", text).unwrap();
            assert_eq!(metrics.decode(&metrics.encode(text).unwrap()), text);
        }
    }
    #[test]
    fn a_restricted_original_is_not_used_to_extend_a_cid_subset() {
        let dir = Dir::new("cid-restricted");
        let restricted = patched(|t| classed(t, 2, [2, 11], false, false, false));
        let entries = catalogue(&dir, "Inter-Regular.ttf", &restricted);
        let mut doc = document();
        let page = with_cid_font(&mut doc, "Hello World");
        assert_eq!(Embedded::plan(&doc, &page, "Sub", "Hello q", &entries).unwrap_err().reason, "source_font_license");
    }
    struct Rec(String);
    impl skrifa::outline::OutlinePen for Rec {
        fn move_to(&mut self, x: f32, y: f32) {
            self.0 += &format!("M{x},{y};");
        }
        fn line_to(&mut self, x: f32, y: f32) {
            self.0 += &format!("L{x},{y};");
        }
        fn quad_to(&mut self, a: f32, b: f32, x: f32, y: f32) {
            self.0 += &format!("Q{a},{b},{x},{y};");
        }
        fn curve_to(&mut self, a: f32, b: f32, c: f32, d: f32, x: f32, y: f32) {
            self.0 += &format!("C{a},{b},{c},{d},{x},{y};");
        }
        fn close(&mut self) {
            self.0 += "Z;";
        }
    }
    /// The drawn outline of `c`, read by skrifa (composites flattened), and its advance.
    fn drawn(program: &[u8], c: char) -> (String, f32) {
        let font = FontRef::new(program).unwrap();
        let gid = font.charmap().map(c).unwrap();
        let mut pen = Rec(String::new());
        font.outline_glyphs()
            .get(gid)
            .unwrap()
            .draw(skrifa::outline::DrawSettings::unhinted(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default()), &mut pen)
            .unwrap();
        let advance = font.glyph_metrics(skrifa::instance::Size::unscaled(), skrifa::instance::LocationRef::default()).advance_width(gid).unwrap();
        (pen.0, advance)
    }
    fn catalogue(dir: &Dir, file: &str, bytes: &[u8]) -> Vec<Entry> {
        dir.put(file, bytes);
        local_fonts::scan(std::slice::from_ref(&dir.0))
    }

    #[test]
    fn truetype_subset_gains_missing_characters_and_reads_back() {
        let kept = "Hello World";
        let dir = Dir::new("tt");
        let entries = catalogue(&dir, "Inter-Regular.ttf", INTER);
        let mut doc = document();
        let subset = subset(&kept.chars().collect::<Vec<_>>());
        let page = with_font(&mut doc, &subset, kept, true);
        assert_eq!(fallback::prove(&doc, &page, "Sub", "Hello ş€").unwrap_err().reason, "missing_glyph");
        let plan = Embedded::plan(&doc, &page, "Sub", "Hello ş€", &entries).unwrap().unwrap();
        assert_eq!(plan.chars(), vec!['ş', '€']);
        let mut staged = doc.clone();
        plan.install(&mut staged, &page).unwrap();
        let widened = pdfcraft_model::pages(&staged).remove(0);
        assert!(plan.preserved(&doc, &page, &staged, &widened));
        fallback::prove(&staged, &widened, "Sub", "Hello ş€").unwrap();
        // Reopen from bytes: independent readers agree.
        let bytes = pdfcraft_cos::write_incremental(&staged, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(Arc::new(bytes)).unwrap();
        let reopened = pdfcraft_model::pages(&after).remove(0);
        let metrics = Metrics::from_dict(&after, &fallback::font_dict(&after, &reopened, "Sub").unwrap());
        let encoded = metrics.encode("Hello ş€").unwrap();
        assert_eq!(metrics.decode(&encoded), "Hello ş€");
        let font = fallback::font_dict(&after, &reopened, "Sub").unwrap();
        let program = pdfcraft_fonts::pdf::embedded_sfnt(&after, &font).unwrap();
        for c in ['ş', '€'] {
            let (outline, advance) = drawn(&program, c);
            assert_eq!((outline.clone(), advance), drawn(INTER, c), "{c} draws as in the full font");
            let code = u32::from(metrics.encode(&c.to_string()).unwrap()[0]);
            let upm = f64::from(u16at(&split(INTER).unwrap()[b"head"], 18).unwrap());
            assert!((metrics.width(code) * 1000. - f64::from(advance) * 1000. / upm).abs() < 0.01, "{c} width");
        }
        for c in kept.chars().filter(|c| *c != ' ') {
            assert_eq!(drawn(&program, c), drawn(&subset, c), "{c} is unchanged");
        }
        assert!(readback(&subset, &program, &plan.added));
    }

    #[test]
    fn paragraph_extends_its_embedded_face_without_fallback() {
        use crate::transaction::Mutation;
        let dir = Dir::new("paragraph");
        let entries = catalogue(&dir, "Inter-Regular.ttf", INTER);
        let mut doc = document();
        let kept = "Hello world";
        let page = with_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true);
        let stream = doc.add(Object::Stream(Stream::flate(
            Dict::new(), b"BT /Sub 12 Tf 14 TL 60 400 Td (Hello world) Tj T* (Hello world) Tj ET",
        )));
        doc.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Ref(stream))).unwrap();
        let bytes = pdfcraft_cos::write_incremental(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let before = Document::open(Arc::new(bytes)).unwrap();
        let page = pdfcraft_model::pages(&before).remove(0);
        let rows = crate::text_edit::source_lines(&before, 0).unwrap();
        let rect = crate::overlay::displayed_box(&page, &before, rows[0].rect).unwrap();
        let source = "Hello ş world Hello ğ world";
        let command = serde_json::json!({"page":0,"x":(rect[0]+rect[2])/2.,"y":(rect[1]+rect[3])/2.,"new_text":source,"width":150.,"allow_growth":true});
        let mutation = crate::reflow::ParagraphMutation::parse_inner(&before, command.as_object().unwrap(), None, true, || &entries).unwrap();
        let mut after = before.clone();
        let staged = mutation.apply(&mut after, None).unwrap().unwrap();
        assert!(staged.fields["fallback"].is_null());
        let bytes = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(Arc::new(bytes)).unwrap();
        mutation.check(&before, &after).unwrap();
        let page = pdfcraft_model::pages(&after).remove(0);
        fallback::prove(&after, &page, "Sub", source).unwrap();
    }

    #[test]
    fn extension_without_to_unicode_and_repeated_edits_keep_working() {
        let dir = Dir::new("again");
        let entries = catalogue(&dir, "Inter-Regular.ttf", INTER);
        let mut doc = document();
        let page = with_font(&mut doc, &subset(&['H', 'i']), "Hi", false);
        let first = Embedded::plan(&doc, &page, "Sub", "Hiş", &entries).unwrap().unwrap();
        first.install(&mut doc, &page).unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        fallback::prove(&doc, &page, "Sub", "Hiş").unwrap();
        // A later edit extends the already extended copy again.
        let second = Embedded::plan(&doc, &page, "Sub", "Hiş ğ", &entries).unwrap().unwrap();
        assert_eq!(second.chars(), vec!['ğ']);
        second.install(&mut doc, &page).unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        fallback::prove(&doc, &page, "Sub", "Hiş ğ").unwrap();
    }

    #[test]
    fn restricted_and_unavailable_sources_stay_refused() {
        let kept = "Hello";
        let mut doc = document();
        let page = with_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true);
        // fsType 2 (restricted licence) and 4 (preview and print): refused by name, nothing staged.
        for fs_type in [2u16, 4, 0x200] {
            let dir = Dir::new(&format!("lic{fs_type}"));
            let entries = catalogue(&dir, "Inter-Regular.ttf", &patched(|t| classed(t, fs_type, [2, 11], false, false, false)));
            assert!(entries[0].restricted);
            assert_eq!(Embedded::plan(&doc, &page, "Sub", "Hellş", &entries).unwrap_err().reason, "source_font_license");
        }
        // Editable (8) and installable (0) embedding are allowed.
        for fs_type in [0u16, 8] {
            let dir = Dir::new(&format!("ok{fs_type}"));
            let entries = catalogue(&dir, "Inter-Regular.ttf", &patched(|t| classed(t, fs_type, [2, 11], false, false, false)));
            assert!(Embedded::plan(&doc, &page, "Sub", "Hellş", &entries).unwrap().is_some());
        }
        let dir = Dir::new("none");
        let entries = catalogue(&dir, "Inter-Regular.ttf", INTER);
        // No full font anywhere, another family, or a character even the full font lacks.
        assert!(Embedded::plan(&doc, &page, "Sub", "Hellş", &[]).unwrap().is_none());
        let other = local_fonts::scan(&[]);
        assert!(Embedded::plan(&doc, &page, "Sub", "Hellş", &other).unwrap().is_none());
        assert!(Embedded::plan(&doc, &page, "Sub", "Hell漢", &entries).unwrap().is_none());
        assert!(Embedded::plan(&doc, &page, "Sub", "Hell😀", &entries).unwrap().is_none());
        // A subset whose glyphs are not the full font's (here one flipped byte) is not extended.
        let mut broken = split(&subset(&kept.chars().collect::<Vec<_>>())).unwrap();
        let (loca, glyf) = (offsets(&broken).unwrap(), broken.get_mut(b"glyf").unwrap());
        let g = FontRef::new(INTER).unwrap().charmap().map('e').unwrap().to_u32() as usize;
        glyf[loca[g] as usize + 11] ^= 1;
        let mut doc = document();
        let page = with_font(&mut doc, &join(&mut broken), kept, true);
        // Not extended from its own full font, but the installed same-family face still supplies the new letter.
        assert_eq!(Embedded::plan(&doc, &page, "Sub", "Hellş", &entries).unwrap().unwrap().chars(), vec!['ş']);
        // Nothing missing: nothing to do, even with a restricted original.
        assert!(Embedded::plan(&doc, &page, "Sub", "Hello", &entries).unwrap().is_none());
    }

    /// Entries for one installed Inter copy classed as sans, regular, with the given fsType.
    fn donors(dir: &Dir, fs_type: u16, panose: [u8; 2], edit: impl FnOnce(&mut Tables)) -> Vec<Entry> {
        catalogue(dir, "Donor.ttf", &patched(|t| {
            classed(t, fs_type, panose, false, false, false);
            edit(t);
        }))
    }

    #[test]
    fn another_family_supplies_only_the_missing_characters_and_reads_back() {
        let kept = "Hello World";
        let dir = Dir::new("donor");
        // Not the installed family, so the donor is chosen by class, advance and x-height.
        let entries = donors(&dir, 8, [2, 11], |_| {});
        let mut doc = document();
        let subset = subset(&kept.chars().collect::<Vec<_>>());
        let page = with_named_font(&mut doc, &subset, kept, true, "Zeta-Regular");
        let plan = Embedded::plan(&doc, &page, "Sub", "Hello ş€", &entries).unwrap().unwrap();
        assert_eq!(plan.chars(), vec!['ş', '€']);
        let mut staged = doc.clone();
        plan.install(&mut staged, &page).unwrap();
        let widened = pdfcraft_model::pages(&staged).remove(0);
        assert!(plan.preserved(&doc, &page, &staged, &widened));
        fallback::prove(&staged, &widened, "Sub", "Hello ş€").unwrap();
        let font = fallback::font_dict(&staged, &widened, "Sub").unwrap();
        let program = pdfcraft_fonts::pdf::embedded_sfnt(&staged, &font).unwrap();
        let metrics = Metrics::from_dict(&staged, &font);
        assert_eq!(metrics.decode(&metrics.encode("ş€").unwrap()), "ş€");
        for c in ['ş', '€'] {
            assert_eq!(drawn(&program, c), drawn(INTER, c), "{c} is the donor's glyph");
        }
        for c in kept.chars().filter(|c| *c != ' ') {
            assert_eq!(drawn(&program, c), drawn(&subset, c), "{c} is unchanged");
        }
        assert!(readback(&subset, &program, &plan.added));
    }

    #[test]
    fn same_family_is_preferred_and_unsuitable_donors_are_skipped() {
        let kept = "Hello World";
        let mut doc = document();
        let page = with_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true);
        // A restricted, no-subsetting or serif face is never a donor: nothing offered, nothing refused as different.
        for (fs_type, panose) in [(2u16, [2, 11]), (0x100, [2, 11])] {
            let dir = Dir::new(&format!("skip{fs_type}"));
            let other = with_named_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true, "Zeta-Regular");
            let entries = donors(&dir, fs_type, panose, |_| {});
            assert!(Embedded::plan(&doc, &other, "Sub", "Hellş", &entries).unwrap().is_none(), "fsType {fs_type}");
        }
        let dir = Dir::new("serif");
        let other = with_named_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true, "Zeta-Regular");
        assert!(Embedded::plan(&doc, &other, "Sub", "Hellş", &donors(&dir, 0, [2, 2], |_| {})).unwrap().is_none());
        // The same family is used whatever its panose class.
        let dir = Dir::new("family");
        assert_eq!(Embedded::plan(&doc, &page, "Sub", "Hellş", &donors(&dir, 0, [2, 2], |_| {})).unwrap().unwrap().chars(), vec!['ş']);
    }

    #[test]
    fn a_letter_whose_outline_the_subset_emptied_is_missing_and_gets_one() {
        let kept = "Hello World";
        let dir = Dir::new("emptied");
        let entries = donors(&dir, 0, [2, 11], |_| {});
        let mut tables = split(&subset(&kept.chars().collect::<Vec<_>>())).unwrap();
        let full = FontRef::new(INTER).unwrap();
        let map = |c: char| (c as u32, full.charmap().map(c).unwrap().to_u32() as u16);
        tables.insert(*b"cmap", cmap(&kept.chars().chain(['z']).map(map).collect()));
        let mut doc = document();
        let page = with_named_font(&mut doc, &join(&mut tables), kept, false, "Zeta-Regular");
        assert!(fallback::prove(&doc, &page, "Sub", "Hello").is_ok());
        let error = fallback::prove(&doc, &page, "Sub", "Hezzo").err().unwrap();
        assert_eq!((&*error.reason, &error.details["missing"]), ("missing_glyph", &serde_json::json!(["z"])));
        let plan = Embedded::plan(&doc, &page, "Sub", "Hezzo", &entries).unwrap().unwrap();
        plan.install(&mut doc, &page).unwrap();
        assert!(fallback::prove(&doc, &pdfcraft_model::pages(&doc)[0], "Sub", "Hezzo").is_ok());
    }
    #[test]
    fn a_visibly_different_face_is_refused_with_a_typed_reason() {
        let kept = "Hello World";
        let dir = Dir::new("wide");
        // Every advance 20% wider than the source's: far beyond FIT.
        let entries = donors(&dir, 0, [2, 11], |t| {
            let rows = usize::from(u16at(&t[b"hhea"], 34).unwrap());
            for rec in t.get_mut(b"hmtx").unwrap().chunks_exact_mut(4).take(rows) {
                let wider = u16::from_be_bytes([rec[0], rec[1]]) / 5 * 6;
                rec[..2].copy_from_slice(&wider.to_be_bytes());
            }
        });
        let mut doc = document();
        let page = with_named_font(&mut doc, &subset(&kept.chars().collect::<Vec<_>>()), kept, true, "Zeta-Regular");
        let error = Embedded::plan(&doc, &page, "Sub", "Hellş", &entries).unwrap_err();
        assert_eq!(error.reason, "fallback_visibly_different");
        assert!(error.details["width_ratio"].as_f64().unwrap() > 1.1);
        // It may still be offered, and is named; one that differs more is not.
        let near = Embedded::plan_within(&doc, &page, "Sub", "Hellş", &entries, NEAR).unwrap().unwrap();
        assert_eq!(near.chars(), vec!['ş']);
        assert_eq!(error.details["donor"].as_str().unwrap(), entries[0].family);
        assert!(Embedded::plan_within(&doc, &page, "Sub", "Hellş", &entries, 0.15).is_err());
        // A face that does not draw the character is simply not a donor.
        assert!(Embedded::plan(&doc, &page, "Sub", "Hell漢", &entries).unwrap().is_none());
    }
}
