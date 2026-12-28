//! Read-only text repair for simple embedded TrueType fonts whose codes the document
//! leaves unexplained (the pinned reader then falls back to WinAnsi: a `fi` glyph drawn at
//! code 0x85 reads as an ellipsis). Mirrors the frozen `pdf_glyphs` rules that are sound:
//! the font program's own glyph name (`post`) is trusted only for codes that neither
//! `/ToUnicode` nor `/Differences` explain. In a font whose codes are arbitrary (its own
//! ToUnicode disagrees with WinAnsi) an unexplained, unnamed glyph reads U+FFFD rather than a
//! guessed letter. Edit paths keep the raw layer; reading, selection, search and quotes use this.
//! The same proof applies to simple fonts in visible normal annotation appearances and
//! horizontal Identity-H TrueType descendants whose character codes equal glyph IDs.
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image, InterpreterCache,
    InterpreterSettings, Paint, PathDrawMode, SoftMask, TransformExt,
    font::Glyph,
    hayro_cmap::{BfString, CMap},
    hayro_syntax::Pdf,
    interpret_page,
};
use kurbo::{Affine, BezPath, Point, Rect};
use pdfcraft_cos::{Document, Object};
use pdfcraft_model::Page;
use pdfcraft_render::text::PageText;
use read_fonts::ps::agl;
use skrifa::{
    FontRef, GlyphId, MetadataProvider,
    instance::{LocationRef, Size},
    raw::{
        TableProvider,
        tables::{
            cmap::CmapSubtable,
            glyf::{Glyph as GlyfGlyph, PointFlags},
        },
        types::Point as FontPoint,
    },
};
use std::collections::{HashMap, HashSet};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;
use unicode_normalization::UnicodeNormalization;

const MAX_FONTS: usize = 64;
const MAX_RESOURCE_OBJECTS: usize = 256;
const MAX_DECODED_BYTES: usize = 32 << 20;
const MAX_PROGRAM_BYTES: usize = 16 << 20;
const MAX_CMAP_BYTES: usize = 1 << 20;
const MAX_CMAP_ENTRIES: usize = 70_000;
const MAX_RECORDS: usize = crate::text::MAX_TEXT_CHARS;

const TEX_NAMES: [(&str, &str); 15] = [
    ("negationslash", "\u{2215}"),
    ("epsilon1", "\u{3b5}"),
    ("rho1", "\u{3f1}"),
    ("theta1", "\u{3d1}"),
    ("pi1", "\u{3d6}"),
    ("sigma1", "\u{3c2}"),
    ("phi1", "\u{3d5}"),
    ("lessorequalslant", "\u{2a7d}"),
    ("greaterorequalslant", "\u{2a7e}"),
    ("arrowhookleft", "\u{21a9}"),
    ("arrowhookright", "\u{21aa}"),
    ("circledot", "\u{2299}"),
    ("circleminus", "\u{2296}"),
    ("triangleleft", "\u{25c1}"),
    ("triangleright", "\u{25b7}"),
];
const TEX_SUFFIXES: [&str; 10] = [
    "displaydisplay",
    "display",
    "textstyle",
    "text",
    "bigg",
    "Bigg",
    "big",
    "Big",
    "1",
    "2",
];

/// What the document itself says about one simple TrueType program.
struct Plan {
    to_unicode: Option<CMap>,
    differences: HashSet<u32>,
    arbitrary: bool,
    identity: bool,
    unicode_digest: Option<String>,
}

impl Plan {
    fn explains(&self, code: u32) -> bool {
        self.differences.contains(&code)
            || self
                .to_unicode
                .as_ref()
                .and_then(|cmap| cmap.lookup_bf_string(code))
                .is_some_and(|text| text != BfString::Char('\0'))
    }
}

/// Ligatures worth proposing from shape: only pairs real fonts really ligate.
const LIGATURES: [&str; 13] = [
    "ffi", "ffl", "ff", "fi", "fl", "ft", "fj", "ti", "tt", "st", "si", "sp", "Th",
];
const MAX_POINTS: usize = 4096;

/// An explained letter of the font: its character, outline points and advance.
type Letter = (char, Vec<(i32, i32)>, f64);

/// Fraction of `points` that lie within `tolerance` of some point of `other`.
fn near(points: &[(i32, i32)], other: &[(i32, i32)], tolerance: i32) -> f64 {
    let hit = points
        .iter()
        .filter(|(x, y)| {
            other
                .iter()
                .any(|(a, b)| (x - a).abs() <= tolerance && (y - b).abs() <= tolerance)
        })
        .count();
    hit as f64 / points.len().max(1) as f64
}

/// A name that identifies a glyph by position, not by what it is.
fn placeholder(name: &str) -> bool {
    let digits = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    name.is_empty()
        || name == ".notdef"
        || ["glyph", "index", "cid", "gid", "g", "G"]
            .iter()
            .any(|prefix| name.strip_prefix(prefix).is_some_and(digits))
        || name.strip_prefix("uni").is_some_and(|hex| {
            hex.len() == 4
                && hex.starts_with(['e', 'E', 'f', 'F'])
                && hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

/// A glyph name as the text it stands for (Adobe Glyph List, then TeX size suffixes).
fn name_text(name: &str) -> Option<String> {
    if placeholder(name) {
        return None;
    }
    let lookup = |name: &str| {
        TEX_NAMES
            .iter()
            .find(|(tex, _)| *tex == name)
            .map(|(_, text)| (*text).to_owned())
            .or_else(|| {
                Some(agl::name_to_chars(name).collect::<String>()).filter(|s| !s.is_empty())
            })
    };
    let text = lookup(name).or_else(|| {
        TEX_SUFFIXES.iter().find_map(|suffix| {
            name.strip_suffix(suffix)
                .filter(|stem| !stem.is_empty())
                .and_then(lookup)
        })
    })?;
    // Private-use and control scalars would look like a recovery without being one.
    text.chars()
        .all(|c| !c.is_control() && !('\u{e000}'..='\u{f8ff}').contains(&c))
        .then_some(text)
}

/// One font program being repaired: which codes draw each glyph, and what its names say.
struct Program<'a> {
    font: FontRef<'a>,
    codes: HashMap<u32, Vec<u8>>,
    code_gid: HashMap<u8, u32>,
}

impl<'a> Program<'a> {
    fn new(data: &'a [u8], identity: bool) -> Option<Self> {
        let font = FontRef::new(data).ok()?;
        if identity { return Some(Self { font, codes: HashMap::new(), code_gid: HashMap::new() }); }
        let cmap = font.cmap().ok()?;
        let mut codes: HashMap<u32, Vec<u8>> = HashMap::new();
        let mut code_gid: HashMap<u8, u32> = HashMap::new();
        let mut seen = HashSet::new();
        let mut work = 0usize;
        for record in cmap.encoding_records() {
            let Ok(table) = record.subtable(cmap.offset_data()) else {
                continue;
            };
            // Format 0 (the usual Macintosh subtable) has no iterator of its own.
            let pairs: Vec<(u32, GlyphId)> = match &table {
                CmapSubtable::Format0(flat) => flat
                    .glyph_id_array()
                    .iter()
                    .enumerate()
                    .map(|(code, gid)| (code as u32, GlyphId::new(u32::from(*gid))))
                    .collect(),
                other => other.iter().take(MAX_CMAP_ENTRIES).collect(),
            };
            for (point, gid) in pairs {
                work += 1;
                if work > MAX_CMAP_ENTRIES {
                    return None;
                }
                // A symbol subtable addresses the same bytes through 0xF000.
                let code = if (0xf000..=0xf0ff).contains(&point) {
                    point - 0xf000
                } else {
                    point
                };
                if gid != GlyphId::NOTDEF
                    && let Ok(code) = u8::try_from(code)
                    && seen.insert(code)
                {
                    codes.entry(gid.to_u32()).or_default().push(code);
                    code_gid.insert(code, gid.to_u32());
                }
            }
        }
        Some(Self {
            font,
            codes,
            code_gid,
        })
    }

    /// The text this glyph says when the document does not explain its code(s).
    fn recover(&self, plan: &Plan, gid: u32) -> Option<String> {
        if plan.identity {
            if gid == 0 || gid > u32::from(u16::MAX) || plan.explains(gid) { return None; }
            return skrifa::GlyphNames::new(&self.font).get(GlyphId::new(gid))
                .filter(|name| !name.is_synthesized()).and_then(|name| name_text(name.as_str()));
        }
        let codes = self.codes.get(&gid)?;
        // Which code drew it is unknown here: any explained candidate leaves the reader's text.
        if codes.iter().any(|code| plan.explains(u32::from(*code))) {
            return None;
        }
        let names = skrifa::GlyphNames::new(&self.font);
        names
            .get(GlyphId::new(gid))
            .filter(|name| !name.is_synthesized())
            .and_then(|name| name_text(name.as_str()))
            .or_else(|| {
                // Shape evidence only where the font's codes are arbitrary, and a hole beats a guess.
                plan.arbitrary
                    .then(|| self.shape_text(plan, gid))
                    .map(|found| found.unwrap_or_else(|| "\u{fffd}".to_owned()))
            })
    }

    /// No glyph of this font has anything to recover, so no page drawn with it can change.
    fn inert(&self, plan: &Plan) -> bool {
        if plan.identity {
            let count = self.font.maxp().map_or(u16::MAX, |m| m.num_glyphs());
            return (1..=u32::from(count)).all(|gid| self.recover(plan, gid).is_none());
        }
        self.codes.keys().all(|gid| self.recover(plan, *gid).is_none())
    }

    /// Outline points of a simple glyph, moved to its own minimum corner.
    fn points(&self, gid: u32) -> Option<Vec<(i32, i32)>> {
        let glyf = self.font.glyf().ok()?;
        let loca = self.font.loca(None).ok()?;
        let Some(GlyfGlyph::Simple(simple)) = loca.get_glyf(GlyphId::new(gid), &glyf).ok()? else {
            return None;
        };
        let count = simple.num_points();
        if count == 0 || count > MAX_POINTS {
            return None;
        }
        let mut points = vec![FontPoint { x: 0i32, y: 0i32 }; count];
        simple
            .read_points_fast(&mut points, &mut vec![PointFlags::default(); count])
            .ok()?;
        let (x0, y0) = (
            points.iter().map(|p| p.x).min()?,
            points.iter().map(|p| p.y).min()?,
        );
        Some(points.iter().map(|p| (p.x - x0, p.y - y0)).collect())
    }

    fn advance(&self, gid: u32) -> Option<f32> {
        self.font
            .glyph_metrics(Size::unscaled(), LocationRef::default())
            .advance_width(GlyphId::new(gid))
            .filter(|a| a.is_finite() && *a > 0.0)
    }

    /// A ligature composite read as the letters it starts with: its first component's outline
    /// must match one of this font's own explained letters decisively, and the advance must pick
    /// exactly one ligature built from that letter. Anything weaker is not an answer.
    fn shape_text(&self, plan: &Plan, gid: u32) -> Option<String> {
        let glyf = self.font.glyf().ok()?;
        let loca = self.font.loca(None).ok()?;
        let Some(GlyfGlyph::Composite(composite)) = loca.get_glyf(GlyphId::new(gid), &glyf).ok()?
        else {
            return None;
        };
        let lead = composite
            .components()
            .next()
            .map(|c| u32::from(c.glyph.to_u16()))?;
        if composite.components().count() < 2 {
            return None;
        }
        let advance = f64::from(self.advance(gid)?);
        let lead = self.points(lead)?;
        let upem = self.font.head().ok()?.units_per_em().max(1);
        let tolerance = i32::from((upem / 80).max(6));
        let cmap = plan.to_unicode.as_ref()?;
        // The letters this very font explains, at its own weight.
        let mut known: Vec<Letter> = Vec::new();
        for code in 0..=255u8 {
            let Some(BfString::Char(letter)) = cmap.lookup_bf_string(u32::from(code)) else {
                continue;
            };
            let Some(&letter_gid) = self.code_gid.get(&code) else {
                continue;
            };
            if known.iter().all(|(c, ..)| *c != letter)
                && let (Some(points), Some(width)) =
                    (self.points(letter_gid), self.advance(letter_gid))
            {
                known.push((letter, points, f64::from(width)));
            }
        }
        let (mut best, mut best_score, mut runner_up) = (None, 0.0f64, 0.0f64);
        for (letter, points, _) in &known {
            let score = near(points, &lead, tolerance).min(near(&lead, points, tolerance));
            if score > best_score {
                (best, runner_up, best_score) = (Some(*letter), best_score, score);
            } else if score > runner_up {
                runner_up = score;
            }
        }
        let best = best?;
        if best_score < 0.45 || runner_up > best_score * 0.5 {
            return None;
        }
        let width = |c: char| known.iter().find(|(k, ..)| *k == c).map(|(.., w)| *w);
        let mut scored: Vec<(f64, &str)> = LIGATURES
            .iter()
            .filter(|lig| lig.starts_with(best))
            .filter_map(|lig| {
                let total = lig.chars().map(width).sum::<Option<f64>>()?;
                Some(((total - advance).abs() / advance, *lig))
            })
            .collect();
        scored.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (first, rest) = scored.split_first()?;
        // A ligature sets a little tighter than its parts, and far closer than whatever is next.
        (first.0 <= 0.06 && rest.first().is_none_or(|next| next.0 >= first.0 * 3.0))
            .then(|| first.1.to_owned())
    }
}

/// Page and Form resources have separate names; retain the actual font objects, never names.
/// An incomplete inventory cannot rule out conflicting encodings, so budgets disable repair.
fn font_entries(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<Option<Vec<Object>>, ErrorBody> {
    let mut pending = page
        .dict
        .get(b"Resources")
        .cloned()
        .into_iter()
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut visited = 0;
    // The pinned text renderer includes visible annotation appearances, choosing
    // the normal state named by /AS. Collect those font resources in the same inventory.
    if let Some(annotations) = page.dict.get(b"Annots").map(|v| document.resolve(v)) {
        let Some(annotations) = annotations.as_array() else { return Ok(None); };
        for entry in annotations {
            control.map_or(Ok(()), ExecutionControl::check)?;
            visited += 1;
            if visited > MAX_RESOURCE_OBJECTS { return Ok(None); }
            let annotation = document.resolve(entry);
            let Some(annotation) = annotation.as_dict() else { return Ok(None); };
            if annotation.int(b"F").unwrap_or(0) & (2 | 32) != 0 { continue; }
            let Some(ap) = annotation.get(b"AP").and_then(|v| document.dict(v)) else { continue; };
            let Some(normal) = ap.get(b"N").map(|v| document.resolve(v)) else { continue; };
            let appearance = match normal.as_ref() {
                Object::Stream(_) => Some(normal.clone()),
                Object::Dict(states) => annotation.name(b"AS").and_then(|state| states.get(state)).map(|v| document.resolve(v)),
                _ => None,
            };
            if let Some(Object::Stream(stream)) = appearance.as_deref() && let Some(resources) = stream.dict.get(b"Resources") {
                pending.push(resources.clone());
            }
        }
    }
    while let Some(resource) = pending.pop() {
        control.map_or(Ok(()), ExecutionControl::check)?;
        if let Object::Ref(reference) = &resource
            && !seen.insert(reference.num)
        {
            continue;
        }
        visited += 1;
        if visited > MAX_RESOURCE_OBJECTS {
            return Ok(None);
        }
        let resource = document.resolve(&resource);
        let Some(resource) = resource.as_dict() else {
            continue;
        };
        if let Some(fonts) = resource.get(b"Font").map(|v| document.resolve(v))
            && let Some(fonts) = fonts.as_dict()
        {
            for (_, entry) in fonts.iter().take(MAX_FONTS + 1) {
                entries.push(entry.clone());
                if entries.len() > MAX_FONTS {
                    return Ok(None);
                }
            }
        }
        if let Some(objects) = resource.get(b"XObject").map(|v| document.resolve(v))
            && let Some(objects) = objects.as_dict()
        {
            for (_, object) in objects.iter().take(MAX_RESOURCE_OBJECTS + 1) {
                visited += 1;
                if visited > MAX_RESOURCE_OBJECTS {
                    return Ok(None);
                }
                let object = document.resolve(object);
                if let Object::Stream(form) = object.as_ref()
                    && form.dict.name(b"Subtype") == Some(b"Form")
                    && let Some(child) = form.dict.get(b"Resources")
                {
                    pending.push(child.clone());
                }
            }
        }
    }
    Ok(Some(entries))
}

/// A declared mapping that cannot be fully read is not evidence of an unexplained code.
fn unicode_map(
    document: &Document,
    font: &pdfcraft_cos::Dict,
    decoded: &mut usize,
) -> Result<(Option<CMap>, Option<String>), ()> {
    let Some(object) = font.get(b"ToUnicode") else {
        return Ok((None, None));
    };
    let object = document.resolve(object);
    let Object::Stream(stream) = object.as_ref() else {
        return Err(());
    };
    if stream.dict.contains(b"UseCMap") {
        return Err(());
    }
    let data = stream.decoded_within(MAX_CMAP_BYTES).map_err(|_| ())?;
    *decoded = decoded.saturating_add(data.len());
    if *decoded > MAX_DECODED_BYTES || data.windows(7).any(|bytes| bytes == b"usecmap") {
        return Err(());
    }
    CMap::parse(&data, |_| None).map(|map| (Some(map), Some(crate::verify::digest(&data)))).ok_or(())
}

/// Simple embedded TrueType fonts, keyed by the SHA-256 of their program.
fn plans(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<HashMap<String, (Rc<Vec<u8>>, Plan)>, ErrorBody> {
    let mut out: HashMap<String, (Rc<Vec<u8>>, Plan)> = HashMap::new();
    let mut ambiguous = HashSet::new();
    let Some(fonts) = font_entries(document, page, control)? else {
        return Ok(out);
    };
    let mut decoded = 0usize;
    'fonts: for entry in &fonts {
        control.map_or(Ok(()), ExecutionControl::check)?;
        let font = document.resolve(entry);
        let Some(font) = font.as_dict() else { continue };
        let (descriptor, identity, eligible) = match font.name(b"Subtype") {
            Some(b"TrueType") => (font.get(b"FontDescriptor").and_then(|v| document.dict(v)), false, true),
            Some(b"Type0") => {
                let Some(descendants) = font.get(b"DescendantFonts").map(|v| document.resolve(v)) else { continue; };
                let Some([descendant]) = descendants.as_array().map(Vec::as_slice) else { return Ok(HashMap::new()); };
                let Some(descendant) = document.dict(descendant) else { continue; };
                let identity = font.name(b"Encoding") == Some(b"Identity-H") && descendant.name(b"Subtype") == Some(b"CIDFontType2")
                    && (!descendant.contains(b"CIDToGIDMap") || descendant.name(b"CIDToGIDMap") == Some(b"Identity"));
                (descendant.get(b"FontDescriptor").and_then(|v| document.dict(v)), true, identity)
            }
            _ => continue,
        };
        let Some(descriptor) = descriptor else { continue; };
        let program = descriptor
            .get(b"FontFile2")
            .map(|v| document.resolve(v));
        let Some(Object::Stream(stream)) = program.as_deref() else {
            continue;
        };
        let at = match descriptor.get(b"FontFile2") {
            Some(Object::Ref(at)) => Some(*at),
            _ => None,
        };
        let Some((digest, program)) = unpacked(document, at, stream) else {
            continue;
        };
        decoded += program.len();
        if decoded > MAX_DECODED_BYTES {
            return Ok(HashMap::new());
        }
        if !eligible { ambiguous.insert(digest); continue; }
        let (to_unicode, unicode_digest) = match unicode_map(document, font, &mut decoded) {
            Ok(map) => map,
            Err(()) => {
                ambiguous.insert(digest);
                continue;
            }
        };
        let mut differences = HashSet::new();
        if let Some(encoding) = font.get(b"Encoding").map(|v| document.resolve(v))
            && let Some(list) = encoding.as_dict().and_then(|d| d.get(b"Differences"))
        {
            let list = document.resolve(list);
            let Some(list) = list.as_array().filter(|a| a.len() <= 1024) else {
                ambiguous.insert(digest);
                continue;
            };
            let mut code = 0i64;
            for item in list {
                match document.resolve(item).as_ref() {
                    Object::Name(_) if (0..=255).contains(&code) => {
                        differences.insert(u32::try_from(code).unwrap_or(u32::MAX));
                        code += 1;
                    }
                    Object::Int(value) if (0..=255).contains(value) => code = *value,
                    _ => {
                        ambiguous.insert(digest);
                        continue 'fonts;
                    }
                }
            }
        }
        // Codes handed out in order of first use: where the font's own ToUnicode contradicts
        // WinAnsi over the ASCII range, WinAnsi is not what its unexplained codes mean.
        let (shared, disagree) = to_unicode.as_ref().map_or((0, 0), |cmap| {
            (0x20u32..=0x7e)
                .filter_map(|code| match cmap.lookup_bf_string(code)? {
                    BfString::Char(c) => Some(c != char::from_u32(code).unwrap_or('\0')),
                    BfString::String(s) => Some(s.chars().count() != 1),
                })
                .fold((0, 0), |(n, d), differs| (n + 1, d + usize::from(differs)))
        });
        let plan = Plan {
            arbitrary: !identity && shared >= 8 && disagree * 10 > shared * 3,
            to_unicode,
            differences,
            identity,
            unicode_digest,
        };
        // Two fonts sharing one program but explained differently cannot be told apart by glyph.
        match out.get(&digest) {
            Some((_, old))
                if old.differences != plan.differences
                    || old.arbitrary != plan.arbitrary
                    || old.identity != plan.identity
                    || (old.identity && old.unicode_digest != plan.unicode_digest)
                    || (!old.identity && (0..=255).any(|code| {
                        old.to_unicode
                            .as_ref()
                            .and_then(|cmap| cmap.lookup_bf_string(code))
                            != plan
                                .to_unicode
                                .as_ref()
                                .and_then(|cmap| cmap.lookup_bf_string(code))
                    })) =>
            {
                ambiguous.insert(digest);
            }
            Some(_) => {}
            None => {
                out.insert(digest, (program, plan));
            }
        }
    }
    for digest in ambiguous {
        out.remove(&digest);
    }
    Ok(out)
}

struct Record {
    quad: [[f32; 2]; 4],
    shown: String,
    missing: bool,
    digest: String,
    gid: u32,
}

struct Trace<'a> {
    /// Digest of each font to look for, and whether it is an identity font.
    wanted: &'a HashMap<String, bool>,
    keys: HashMap<u128, Option<String>>,
    records: Vec<Record>,
    error: Option<ErrorBody>,
    marked_depth: usize,
    marked_seen: bool,
    truncated: bool,
    control: Option<&'a ExecutionControl>,
}

impl<'a> Device<'a> for Trace<'_> {
    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        _: &Paint<'a>,
        _: &GlyphDrawMode,
    ) {
        if self.error.is_some() {
            return;
        }
        if let Some(control) = self.control
            && let Err(error) = control.check()
        {
            self.error = Some(error);
            return;
        }
        let Glyph::Outline(outline) = glyph else {
            return;
        };
        if self.records.len() >= MAX_RECORDS {
            self.truncated = true;
            return;
        }
        if outline.is_vertical() { return; }
        let key = outline.font_cache_key();
        let wanted = self.wanted;
        let digest = self.keys.entry(key).or_insert_with(|| {
            let font = outline.font_data()?;
            let digest = crate::verify::digest(font.data.as_ref().as_ref());
            wanted.contains_key(&digest).then_some(digest)
        });
        let Some(digest) = digest.clone() else { return };
        let identity = wanted.get(&digest) == Some(&true);
        let shown = match outline.as_unicode() {
            Some(BfString::Char(c)) => c.to_string(),
            Some(BfString::String(s)) => s,
            None if identity => String::new(),
            None => return,
        };
        let missing = shown.is_empty() || shown.chars().all(char::is_control);
        if missing && (!identity || self.marked_depth != 0) { return; }
        // The pinned text device's em box, so the glyph can be found again exactly.
        let t = transform * glyph_transform;
        let advance = outline
            .advance_width()
            .filter(|a| *a > 0.0)
            .map(f64::from)
            .unwrap_or_else(|| {
                use kurbo::Shape;
                outline.outline().bounding_box().width().max(500.0)
            });
        let em = Rect::new(0.0, -200.0, advance, 800.0);
        let corners = [
            (em.x0, em.y0),
            (em.x1, em.y0),
            (em.x1, em.y1),
            (em.x0, em.y1),
        ]
        .map(|(x, y)| t * Point::new(x, y));
        self.records.push(Record {
            quad: corners.map(|p| [p.x as f32, p.y as f32]),
            shown,
            missing,
            digest,
            gid: outline.glyph_id().to_u32(),
        });
    }
    fn begin_marked_content(&mut self, _: &[u8], _: Option<i32>) {
        self.marked_depth = self.marked_depth.saturating_add(1);
        self.marked_seen = true;
    }
    fn actual_text(&mut self, _: &[u8]) { self.marked_seen = true; }
    fn end_marked_content(&mut self) { self.marked_depth = self.marked_depth.saturating_sub(1); }
    fn draw_image(&mut self, _: Image<'a, '_>, _: Affine) {}
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn bits(quad: &[[f32; 2]; 4]) -> [u32; 8] {
    std::array::from_fn(|i| quad[i / 2][i % 2].to_bits())
}

thread_local! {
    /// The document last read, opened once for all its pages.
    static OPEN: RefCell<Option<Opened>> = const { RefCell::new(None) };
    /// The pages of the document last searched.
    static PAGES: RefCell<Option<(Arc<Vec<u8>>, Rc<Vec<Page>>)>> = const { RefCell::new(None) };
    /// The font programs of the document last read, unpacked, with their digests.
    static PROGRAMS: RefCell<Programs> = RefCell::new(Programs::default());
    /// `Program::inert` by the content that decides it.
    static INERT: RefCell<HashMap<InertKey, bool>> = RefCell::new(HashMap::new());
}
#[derive(Default)]
struct Programs {
    bytes: Option<Arc<Vec<u8>>>,
    by_ref: HashMap<pdfcraft_cos::ObjRef, (String, Rc<Vec<u8>>)>,
    size: usize,
}
type InertKey = (String, Option<String>, Vec<u32>, bool, bool);

/// The document's pages, listed once: a search asks for them at every page.
pub fn pages(document: &Document) -> Rc<Vec<Page>> {
    if document.is_modified() {
        return Rc::new(pdfcraft_model::pages(document));
    }
    PAGES.with_borrow_mut(|slot| {
        let bytes = document.bytes();
        match slot {
            Some((known, pages)) if Arc::ptr_eq(known, bytes) => Rc::clone(pages),
            _ => {
                let pages = Rc::new(pdfcraft_model::pages(document));
                *slot = Some((Arc::clone(bytes), Rc::clone(&pages)));
                pages
            }
        }
    })
}

/// A font program and its digest. Pages share fonts, so one that is an object of its own is kept.
fn unpacked(
    document: &Document,
    at: Option<pdfcraft_cos::ObjRef>,
    stream: &pdfcraft_cos::Stream,
) -> Option<(String, Rc<Vec<u8>>)> {
    // An edited document still has the bytes it was opened from.
    let at = at.filter(|_| !document.is_modified());
    PROGRAMS.with_borrow_mut(|kept| {
        let bytes = document.bytes();
        if kept.bytes.as_ref().is_none_or(|b| !Arc::ptr_eq(b, bytes)) {
            *kept = Programs { bytes: Some(Arc::clone(bytes)), ..Programs::default() };
        }
        if let Some(known) = at.and_then(|at| kept.by_ref.get(&at)) {
            return Some(known.clone());
        }
        let program = Rc::new(stream.decoded_within(MAX_PROGRAM_BYTES).ok()?);
        let found = (crate::verify::digest(&program), program);
        if let Some(at) = at {
            if kept.size + found.1.len() > MAX_DECODED_BYTES {
                kept.by_ref.clear();
                kept.size = 0;
            }
            kept.size += found.1.len();
            kept.by_ref.insert(at, found.clone());
        }
        Some(found)
    })
}

fn opened(document: &Document) -> Option<Opened> {
    OPEN.with_borrow_mut(|slot| {
        let bytes = document.bytes();
        if slot.as_ref().is_none_or(|o| !Arc::ptr_eq(&o.0, bytes)) {
            *slot = None; // the old document goes before the new one is read
            *slot = Some(Arc::new((Arc::clone(bytes), Pdf::new(Arc::clone(bytes)).ok()?)));
        }
        slot.clone()
    })
}

fn inert(digest: &str, data: &[u8], plan: &Plan) -> bool {
    let mut differences: Vec<u32> = plan.differences.iter().copied().collect();
    differences.sort_unstable();
    let key = (digest.to_owned(), plan.unicode_digest.clone(), differences, plan.arbitrary, plan.identity);
    if let Some(known) = INERT.with_borrow(|m| m.get(&key).copied()) {
        return known;
    }
    let found = Program::new(data, plan.identity).is_none_or(|p| p.inert(plan));
    INERT.with_borrow_mut(|m| {
        if m.len() >= 4096 {
            m.clear();
        }
        m.insert(key, found);
    });
    found
}

type Opened = Arc<(Arc<Vec<u8>>, Pdf)>;
type Wanted = HashMap<String, (Rc<Vec<u8>>, Plan)>;

/// The fonts of a page whose glyphs may need repair.
fn suspects(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<Wanted, ErrorBody> {
    let mut wanted = plans(document, page, control)?;
    wanted.retain(|digest, (data, plan)| !inert(digest, data, plan));
    Ok(wanted)
}

/// Where a page shows glyphs of the suspect fonts.
struct Traced {
    records: Vec<Record>,
    marked_seen: bool,
    truncated: bool,
}

/// `None` when the page cannot be interpreted. Needs no `Document`, so it can run beside the lane.
fn trace(
    open: &Opened,
    index: usize,
    wanted: &HashMap<String, bool>,
    control: Option<&ExecutionControl>,
) -> Result<Option<Traced>, ErrorBody> {
    let Some(selected) = open.1.pages().get(index) else {
        return Ok(None);
    };
    let (width, height) = selected.render_dimensions();
    let cache = InterpreterCache::new();
    let mut context = Context::new(
        selected.initial_transform(true).to_kurbo(),
        Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        &cache,
        selected.xref(),
        InterpreterSettings::default(),
    );
    let mut trace = Trace {
        wanted,
        keys: HashMap::new(),
        records: Vec::new(),
        error: None,
        marked_depth: 0,
        marked_seen: false,
        truncated: false,
        control,
    };
    let finished = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        interpret_page(selected, &mut context, &mut trace)
    }));
    if let Some(error) = trace.error.take() {
        return Err(error);
    }
    Ok(finished.is_ok().then_some(Traced {
        records: trace.records,
        marked_seen: trace.marked_seen,
        truncated: trace.truncated,
    }))
}

fn identities(wanted: &Wanted) -> HashMap<String, bool> {
    wanted
        .iter()
        .map(|(digest, (_, plan))| (digest.clone(), plan.identity))
        .collect()
}

/// The trace of a page a search has not reached yet, on a thread of its own: it takes as long as
/// reading the page's text. Dropping it stops and joins the thread.
pub struct Ahead {
    page: usize,
    wanted: Wanted,
    stop: ExecutionControl,
    thread: Option<JoinHandle<Option<Traced>>>,
}

impl Ahead {
    pub fn new(document: &Document, page: &Page, index: usize) -> Option<Self> {
        let wanted = suspects(document, page, None).ok()?;
        if wanted.is_empty() {
            return None;
        }
        let (open, identities, stop) = (opened(document)?, identities(&wanted), ExecutionControl::default());
        let control = stop.clone();
        let thread = std::thread::Builder::new()
            .name("search-trace".into())
            .spawn(move || trace(&open, index, &identities, Some(&control)).ok().flatten())
            .ok()?;
        Some(Self { page: index, wanted, stop, thread: Some(thread) })
    }

    fn wait(mut self, control: Option<&ExecutionControl>) -> Result<(Wanted, Option<Traced>), ErrorBody> {
        while self.thread.as_ref().is_some_and(|t| !t.is_finished()) {
            control.map_or(Ok(()), ExecutionControl::check)?;
            std::thread::sleep(Duration::from_micros(200));
        }
        let traced = self.thread.take().and_then(|t| t.join().ok()).flatten();
        Ok((std::mem::take(&mut self.wanted), traced))
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.stop.cancel();
            let _ = thread.join();
        }
    }
}

/// Repair the layer's glyph text for fonts with unexplained codes. Any non-cancellation
/// failure leaves the reader's text exactly as it was. `ahead` is this page's trace, if begun.
pub fn repair(
    document: &Document,
    page: &Page,
    index: usize,
    text: Arc<PageText>,
    ahead: Option<Ahead>,
    control: Option<&ExecutionControl>,
) -> Result<Arc<PageText>, ErrorBody> {
    let (wanted, traced) = match ahead.filter(|ahead| ahead.page == index) {
        Some(ahead) => ahead.wait(control)?,
        None => (suspects(document, page, control)?, None),
    };
    if wanted.is_empty() || (text.glyphs.is_empty() && !wanted.values().any(|(_, plan)| plan.identity)) {
        return Ok(text);
    }
    let traced = match traced {
        Some(traced) => Some(traced),
        None => match opened(document) {
            Some(open) => trace(&open, index, &identities(&wanted), control)?,
            None => None,
        },
    };
    let Some(trace) = traced else {
        return Ok(text);
    };
    let mut by_quad: HashMap<[u32; 8], Vec<usize>> = HashMap::new();
    for (index, glyph) in text.glyphs.iter().enumerate() {
        by_quad.entry(bits(&glyph.quad)).or_default().push(index);
    }
    let mut programs: HashMap<&str, Option<Program<'_>>> = HashMap::new();
    let mut recovered: HashMap<(&str, u32), Option<String>> = HashMap::new();
    let mut changes = Vec::new();
    let mut missing = HashMap::<[u32; 8], Option<pdfcraft_render::text::TextGlyph>>::new();
    for record in &trace.records {
        let Some((data, plan)) = wanted.get(&record.digest) else {
            continue;
        };
        let program = programs
            .entry(record.digest.as_str())
            .or_insert_with(|| Program::new(data, plan.identity));
        let Some(program) = program else { continue };
        let fixed = recovered
            .entry((record.digest.as_str(), record.gid))
            .or_insert_with(|| program.recover(plan, record.gid));
        let Some(fixed) = fixed else { continue };
        if record.missing {
            // No replacement of tagged/ActualText reading order. Restore only unmarked,
            // upright glyphs omitted by the text device whose code is provably their GID.
            let key = bits(&record.quad);
            if trace.marked_seen || trace.truncated || by_quad.contains_key(&key) { continue; }
            let [a,b,c,d] = record.quad;
            if !record.quad.iter().flatten().all(|n| n.is_finite()) || (b[1]-a[1]).abs() > 0.01 || b[0] <= a[0] { continue; }
            let rect = [a[0].min(d[0]), a[1].min(c[1]), b[0].max(c[0]), b[1].max(d[1])];
            if rect[2]-rect[0] > 10_000. || rect[3]-rect[1] > 10_000. || rect[3] <= rect[1] { continue; }
            let glyph = pdfcraft_render::text::TextGlyph { text: fixed.clone(), rect, quad: record.quad, direction: [1.,0.] };
            missing.entry(key).and_modify(|previous| {
                if previous.as_ref().is_some_and(|p| p.text != glyph.text) { *previous = None; }
            }).or_insert(Some(glyph));
            continue;
        }
        // Presentation forms and compatibility twins are the same text: leave the reader's.
        if fixed.nfkc().eq(record.shown.nfkc()) {
            continue;
        }
        // Exactly one layer glyph at this box still showing what the reader drew.
        if let Some([only]) = by_quad.get(&bits(&record.quad)).map(Vec::as_slice)
            && text.glyphs[*only].text == record.shown
        {
            changes.push((*only, fixed.clone()));
        }
    }
    let mut restored: Vec<_> = missing.into_values().flatten().collect();
    if changes.is_empty() && restored.is_empty() { return Ok(text); }
    let mut repaired = (*text).clone();
    for (index, fixed) in changes { repaired.glyphs[index].text = fixed; }
    if !restored.is_empty() {
        if repaired.glyphs.len().saturating_add(restored.len()) > MAX_RECORDS { return Ok(Arc::new(repaired)); }
        restored.sort_by(|a,b| a.rect[1].total_cmp(&b.rect[1]).then(a.rect[0].total_cmp(&b.rect[0])));
        repaired.glyphs.extend(restored);
        repaired = pdfcraft_render::text::layout(repaired.glyphs);
    }
    Ok(Arc::new(repaired))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Dict, Stream};

    #[test]
    fn visible_identity_annotation_recovers_an_unexplained_glyph() {
        use pdfcraft_cos::{PdfString, SaveOptions};
        let data = pdfcraft_fonts::INTER_REGULAR;
        let face = FontRef::new(data).unwrap();
        let a = face.charmap().map('A').unwrap().to_u32();
        let z = face.charmap().map('Z').unwrap().to_u32();
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300., 300.).unwrap();
        let font_file = doc.add(Object::Stream(Stream::flate(Dict::new(), data)));
        let mut descriptor = Dict::new();
        for (k,v) in [("Type",Object::name("FontDescriptor")),("FontName",Object::name("Inter-Regular")),("Flags",Object::Int(32)),("Ascent",Object::Int(800)),("Descent",Object::Int(-200)),("CapHeight",Object::Int(700)),("StemV",Object::Int(80)),("ItalicAngle",Object::Int(0)),("FontBBox",Object::Array([-200,-300,1200,1000].map(Object::Int).to_vec())),("FontFile2",Object::Ref(font_file))] { descriptor.set(k.as_bytes().to_vec(),v); }
        let mut system = Dict::new();
        system.set(b"Registry".to_vec(),Object::String(PdfString::text("Adobe")));
        system.set(b"Ordering".to_vec(),Object::String(PdfString::text("Identity")));
        system.set(b"Supplement".to_vec(),Object::Int(0));
        let mut descendant = Dict::new();
        for (k,v) in [("Type",Object::name("Font")),("Subtype",Object::name("CIDFontType2")),("BaseFont",Object::name("Inter-Regular")),("CIDSystemInfo",Object::Dict(system)),("CIDToGIDMap",Object::name("Identity")),("DW",Object::Int(600)),("FontDescriptor",Object::Dict(descriptor))] { descendant.set(k.as_bytes().to_vec(),v); }
        let map = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /Test def /CMapType 2 def 1 begincodespacerange <0000> <FFFF> endcodespacerange 1 beginbfchar <{a:04X}> <0041> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end");
        let mut font = Dict::new();
        for (k,v) in [("Type",Object::name("Font")),("Subtype",Object::name("Type0")),("BaseFont",Object::name("Inter-Regular")),("Encoding",Object::name("Identity-H")),("DescendantFonts",Object::Array(vec![Object::Ref(doc.add(Object::Dict(descendant)))])),("ToUnicode",Object::Ref(doc.add(Object::Stream(Stream::flate(Dict::new(),map.as_bytes())))))] { font.set(k.as_bytes().to_vec(),v); }
        let mut fonts = Dict::new(); fonts.set(b"F1".to_vec(),Object::Ref(doc.add(Object::Dict(font))));
        let mut resources = Dict::new(); resources.set(b"Font".to_vec(),Object::Dict(fonts));
        let mut appearance = Dict::new();
        appearance.set(b"Subtype".to_vec(),Object::name("Form"));
        appearance.set(b"BBox".to_vec(),Object::Array([0,0,100,30].map(Object::Int).to_vec()));
        appearance.set(b"Resources".to_vec(),Object::Dict(resources));
        let content = format!("BT /F1 12 Tf 5 10 Td <{a:04X}{z:04X}> Tj ET");
        let stream = doc.add(Object::Stream(Stream::flate(appearance,content.as_bytes())));
        let mut states = Dict::new(); states.set(b"On".to_vec(),Object::Ref(stream));
        let mut ap = Dict::new(); ap.set(b"N".to_vec(),Object::Dict(states));
        let mut annotation = Dict::new();
        for (k,v) in [("Type",Object::name("Annot")),("Subtype",Object::name("FreeText")),("AS",Object::name("On")),("AP",Object::Dict(ap)),("Rect",Object::Array([20,180,120,210].map(Object::Int).to_vec()))] { annotation.set(k.as_bytes().to_vec(),v); }
        let annot = doc.add(Object::Dict(annotation));
        doc.update_dict(page, |p| p.set(b"Annots".to_vec(),Object::Array(vec![Object::Ref(annot)]))).unwrap();
        let doc = Document::open(Arc::new(pdfcraft_cos::write_incremental(&doc,&SaveOptions::default()).unwrap())).unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        let raw = crate::render::extract_text(&doc,&mut None,0,None).unwrap();
        assert_eq!(raw.plain_text(), "A");
        let repaired = repair(&doc,&page,0,raw.clone(),None,None).unwrap();
        let ahead = Ahead::new(&doc,&page,0).expect("a font to trace");
        assert_eq!(repair(&doc,&page,0,raw,Some(ahead),None).unwrap().plain_text(), repaired.plain_text());
        assert_eq!(repaired.plain_text(), "AZ");
    }

    #[test]
    fn an_edited_document_is_not_answered_from_what_was_kept_of_the_opened_one() {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300., 300.).unwrap();
        let font = doc.add(Object::Stream(Stream::from_raw(Dict::new(), b"first".to_vec())));
        // A saved file leaves out what nothing refers to.
        doc.update_dict(page, |p| p.set(b"PieceInfo".to_vec(), Object::Ref(font))).unwrap();
        let saved = pdfcraft_cos::write_incremental(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let mut doc = Document::open(Arc::new(saved)).unwrap();
        let read = |doc: &Document| {
            let object = doc.get(font);
            let Object::Stream(stream) = object.as_ref() else { panic!("no stream") };
            unpacked(doc, Some(font), stream).unwrap().1.to_vec()
        };
        assert_eq!((read(&doc), pages(&doc).len()), (b"first".to_vec(), 1));
        assert!(Rc::ptr_eq(&pages(&doc), &pages(&doc)), "kept while nothing changes");
        pdfcraft_organize::insert_blank_page(&mut doc, 1, 300., 300.).unwrap();
        doc.set(font, Object::Stream(Stream::from_raw(Dict::new(), b"second".to_vec())));
        assert_eq!((read(&doc), pages(&doc).len()), (b"second".to_vec(), 2));
    }

    #[test]
    fn incomplete_mapping_metadata_blocks_every_alias_of_the_program() {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300., 300.).unwrap();
        let mut descriptor = Dict::new();
        descriptor.set(
            b"FontFile2".to_vec(),
            Object::Stream(Stream::from_raw(Dict::new(), b"same program".to_vec())),
        );
        let mut font = Dict::new();
        font.set(b"Subtype".to_vec(), Object::name("TrueType"));
        font.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        for case in 0..5 {
            let mut broken = font.clone();
            match case {
                0 => broken.set(b"ToUnicode".to_vec(), Object::name("invalid")),
                1 | 2 => {
                    let mut dict = Dict::new();
                    if case == 1 {
                        dict.set(b"UseCMap".to_vec(), Object::name("Base"));
                    }
                    let bytes = if case == 1 {
                        b"1 beginbfchar <85> <0058> endbfchar".as_slice()
                    } else {
                        b"/Base usecmap 1 beginbfchar <85> <0058> endbfchar".as_slice()
                    };
                    broken.set(
                        b"ToUnicode".to_vec(),
                        Object::Stream(Stream::from_raw(dict, bytes.to_vec())),
                    );
                }
                _ => {
                    let mut encoding = Dict::new();
                    let items = if case == 3 {
                        vec![Object::Int(85); 1025]
                    } else {
                        vec![Object::Int(-1), Object::name("fi")]
                    };
                    encoding.set(b"Differences".to_vec(), Object::Array(items));
                    broken.set(b"Encoding".to_vec(), Object::Dict(encoding));
                }
            }
            let mut fonts = Dict::new();
            fonts.set(b"F1".to_vec(), Object::Dict(font.clone()));
            fonts.set(b"F2".to_vec(), Object::Dict(broken));
            let mut resources = Dict::new();
            resources.set(b"Font".to_vec(), Object::Dict(fonts));
            doc.update_dict(page, |p| {
                p.set(b"Resources".to_vec(), Object::Dict(resources))
            })
            .unwrap();
            let page = pdfcraft_model::pages(&doc).remove(0);
            assert!(plans(&doc, &page, None).unwrap().is_empty(), "case {case}");
        }
    }

    #[test]
    fn form_fonts_keep_their_scope_and_resource_cycles_terminate() {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300., 300.).unwrap();
        let root = doc.add(Object::Dict(Dict::new()));
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::name("FormFace"));
        let mut child = Dict::new();
        child.set(b"Font".to_vec(), Object::Dict(fonts));
        let mut back = Dict::new();
        back.set(b"Type".to_vec(), Object::name("XObject"));
        back.set(b"Subtype".to_vec(), Object::name("Form"));
        back.set(b"Resources".to_vec(), Object::Ref(root));
        let back = doc.add(Object::Stream(Stream::from_raw(back, vec![])));
        let mut objects = Dict::new();
        objects.set(b"Back".to_vec(), Object::Ref(back));
        child.set(b"XObject".to_vec(), Object::Dict(objects));
        let mut form = Dict::new();
        form.set(b"Subtype".to_vec(), Object::name("Form"));
        form.set(b"Resources".to_vec(), Object::Dict(child));
        let form = doc.add(Object::Stream(Stream::from_raw(form, vec![])));
        doc.update_dict(root, |r| {
            let mut fonts = Dict::new();
            fonts.set(b"F1".to_vec(), Object::name("PageFace"));
            r.set(b"Font".to_vec(), Object::Dict(fonts));
            let mut objects = Dict::new();
            objects.set(b"Form".to_vec(), Object::Ref(form));
            r.set(b"XObject".to_vec(), Object::Dict(objects));
        })
        .unwrap();
        doc.update_dict(page, |p| p.set(b"Resources".to_vec(), Object::Ref(root)))
            .unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        let entries = font_entries(&doc, &page, None).unwrap().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(matches!(&entries[0], Object::Name(name) if name == b"PageFace"));
        assert!(matches!(&entries[1], Object::Name(name) if name == b"FormFace"));
        doc.update_dict(root, |r| {
            let mut fonts = Dict::new();
            for index in 0..=MAX_FONTS {
                fonts.set(format!("F{index}").into_bytes(), Object::Null);
            }
            r.set(b"Font".to_vec(), Object::Dict(fonts));
        })
        .unwrap();
        assert!(font_entries(&doc, &page, None).unwrap().is_none());
    }

    #[test]
    fn names_resolve_only_to_real_text() {
        assert_eq!(name_text("fi").as_deref(), Some("\u{fb01}"));
        assert_eq!(name_text("summationdisplay").as_deref(), Some("\u{2211}"));
        assert_eq!(name_text("alpha").as_deref(), Some("\u{3b1}"));
        for placeholder in [
            "",
            ".notdef",
            "g23",
            "glyph00047",
            "gid7",
            "uniF085",
            "cid101",
        ] {
            assert_eq!(name_text(placeholder), None, "{placeholder}");
        }
        assert_eq!(name_text("zzzunknown"), None);
    }

    #[test]
    fn near_counts_points_within_the_tolerance() {
        let a = [(0, 0), (100, 0), (100, 100), (0, 100)];
        assert_eq!(near(&a, &a, 0), 1.0);
        assert_eq!(near(&a, &[(5, 5)], 6), 0.25);
        assert_eq!(near(&a, &[], 6), 0.0);
        assert_eq!(near(&[], &a, 6), 0.0);
    }

    #[test]
    fn unexplained_means_neither_tounicode_nor_differences_speak() {
        let plan = Plan {
            to_unicode: CMap::parse(
                b"1 begincodespacerange <00> <FF> endcodespacerange 2 beginbfchar <41> <0041> <42> <0000> endbfchar",
                |_| None,
            ),
            differences: HashSet::from([0x85]),
            arbitrary: false,
            identity: false,
            unicode_digest: None,
        };
        assert!(plan.explains(0x41), "ToUnicode states it");
        assert!(!plan.explains(0x42), "a NUL mapping is not an explanation");
        assert!(plan.explains(0x85), "/Differences states it");
        assert!(!plan.explains(0x2b), "nothing states it");
    }
}
