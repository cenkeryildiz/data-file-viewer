//! New letters for embedded Type 1 and bare CFF programs whose original cannot supply them: the outlines of an
//! installed face that measures the same are added as new charstrings. The charstrings, encoding and metrics the
//! program already has keep their bytes (`same_face` proves it), and nothing but the new glyphs comes from the donor.
use super::{Added, Embedded, Entry, FIT, MAX_DONORS, MAX_NEW, ProgramKind, X_HEIGHT, cff, may_subset, name_of, nearest_first, program_of, resolved, type1};
use crate::extend::used;
use crate::fallback::{family, font_dict, math_name, plain_name, prove, want};
use crate::local_fonts;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_fonts::pdf::Metrics;
use pdfcraft_model::Page;
use skrifa::{
    FontRef, MetadataProvider,
    instance::{LocationRef, Size},
    outline::DrawSettings,
    raw::{model::pen::PathElement, ps::string::Sid},
};
use std::{collections::BTreeMap, ops::Range};

/// An outline and its advance, in the units of the program it is for.
pub(super) type Drawn = (Vec<PathElement>, f32);
/// A program's glyphs by name, the glyph names of its own encoding, and its units per em.
pub(super) type Program = (BTreeMap<String, Drawn>, Vec<(u8, String)>, i32);

pub(super) fn donor_glyph(font: &FontRef, upem: i32, c: char) -> Option<Drawn> {
    let gid = font.charmap().map(c)?;
    let size = Size::new(upem as f32);
    let mut path = Vec::new();
    font.outline_glyphs().get(gid)?.draw(DrawSettings::unhinted(size, LocationRef::default()), &mut path).ok()?;
    let width = font.glyph_metrics(size, LocationRef::default()).advance_width(gid)?;
    (width > 0. && path.len() <= 4096).then_some((path, width.round()))
}

/// The inked area of an outline, curves taken as eight chords: at one size it grows with the thickness of the strokes.
pub(super) fn ink(path: &[PathElement]) -> f64 {
    let (mut area, mut start, mut at) = (0., (0f32, 0f32), (0f32, 0f32));
    let mut line = |a: &mut (f32, f32), b: (f32, f32)| {
        area += f64::from(a.0) * f64::from(b.1) - f64::from(b.0) * f64::from(a.1);
        *a = b;
    };
    for e in path {
        match *e {
            PathElement::MoveTo { x, y } => {
                line(&mut at, start);
                (start, at) = ((x, y), (x, y));
            }
            PathElement::LineTo { x, y } => line(&mut at, (x, y)),
            PathElement::QuadTo { cx0, cy0, x, y } => {
                let p = at;
                for t in (1..=8).map(|n| n as f32 / 8.) {
                    let u = 1. - t;
                    let of = |a: f32, b: f32, c: f32| u * u * a + 2. * u * t * b + t * t * c;
                    line(&mut at, (of(p.0, cx0, x), of(p.1, cy0, y)));
                }
            }
            PathElement::CurveTo { cx0, cy0, cx1, cy1, x, y } => {
                let p = at;
                for t in (1..=8).map(|n| n as f32 / 8.) {
                    let u = 1. - t;
                    let of = |a: f32, b: f32, c: f32, d: f32| u * u * u * a + 3. * u * u * t * b + 3. * u * t * t * c + t * t * t * d;
                    line(&mut at, (of(p.0, cx0, cx1, x), of(p.1, cy0, cy1, y)));
                }
            }
            PathElement::Close => line(&mut at, start),
        }
    }
    line(&mut at, start);
    area.abs() / 2.
}

// ---- charstrings -------------------------------------------------------------------------

fn number(out: &mut Vec<u8>, v: i32, type2: bool) -> Option<()> {
    match v {
        -107..=107 => out.push((v + 139) as u8),
        108..=1131 => out.extend([((v - 108) >> 8) as u8 + 247, (v - 108) as u8]),
        -1131..=-108 => out.extend([((-v - 108) >> 8) as u8 + 251, (-v - 108) as u8]),
        _ if type2 => {
            out.push(28);
            out.extend(i16::try_from(v).ok()?.to_be_bytes());
        }
        _ => {
            out.push(255);
            out.extend(v.to_be_bytes());
        }
    }
    Some(())
}
/// The moves, lines and curves of `path` (rmoveto, rlineto and rrcurveto are the same operators in both formats).
fn strokes(out: &mut Vec<u8>, path: &[PathElement], type2: bool) -> Option<()> {
    // `at` is the pen as written, in whole units; `real` the outline's own point, for quadratic curves.
    let (mut at, mut real) = ((0i32, 0i32), (0f32, 0f32));
    for e in path {
        let (points, op) = match *e {
            PathElement::MoveTo { x, y } => (vec![(x, y)], 21),
            PathElement::LineTo { x, y } => (vec![(x, y)], 5),
            PathElement::CurveTo { cx0, cy0, cx1, cy1, x, y } => (vec![(cx0, cy0), (cx1, cy1), (x, y)], 8),
            PathElement::QuadTo { cx0, cy0, x, y } => {
                let toward = |from: f32, c: f32| from + (c - from) * 2. / 3.;
                (vec![(toward(real.0, cx0), toward(real.1, cy0)), (toward(x, cx0), toward(y, cy0)), (x, y)], 8)
            }
            PathElement::Close => {
                if !type2 {
                    out.push(9);
                }
                continue;
            }
        };
        for p in points {
            let next = (p.0.round() as i32, p.1.round() as i32);
            number(out, next.0 - at.0, type2)?;
            number(out, next.1 - at.1, type2)?;
            (at, real) = (next, p);
        }
        out.push(op);
    }
    Some(())
}

// ---- Type 1 ------------------------------------------------------------------------------

fn decrypt(data: &[u8], mut key: u16) -> Vec<u8> {
    data.iter()
        .map(|c| {
            let plain = c ^ (key >> 8) as u8;
            key = u16::from(*c).wrapping_add(key).wrapping_mul(52845).wrapping_add(22719);
            plain
        })
        .collect()
}
fn encrypt(data: &[u8], mut key: u16) -> Vec<u8> {
    data.iter()
        .map(|p| {
            let c = p ^ (key >> 8) as u8;
            key = u16::from(c).wrapping_add(key).wrapping_mul(52845).wrapping_add(22719);
            c
        })
        .collect()
}
fn find(data: &[u8], what: &[u8]) -> Option<usize> {
    data.windows(what.len()).position(|w| w == what)
}
/// The next token at or after `at` and where it ends.
fn token(data: &[u8], mut at: usize) -> Option<(&[u8], usize)> {
    while data.get(at)?.is_ascii_whitespace() {
        at += 1;
    }
    let len = data[at..].iter().skip(1).position(|b| b.is_ascii_whitespace() || *b == b'/').map_or(data.len() - at, |n| n + 1);
    Some((&data[at..at + len], at + len))
}
fn integer(token: &[u8]) -> Option<i64> {
    std::str::from_utf8(token).ok()?.parse().ok()
}
/// `old` with `glyphs` put in front of its /CharStrings entries.
fn extend_type1(old: &[u8], lengths: [usize; 3], glyphs: &[(String, Drawn)]) -> Option<(Vec<u8>, [usize; 3])> {
    let split = lengths[0].checked_add(lengths[1])?;
    let (clear, hidden, tail) = (old.get(..lengths[0])?, old.get(lengths[0]..split)?, old.get(split..)?);
    // shortcut: a private part written in hexadecimal is not found here and stays refused; no PDF producer writes one.
    let private = decrypt(hidden, 55665);
    let pad = match find(&private, b"/lenIV") {
        Some(at) => usize::try_from(integer(token(&private, at + 6)?.0)?).ok()?,
        None => 4,
    };
    let at = find(&private, b"/CharStrings")? + b"/CharStrings".len();
    let (count, count_end) = token(&private, at)?;
    let total = integer(count)? + glyphs.len() as i64;
    let start = count_end + find(private.get(count_end..count_end + 64)?, b"begin")? + b"begin".len();
    // The first entry shows the names this program gives to its read and define operators.
    let (_, name_end) = token(&private, start)?;
    let (length, length_end) = token(&private, name_end)?;
    let (read, read_end) = token(&private, length_end)?;
    let (define, _) = token(&private, read_end + 1 + usize::try_from(integer(length)?).ok()?)?;
    let mut out = private[..count_end - count.len()].to_vec();
    out.extend(total.to_string().bytes());
    out.extend(&private[count_end..start]);
    for (name, (path, width)) in glyphs {
        let mut plain = vec![0; pad];
        number(&mut plain, 0, false)?;
        number(&mut plain, *width as i32, false)?;
        plain.push(13);
        strokes(&mut plain, path, false)?;
        plain.push(14);
        out.extend(format!("\n/{name} {} ", plain.len()).bytes());
        out.extend(read);
        out.push(b' ');
        out.extend(encrypt(&plain, 4330));
        out.push(b' ');
        out.extend(define);
    }
    out.extend(&private[start..]);
    // The four bytes that start the hidden part are kept, so all before the change encrypts to the same bytes.
    let hidden = encrypt(&out, 55665);
    Some(([clear, &hidden, tail].concat(), [lengths[0], hidden.len(), tail.len()]))
}

// ---- CFF ---------------------------------------------------------------------------------

/// The items of the INDEX at `at`, and where it ends.
fn index(data: &[u8], at: usize) -> Option<(Vec<Range<usize>>, usize)> {
    let count = usize::from(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
    if count == 0 {
        return Some((Vec::new(), at + 2));
    }
    let size = usize::from(*data.get(at + 2)?);
    let base = at + 2 + (count + 1) * size;
    let offset = |i: usize| {
        let from = at + 3 + i * size;
        Some(base + data.get(from..from + size)?.iter().fold(0usize, |n, b| n << 8 | usize::from(*b)))
    };
    let items = (0..count).map(|i| Some(offset(i)?..offset(i + 1)?)).collect::<Option<Vec<_>>>()?;
    let end = offset(count)?;
    ((1..=4).contains(&size) && end <= data.len() && items.iter().all(|r| r.start <= r.end)).then_some((items, end))
}
fn write_index(items: &[&[u8]]) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if !items.is_empty() {
        out.push(4);
        let mut at = 1u32;
        out.extend(at.to_be_bytes());
        for item in items {
            at += item.len() as u32;
            out.extend(at.to_be_bytes());
        }
        out.extend(items.concat());
    }
    out
}
/// A DICT's entries: the operator, its numbers and their bytes as written.
fn dict(data: &[u8]) -> Option<Vec<(u16, Vec<f64>, &[u8])>> {
    let (mut out, mut numbers, mut from, mut at) = (Vec::new(), Vec::new(), 0, 0);
    while let Some(&b) = data.get(at) {
        let int = |n: usize| Some(data.get(at + 1..at + 1 + n)?.iter().fold(0i64, |v, b| v << 8 | i64::from(*b)));
        let first = i64::from(b);
        match b {
            0..=21 => {
                let operands = &data[from..at];
                let op = if b == 12 { 0x0c00 | int(1)? as u16 } else { b.into() };
                at += if b == 12 { 2 } else { 1 };
                out.push((op, std::mem::take(&mut numbers), operands));
                from = at;
                continue;
            }
            28 => (numbers.push(f64::from(int(2)? as i16)), at += 3).1,
            29 => (numbers.push(f64::from(int(4)? as i32)), at += 5).1,
            30 => {
                let mut text = String::new();
                'real: loop {
                    at += 1;
                    let byte = *data.get(at)?;
                    for nibble in [byte >> 4, byte & 15] {
                        match nibble {
                            0..=9 => text.push((b'0' + nibble) as char),
                            10 => text.push('.'),
                            11 => text.push('E'),
                            12 => text.push_str("E-"),
                            14 => text.push('-'),
                            _ => break 'real,
                        }
                    }
                }
                at += 1;
                numbers.push(text.parse().ok()?);
            }
            32..=246 => (numbers.push((first - 139) as f64), at += 1).1,
            247..=250 => (numbers.push(((first - 247) * 256 + int(1)? + 108) as f64), at += 2).1,
            251..=254 => (numbers.push((-(first - 251) * 256 - int(1)? - 108) as f64), at += 2).1,
            _ => return None,
        }
    }
    Some(out)
}
const CHARSET: u16 = 15;
const ENCODING: u16 = 16;
const CHARSTRINGS: u16 = 17;
const PRIVATE: u16 = 18;
/// `old` with `glyphs` after its own: a new string list, charset and list of charstrings; every other part is copied.
fn extend_cff(old: &[u8], glyphs: &[(String, Drawn)]) -> Option<Vec<u8>> {
    let font = cff::open(old)?;
    let (_, tops_at) = index(old, usize::from(*old.get(2)?))?;
    let (tops, strings_at) = index(old, tops_at)?;
    let (strings, subrs_at) = index(old, strings_at)?;
    let (_, rest_at) = index(old, subrs_at)?;
    let [top] = tops.as_slice() else { return None };
    let top = dict(&old[top.clone()])?;
    let entry = |op: u16| top.iter().find(|e| e.0 == op).map(|e| e.1.as_slice());
    let whole = |v: f64| (v >= 0. && v.fract() == 0.).then_some(v as usize);
    let list_at = whole(*entry(CHARSTRINGS)?.first()?)?;
    let [size, private_at] = entry(PRIVATE)? else { return None };
    let (size, private_at) = (whole(*size)?, whole(*private_at)?);
    let private = dict(old.get(private_at..private_at.checked_add(size)?)?)?;
    let of = |op: u16| private.iter().find(|e| e.0 == op).and_then(|e| e.1.first().copied());
    let nominal = of(21).unwrap_or(0.);
    let (own, list_end) = index(old, list_at)?;

    let charset = font.charset()?;
    let mut sids = (1..font.num_glyphs()).map(|g| Some(charset.string_id(g.into()).ok()?.to_u16())).collect::<Option<Vec<_>>>()?;
    let mut names: Vec<&[u8]> = strings.into_iter().map(|r| &old[r]).collect();
    let mut charstrings: Vec<Vec<u8>> = Vec::new();
    for (name, (path, width)) in glyphs {
        let known = (0..391 + names.len() as u16).find(|s| {
            let i = usize::from(*s);
            if i < 391 { Sid::new(*s).resolve_standard().is_ok_and(|n| n == name.as_bytes()) } else { names[i - 391] == name.as_bytes() }
        });
        sids.push(known.unwrap_or_else(|| {
            names.push(name.as_bytes());
            390 + names.len() as u16
        }));
        let mut out = Vec::new();
        // The width comes first, as its distance from the nominal one (a whole number in every program seen).
        number(&mut out, (f64::from(*width) - nominal).round() as i32, true)?;
        strokes(&mut out, path, true)?;
        out.push(14);
        charstrings.push(out);
    }
    // The old list goes, unless the private part and its subroutines (found by their distance) stand on its two sides.
    let subrs = of(19).and_then(whole).map_or(private_at, |d| private_at + d);
    let gone = if (private_at < list_at) == (subrs < list_at) && list_at >= rest_at { list_at..list_end } else { rest_at..rest_at };
    let strings = write_index(&names);
    let build = |base: usize, charset_at: usize, charstrings_at: usize| {
        let moved = |at: usize| Some(base + at.checked_sub(rest_at)? - if at >= gone.end { gone.len() } else { 0 });
        let mut out = Vec::new();
        let int = |out: &mut Vec<u8>, v: usize| {
            out.push(29);
            out.extend((v as u32).to_be_bytes());
        };
        for (op, numbers, bytes) in &top {
            match *op {
                CHARSET => continue,
                CHARSTRINGS => int(&mut out, charstrings_at),
                PRIVATE => {
                    int(&mut out, size);
                    int(&mut out, moved(private_at)?);
                }
                ENCODING if *numbers.first()? > 1. => int(&mut out, moved(whole(numbers[0])?)?),
                _ => out.extend(*bytes),
            }
            if *op > 255 {
                out.push(12);
            }
            out.push(*op as u8);
        }
        int(&mut out, charset_at);
        out.push(CHARSET as u8);
        Some(write_index(&[&out]))
    };
    // Every offset is written in five bytes, so the length of the first part does not depend on them.
    let base = tops_at + build(rest_at, 0, 0)?.len() + strings.len() + (rest_at - subrs_at);
    let charset_at = base + (old.len() - rest_at) - gone.len();
    let charstrings_at = charset_at + 1 + 2 * sids.len();
    let list: Vec<&[u8]> = own.into_iter().map(|r| &old[r]).chain(charstrings.iter().map(Vec::as_slice)).collect();
    let mut out = old[..tops_at].to_vec();
    out.extend(build(base, charset_at, charstrings_at)?);
    out.extend(strings);
    out.extend(&old[subrs_at..gone.start]);
    out.extend(&old[gone.end..]);
    out.push(0);
    out.extend(sids.iter().flat_map(|s| s.to_be_bytes()));
    out.extend(write_index(&list));
    Some(out)
}

// ---- donor -------------------------------------------------------------------------------

/// The names Latin Modern and TeX Gyre give to the faces they redraw, for the Computer Modern and URW names TeX embeds.
/// Latin Modern has not every size: the nearest usual ones follow.
fn twins(name: &str) -> Vec<String> {
    for (stem, gyre) in [("URWPalladioL-", "Pagella"), ("NimbusRomNo9L-", "Termes"), ("NimbusSanL-", "Heros"), ("CenturySchL-", "Schola"), ("URWBookmanL-", "Bonum")] {
        if let Some(style) = name.strip_prefix(stem) {
            let bold = ["Bold", "Medi", "DemiBold"].iter().any(|b| style.starts_with(b));
            let slanted = style.contains("Ital") || style.contains("Obli");
            let style = match (bold, slanted) {
                (false, false) => "Regular",
                (true, false) => "Bold",
                (false, true) => "Italic",
                (true, true) => "BoldItalic",
            };
            return vec![format!("TeXGyre{gyre}-{style}")];
        }
    }
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, size) = name.split_at(name.len() - digits);
    let Ok(size) = size.parse::<u32>() else { return Vec::new() };
    let (sort, style) = match stem {
        "CMR" | "SFRM" => ("Roman", "Regular"),
        "CMBX" | "SFBX" => ("Roman", "Bold"),
        "CMTI" | "SFTI" => ("Roman", "Italic"),
        "CMBXTI" | "SFBI" => ("Roman", "BoldItalic"),
        "CMSL" | "SFSL" => ("RomanSlant", "Regular"),
        "CMSS" | "SFSS" => ("Sans", "Regular"),
        "CMSSBX" | "SFSX" => ("Sans", "Bold"),
        "CMSSI" | "SFSI" => ("Sans", "Oblique"),
        "CMTT" | "SFTT" => ("Mono", "Regular"),
        _ => return Vec::new(),
    };
    // The SF fonts write their size in hundredths.
    let size = if stem.starts_with("SF") { (size + 50) / 100 } else { size };
    let mut sizes = vec![size, 10, 12];
    sizes.dedup();
    sizes.iter().map(|s| format!("LM{sort}{s}-{style}")).collect()
}

/// A donor's letters are made at most this much larger or smaller: beyond it their stems look too heavy or too light.
pub(super) const RESIZE: f64 = 0.15;
fn sized((path, width): Drawn, by: f32) -> Drawn {
    if by == 1. {
        return (path, width);
    }
    let path = path.into_iter().map(|e| match e {
        PathElement::MoveTo { x, y } => PathElement::MoveTo { x: x * by, y: y * by },
        PathElement::LineTo { x, y } => PathElement::LineTo { x: x * by, y: y * by },
        PathElement::QuadTo { cx0, cy0, x, y } => PathElement::QuadTo { cx0: cx0 * by, cy0: cy0 * by, x: x * by, y: y * by },
        PathElement::CurveTo { cx0, cy0, cx1, cy1, x, y } => {
            PathElement::CurveTo { cx0: cx0 * by, cy0: cy0 * by, cx1: cx1 * by, cy1: cy1 * by, x: x * by, y: y * by }
        }
        PathElement::Close => PathElement::Close,
    });
    (path.collect(), (width * by).round())
}

/// Donor/source ratios of advance, x-height (cap height when no such letter is held) and stroke weight over what both draw.
fn fit(own: &BTreeMap<String, Drawn>, upem: i32, donor: &FontRef) -> Option<(f64, f64, f64)> {
    let (mut widths, mut small, mut large, mut inks) = ([0.; 2], [0.; 2], [0.; 2], [0.; 2]);
    for (name, ours) in own {
        let Some(c) = read_fonts::ps::agl::name_to_char(name).filter(char::is_ascii_alphanumeric) else { continue };
        let Some(theirs) = donor_glyph(donor, upem, c) else { continue };
        for (n, drawn) in [ours, &theirs].into_iter().enumerate() {
            widths[n] += f64::from(drawn.1);
            inks[n] += ink(&drawn.0);
            if X_HEIGHT.contains(c) {
                small[n] += super::top(&drawn.0);
            } else if c.is_ascii_uppercase() {
                large[n] += super::top(&drawn.0);
            }
        }
    }
    let height = if small[0] > 0. { small } else { large };
    (widths[0] > 0. && height[0] > 0. && inks[0] > 0.).then(|| {
        let (width, height) = (widths[1] / widths[0], height[1] / height[0]);
        (width, height, inks[1] / inks[0] / (width * height))
    })
}

/// Outlines of `missing` from the face that fits best: a redrawing of the same design, the same family, then the class.
/// `Err` when some face has the letters but would look different.
fn donated(
    own: &BTreeMap<String, Drawn>,
    upem: i32,
    base_font: &str,
    class: crate::fallback::Want,
    missing: &[char],
    entries: &[Entry],
    limit: f64,
) -> Result<Option<Vec<Drawn>>, ErrorBody> {
    let name = type1::face(base_font);
    let own_family = family(base_font);
    let related = |e: &Entry| family(&e.postscript) == own_family;
    let mut nearest: Option<(f64, f64, f64, String)> = None;
    let mut best: Option<((bool, bool, f64), Vec<Drawn>)> = None;
    let mut measure = |bytes: Vec<u8>, face: &str, other: bool| {
        let Some(font) = FontRef::new(&bytes).ok().filter(|f| local_fonts::editable(f) && may_subset(&bytes)) else { return false };
        let Some(drawn) = missing.iter().map(|c| donor_glyph(&font, upem, *c)).collect::<Option<Vec<_>>>() else { return false };
        let Some((width, height, weight)) = fit(own, upem, &font) else { return false };
        let mut off = (width - 1.).abs().max((height - 1.).abs());
        // A face of the same proportions that draws its letters larger or smaller is brought to the size of the source's.
        let resized = off > FIT && (height - 1.).abs() <= RESIZE;
        if resized {
            off = (width / height - 1.).abs();
        }
        if off > limit || !super::SAME_WEIGHT.contains(&weight) {
            if nearest.as_ref().is_none_or(|n| off < (n.0 - 1.).abs().max((n.1 - 1.).abs())) {
                nearest = Some((width, height, weight, face.to_owned()));
            }
            return false;
        }
        let rank = (other, resized, off);
        if best.as_ref().is_none_or(|b| rank < b.0) {
            let factor = if resized { (1. / height) as f32 } else { 1. };
            best = Some((rank, drawn.into_iter().map(|d| sized(d, factor)).collect()));
        }
        true
    };
    // An offer names the one face it was given.
    let same_design = limit <= FIT && std::iter::once(name.to_owned()).chain(twins(name)).any(|twin| {
        let installed = entries.iter().find(|e| e.postscript == twin && !e.restricted).and_then(local_fonts::read);
        installed.or_else(|| local_fonts::tex_otf(&twin)).is_some_and(|bytes| measure(bytes, &twin, false))
    });
    if !same_design {
        let mut candidates: Vec<&Entry> = entries
            .iter()
            .filter(|e| {
                !e.restricted
                    && e.bold == class.bold
                    && e.italic == class.italic
                    && (related(e) || (e.mono == class.mono && (class.mono || e.serif == Some(class.serif))))
            })
            .collect();
        let letters = own.iter().filter_map(|(name, (path, width))| {
            let c = read_fonts::ps::agl::name_to_char(name).filter(char::is_ascii_alphanumeric)?;
            Some((c, f64::from(*width) / f64::from(upem), super::top(path) / f64::from(upem)))
        }).collect::<Vec<_>>();
        nearest_first(&mut candidates, &letters, &related, true);
        for entry in candidates.into_iter().take(MAX_DONORS) {
            // Nearest first: the first that fits is taken.
            if local_fonts::read(entry).is_some_and(|bytes| measure(bytes, &entry.family, !related(entry))) {
                break;
            }
        }
    }
    match (best, nearest) {
        (Some((_, drawn)), _) => Ok(Some(drawn)),
        (None, Some((width, height, weight, face))) => Err(super::unlike(&face, [width, height, weight], missing)),
        (None, None) => Ok(None),
    }
}

// ---- PDF side ----------------------------------------------------------------------------

/// The glyph name each code draws: /Differences, else the named encoding, else the program's own.
fn code_names(document: &Document, font: &Dict, metrics: &Metrics, builtin: &[(u8, String)]) -> Option<BTreeMap<u8, String>> {
    let (named, differences) = match resolved(document, font, b"Encoding") {
        None => (false, Vec::new()),
        Some(Object::Name(_)) => (true, Vec::new()),
        Some(Object::Dict(d)) => (d.contains(b"BaseEncoding"), match resolved(document, &d, b"Differences") {
            Some(Object::Array(items)) => items,
            None => Vec::new(),
            _ => return None,
        }),
        _ => return None,
    };
    let mut names: BTreeMap<u8, String> = if named {
        let mut buffer = [0; 32];
        (32..=255u8)
            .filter_map(|code| {
                let text = metrics.text_of(code.into())?;
                let name = read_fonts::ps::agl::char_to_name(text.chars().next()?, &mut buffer)?.to_owned();
                Some((code, name))
            })
            .collect()
    } else {
        builtin.iter().cloned().collect()
    };
    let mut code = 0i64;
    for item in differences {
        match item {
            Object::Int(n) => code = n,
            Object::Name(n) => {
                names.insert(u8::try_from(code).ok()?, String::from_utf8(n).ok()?);
                code += 1;
            }
            _ => return None,
        }
    }
    Some(names)
}

pub(super) fn plan(
    document: &Document,
    page: &Page,
    resource: &str,
    text: &str,
    desc: &Dict,
    entries: &[Entry],
    limit: f64,
) -> Result<Option<Embedded>, ErrorBody> {
    let font = font_dict(document, page, resource)?;
    let metrics = Metrics::from_dict(document, &font);
    if math_name(&plain_name(&metrics.base_font)) || !font.contains(b"Widths") {
        return Ok(None);
    }
    let old_type1 = desc.contains(b"FontFile");
    let key: &[u8] = if old_type1 { b"FontFile" } else { b"FontFile3" };
    let lengths = match resolved(document, desc, key) {
        Some(Object::Stream(s)) if old_type1 => [b"Length1", b"Length2", b"Length3"].map(|k| s.dict.int(k).and_then(|n| usize::try_from(n).ok()).unwrap_or(0)),
        Some(Object::Stream(s)) if s.dict.name(b"Subtype") == Some(b"Type1C") => [0; 3],
        _ => return Ok(None),
    };
    let Some(old) = program_of(document, desc, key) else { return Ok(None) };
    let read = |program: &[u8]| if old_type1 { type1::drawn(program) } else { cff::drawn(program) };
    let Some((own, builtin, upem)) = read(&old).filter(|p| (250..=4096).contains(&p.2)) else { return Ok(None) };
    let Some(names) = code_names(document, &font, &metrics, &builtin) else { return Ok(None) };

    let mut missing = Vec::new();
    for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
        if missing.contains(&c) {
            continue;
        }
        match prove(document, page, resource, &c.to_string()) {
            Ok(_) => {}
            Err(e) if e.reason == "missing_glyph" => missing.push(c),
            Err(_) => return Ok(None),
        }
    }
    if missing.is_empty() || missing.len() > MAX_NEW {
        return Ok(None);
    }
    // Code 0xDB of the Mac table is not a euro in a PDF.
    let currency = super::base_encoding(document, &font).is_some_and(|base| base == b"MacRomanEncoding");
    let mut taken: Vec<u8> = Vec::new();
    // Codes the encoding leaves free: the ones no encoding names first, then any other this font and page do not use.
    let free = crate::extend::FREE.into_iter().chain(128..=255).chain((1..32).filter(|c| !matches!(c, 9 | 10 | 13)));
    let codes = type1::page_codes(document, page, resource);
    let drawn_here = |code: u8| codes.map_or_else(|| used(document, page, code), |codes| codes[usize::from(code)]);
    let mut free = free.filter(|c| !names.contains_key(c) && metrics.text_of((*c).into()).is_none() && !drawn_here(*c));
    let mut added = Vec::new();
    for c in missing {
        let known = names.iter().find(|(code, name)| {
            !taken.contains(code) && (c != '€' || **code != 0xDB || !currency) && metrics.text_of(u32::from(**code)).is_some_and(|t| t.chars().eq([c])) && read_fonts::ps::agl::name_to_char(name) == Some(c)
        });
        let (code, name, fresh) = match known {
            // The page draws this code although the program has no glyph for it: adding one would change that text.
            Some((code, name)) if !own.contains_key(name) && drawn_here(*code) => return Ok(None),
            Some((code, name)) => (*code, name.clone(), false),
            None => {
                // The font's text map may already give this letter a code the program has no glyph for (pdfTeX maps the whole
                // encoding); a glyph on any other code would not be the one the new text is written with.
                let written = metrics.encode(&c.to_string()).filter(|b| b.len() == 1).map(|b| b[0]);
                let mapped = written.into_iter().chain((1..=255).filter(|code| metrics.text_of((*code).into()).is_some_and(|t| t.chars().eq([c]))));
                let mapped = mapped.into_iter().find(|code| !names.contains_key(code) && !taken.contains(code) && !drawn_here(*code));
                // Last, a code the base encoding names for a letter this program has no glyph for and the page does not draw.
                let idle = || {
                    (33..=255).find(|code| {
                        !taken.contains(code) && !drawn_here(*code) && (c != '€' || *code != 0xDB || !currency) && names.get(code).is_none_or(|n| !own.contains_key(n))
                    })
                };
                let Some(code) = mapped.or_else(|| free.find(|code| !taken.contains(code))).or_else(idle) else { return Ok(None) };
                let held = own.keys().find(|n| read_fonts::ps::agl::name_to_char(n) == Some(c));
                (code, held.cloned().unwrap_or_else(|| name_of(c)), true)
            }
        };
        taken.push(code);
        added.push(Added { c, code: code.into(), name, width: 0., fresh });
    }
    let wanted: Vec<char> = added.iter().filter(|a| !own.contains_key(&a.name)).map(|a| a.c).collect();
    let mut drawn = Vec::new();
    if !wanted.is_empty() {
        let class = want(document, &font, &metrics, &plain_name(&metrics.base_font));
        let Some(outlines) = donated(&own, upem, &metrics.base_font, class, &wanted, entries, limit)? else { return Ok(None) };
        let named = added.iter().filter(|a| !own.contains_key(&a.name)).map(|a| a.name.clone());
        drawn = named.zip(outlines).collect::<Vec<_>>();
    }
    for a in &mut added {
        let of = own.get(&a.name).or_else(|| drawn.iter().find(|d| d.0 == a.name).map(|d| &d.1));
        a.width = of.map_or(0., |d| f64::from(d.1) * 1000. / f64::from(upem));
    }
    let charset = match resolved(document, desc, b"CharSet") {
        Some(Object::String(s)) => {
            let mut set = s.bytes;
            // Also a glyph the program held but its /CharSet left out, which is now written.
            for a in &added {
                if !set.split(|b| *b == b'/').any(|n| n == a.name.as_bytes()) {
                    set.extend([b"/", a.name.as_bytes()].concat());
                }
            }
            Some(set)
        }
        _ => None,
    };
    let extended = match (drawn.is_empty(), old_type1) {
        (true, _) => Some((old.clone(), lengths)),
        (_, true) => extend_type1(&old, lengths, &drawn),
        _ => extend_cff(&old, &drawn).map(|p| (p, lengths)),
    };
    let Some((program, lengths)) = extended else { return Ok(None) };
    // Read back: the old glyphs are the same outlines, and each new one is there with its advance.
    let same = if old_type1 { type1::same_face(&old, &program) } else { cff::same_face(&old, &program) };
    let kept = same.is_some()
        && read(&program).is_some_and(|(now, codes, _)| {
            // The program may name codes of letters it left out: one of them now draws its letter, where the page drew nothing with it.
            builtin.iter().all(|old| codes.contains(old))
                && codes.iter().all(|new| builtin.contains(new) || drawn.iter().any(|d| d.0 == new.1) && !drawn_here(new.0))
                && now.len() == own.len() + drawn.len()
                && added.iter().all(|a| now.get(&a.name).is_some_and(|(path, width)| (f64::from(*width) * 1000. / f64::from(upem) - a.width).abs() < 0.5 && (a.c.is_whitespace() || !path.is_empty())))
        });
    let kind = if old_type1 { ProgramKind::Type1(type1::Type1Data { lengths, charset }) } else { ProgramKind::Cff(charset) };
    // With no /Encoding the program's own names are written out beside the new ones (`Embedded::widened`).
    Ok(kept.then(|| Embedded { resource: resource.to_owned(), program, added, kind, builtin: if font.contains(b"Encoding") { Vec::new() } else { builtin } }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_and_hidden_text_round_trip() {
        for v in [0, 107, -107, 108, 1131, -108, -1131, 1132, -2000] {
            for type2 in [false, true] {
                let mut out = Vec::new();
                number(&mut out, v, type2).unwrap();
                let read = match out[0] {
                    b @ 32..=246 => i32::from(b) - 139,
                    b @ 247..=250 => (i32::from(b) - 247) * 256 + i32::from(out[1]) + 108,
                    b @ 251..=254 => -(i32::from(b) - 251) * 256 - i32::from(out[1]) - 108,
                    28 => i32::from(i16::from_be_bytes([out[1], out[2]])),
                    _ => i32::from_be_bytes(out[1..5].try_into().unwrap()),
                };
                assert_eq!(read, v);
            }
        }
        assert_eq!(decrypt(&encrypt(b"/CharStrings 3 dict", 55665), 55665), b"/CharStrings 3 dict");
    }

    #[test]
    fn tex_names_lead_to_their_redrawn_faces() {
        assert_eq!(twins("CMR12"), ["LMRoman12-Regular", "LMRoman10-Regular", "LMRoman12-Regular"]);
        assert_eq!(twins("SFSX1440")[0], "LMSans14-Bold");
        assert_eq!(twins("URWPalladioL-BoldItal"), ["TeXGyrePagella-BoldItalic"]);
        assert_eq!(twins("NimbusRomNo9L-MediItal"), ["TeXGyreTermes-BoldItalic"]);
        assert!(twins("CMMI10").is_empty() && twins("Helvetica").is_empty());
    }

    /// The same design drawn a tenth smaller takes a donor's letter a tenth smaller too; a narrower one is no match.
    #[test]
    fn a_donors_letter_is_brought_to_the_size_of_the_text() {
        let dir = super::super::fixtures::Dir::new("sized");
        let bytes = super::super::fixtures::patched(|t| super::super::fixtures::classed(t, 0, [2, 11], false, false, false));
        let path = dir.0.join("Donor.ttf");
        std::fs::write(&path, &bytes).unwrap();
        let entries = [Entry { path, family: "Donor".into(), postscript: "Donor-Regular".into(), bold: false, italic: false, mono: false, serif: Some(false), restricted: false }];
        let class = crate::fallback::Want { mono: false, serif: false, bold: false, italic: false };
        let font = FontRef::new(&bytes).unwrap();
        let own = |narrow: f32| {
            "Helowrd".chars().map(|c| (c.to_string(), sized(donor_glyph(&font, 1000, c).unwrap(), 0.9))).map(|(n, d)| (n, (d.0, d.1 * narrow))).collect::<BTreeMap<_, _>>()
        };
        let got = donated(&own(1.), 1000, "Zeta-Regular", class, &['x'], &entries, FIT).unwrap().unwrap();
        let full = donor_glyph(&font, 1000, 'x').unwrap();
        assert!((got[0].1 / full.1 - 0.9).abs() < 0.01, "{} {}", got[0].1, full.1);
        assert_eq!(donated(&own(0.85), 1000, "Zeta-Regular", class, &['x'], &entries, FIT).unwrap_err().reason, "fallback_visibly_different");
        // The same letters in strokes a third as heavy: no match, however near the face may be.
        let thin = own(1.).into_iter().map(|(n, (path, width))| {
            let inner = sized((path.clone(), width), 0.8).0;
            // The outline and, inside it, a smaller one turned round, which leaves a hollow letter.
            let mut hollow = path;
            let points = inner.iter().filter_map(|e| match *e {
                PathElement::MoveTo { x, y } | PathElement::LineTo { x, y } | PathElement::QuadTo { x, y, .. } | PathElement::CurveTo { x, y, .. } => Some((x, y)),
                PathElement::Close => None,
            }).collect::<Vec<_>>();
            for (i, (x, y)) in points.into_iter().rev().enumerate() {
                hollow.push(if i == 0 { PathElement::MoveTo { x, y } } else { PathElement::LineTo { x, y } });
            }
            (n, (hollow, width))
        }).collect::<BTreeMap<_, _>>();
        let error = donated(&thin, 1000, "Zeta-Regular", class, &['x'], &entries, super::super::NEAR).unwrap_err();
        assert!(error.reason == "fallback_visibly_different" && error.details["weight_ratio"].as_f64().unwrap() > 1.33);
    }

    /// A Type 1 program of three glyphs written here, so no font file of the machine is needed.
    fn small_type1() -> (Vec<u8>, [usize; 3]) {
        let square = |w: f32, s: f32| -> Drawn {
            (vec![PathElement::MoveTo { x: 50., y: 0. }, PathElement::LineTo { x: 50., y: s }, PathElement::LineTo { x: 50. + s, y: s }, PathElement::LineTo { x: 50. + s, y: 0. }, PathElement::Close], w)
        };
        let clear = b"%!PS-AdobeFont-1.0: Tiny\n11 dict begin\n/FontName /Tiny def\n/PaintType 0 def\n/FontType 1 def\n/FontMatrix [0.001 0 0 0.001 0 0] readonly def\n/Encoding 256 array\n0 1 255 {1 index exch /.notdef put} for\ndup 97 /a put\nreadonly def\n/FontBBox {0 0 1000 1000} readonly def\ncurrentdict end\ncurrentfile eexec\n".to_vec();
        let mut private = b"0000dup /Private 8 dict dup begin\n/RD {string currentfile exch readstring pop} executeonly def\n/ND {def} executeonly def\n/NP {put} executeonly def\n/BlueValues [] def\n/password 5839 def\n2 index /CharStrings 2 dict dup begin\n".to_vec();
        for (name, (path, width)) in [(".notdef", (vec![], 300.)), ("a", square(500., 400.))] {
            let mut plain = vec![0; 4];
            number(&mut plain, 0, false).unwrap();
            number(&mut plain, width as i32, false).unwrap();
            plain.push(13);
            strokes(&mut plain, &path, false).unwrap();
            plain.push(14);
            private.extend(format!("/{name} {} RD ", plain.len()).bytes());
            private.extend(encrypt(&plain, 4330));
            private.extend(b" ND\n");
        }
        private.extend(b"end\nend\nreadonly put\nnoaccess put\ndup/FontName get exch definefont pop\nmark currentfile closefile\n");
        let hidden = encrypt(&private, 55665);
        let lengths = [clear.len(), hidden.len(), 0];
        ([clear, hidden].concat(), lengths)
    }

    #[test]
    fn a_type1_program_gains_a_glyph_twice_and_keeps_its_own() {
        let (mut program, mut lengths) = small_type1();
        let first = type1::drawn(&program).unwrap();
        assert_eq!(first.0.len(), 2);
        assert!(type1::names(&program).unwrap().contains(b"a".as_slice()));
        let curve = vec![PathElement::MoveTo { x: 10., y: -200. }, PathElement::QuadTo { cx0: 400., cy0: 1300., x: 700., y: 0. }, PathElement::Close];
        for (n, name) in ["gbreve", "Euro"].into_iter().enumerate() {
            let old = program.clone();
            (program, lengths) = extend_type1(&old, lengths, &[(name.to_owned(), (curve.clone(), 712.))]).unwrap();
            assert_eq!(lengths.iter().sum::<usize>(), program.len());
            type1::same_face(&old, &program).unwrap();
            let (glyphs, builtin, _) = type1::drawn(&program).unwrap();
            assert_eq!((glyphs.len(), builtin), (3 + n, first.1.clone()));
            assert_eq!(glyphs[name].1, 712.);
            assert!(!glyphs[name].0.is_empty());
        }
    }

    /// A bare CFF of two glyphs: standard strings, a format 0 charset and an encoding of its own.
    fn small_cff() -> Vec<u8> {
        let glyph = |width: i32, s: i32| {
            let mut out = Vec::new();
            number(&mut out, width - 400, true).unwrap();
            for v in [50, 0] { number(&mut out, v, true).unwrap(); }
            out.push(21);
            for (x, y) in [(0, s), (s, 0), (0, -s)] {
                number(&mut out, x, true).unwrap();
                number(&mut out, y, true).unwrap();
                out.push(5);
            }
            out.push(14);
            out
        };
        let (notdef, a) = (glyph(300, 100), glyph(500, 400));
        let list = write_index(&[&notdef, &a]);
        let mut private = Vec::new();
        number(&mut private, 400, true).unwrap();
        private.push(21);
        let (charset, encoding) = ([0, 0, 66], [0, 1, 97]);
        let head = [vec![1, 0, 4, 4], write_index(&[b"ABCDEF+Tiny"])].concat();
        let top = |at: usize| {
            let mut out = Vec::new();
            let places = [(vec![at], CHARSET), (vec![at + 3], ENCODING), (vec![at + 6], CHARSTRINGS), (vec![private.len(), at + 6 + list.len()], PRIVATE)];
            for (values, op) in places {
                for v in values {
                    out.push(29);
                    out.extend((v as u32).to_be_bytes());
                }
                out.push(op as u8);
            }
            write_index(&[&out])
        };
        let at = head.len() + top(0).len() + 2 + 2;
        [head, top(at), vec![0, 0, 0, 0], charset.to_vec(), encoding.to_vec(), list, private].concat()
    }

    #[test]
    fn a_cff_program_gains_a_glyph_twice_and_keeps_its_own() {
        let mut program = small_cff();
        let first = cff::drawn(&program).unwrap();
        assert_eq!((first.0.len(), first.1.clone()), (2, vec![(97, "a".to_owned())]));
        let curve = vec![PathElement::MoveTo { x: 10., y: -200. }, PathElement::CurveTo { cx0: 0., cy0: 600., cx1: 900., cy1: 1300., x: 700., y: 0. }, PathElement::Close];
        // One name outside the standard strings, one inside them.
        for (n, name) in ["gbreve", "germandbls"].into_iter().enumerate() {
            let old = program.clone();
            program = extend_cff(&old, &[(name.to_owned(), (curve.clone(), 712.))]).unwrap();
            cff::same_face(&old, &program).unwrap();
            let (glyphs, builtin, _) = cff::drawn(&program).unwrap();
            assert_eq!((glyphs.len(), builtin), (3 + n, first.1.clone()));
            assert_eq!(glyphs[name].1, 712.);
        }
    }
}
