//! Text that cannot be drawn one character after another (right to left, mixed direction, combining marks,
//! Devanagari, Thai). A whole row is shaped with a complete face and written as one `/ActualText` span: glyphs
//! in visual order at their shaped positions, each code's `/ToUnicode` giving its cluster. Plain text never
//! comes here. A line is rewritten only when re-shaping its text gives exactly the glyphs it draws.
use super::{Kept, TextMutation, kept, pieces, source_lines, text_clips, unchanged_line};
use crate::edit_metrics::Metrics;
use crate::fallback::{self, Plan, refused};
use crate::transaction::Staged;
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Op, num, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, PdfString, Stream};
use pdfcraft_edit::text::TextLine;
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
use skrifa::instance::{LocationRef, Size};
use skrifa::{FontRef, GlyphId, MetadataProvider, raw::TableProvider};
use std::ops::Range;
use unicode_normalization::UnicodeNormalization;

const MAX_CHARS: usize = 1024;
const MAX_GLYPHS: usize = 2048;
/// Glyph positions are verified to this many em.
const TOLERANCE: f64 = 0.002;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Profile {
    /// Hebrew or Arabic, with Latin words and numbers ordered by the bidi levels.
    Rtl,
    /// Latin, Greek or Cyrillic with combining marks that have no precomposed letter.
    Marks,
    Devanagari,
    Thai,
}

fn hebrew(c: char) -> bool {
    matches!(u32::from(c), 0x0591..=0x05f4 | 0xfb1d..=0xfb4f)
}
fn arabic(c: char) -> bool {
    matches!(u32::from(c), 0x0600..=0x06ff | 0x0750..=0x077f | 0x08a0..=0x08ff | 0xfb50..=0xfdff | 0xfe70..=0xfefc)
}

/// The shaping profile `text` needs; `None` for plain text and for every script or control not accepted.
pub(crate) fn profile(text: &str) -> Option<Profile> {
    let [mut he, mut ar, mut de, mut th, mut mark, mut other] = [false; 6];
    for c in text.chars() {
        match u32::from(c) {
            0x200b..=0x200f | 0x202a..=0x202e | 0x2066..=0x2069 => return None,
            _ if hebrew(c) => he = true,
            _ if arabic(c) => ar = true,
            0x0900..=0x097f => de = true,
            0x0e01..=0x0e5b => th = true,
            0x0300..=0x036f => mark = true,
            0x0590..=0x08ff | 0x0980..=0x109f | 0x1780..=0x17ff | 0x19e0..=0x19ff | 0x1ab0..=0x1aff | 0x10800..=0x10fff | 0x1e800..=0x1efff => return None,
            _ => other |= c.is_alphabetic(),
        }
    }
    match [he, ar, de, th].iter().filter(|x| **x).count() {
        0 => mark.then_some(Profile::Marks),
        1 if he || ar => Some(Profile::Rtl),
        1 if !other && !mark => Some(if de { Profile::Devanagari } else { Profile::Thai }),
        _ => None,
    }
}

/// The base direction: that of the first letter (UAX #9 P2, without controls, which are refused).
pub(crate) fn base_rtl(text: &str) -> bool {
    text.chars().find(|c| c.is_alphabetic()).is_some_and(|c| hebrew(c) || arabic(c))
}

fn unavailable(message: &str) -> ErrorBody {
    refused("text_shaping_face_unavailable", message)
}
fn unproven() -> ErrorBody {
    refused(
        "text_order_unproven",
        "The reading order of this line cannot be recovered from the glyphs it draws, so editing it could reorder words; nothing was changed.",
    )
}

/// A shaped row: glyphs in visual order with their cluster text and position in em, and the row's advance.
pub(crate) struct Run {
    glyphs: Vec<(u16, String, f64, f64)>,
    pub advance: f64,
}

/// Shape one row with `program`, refusing a program that lacks any glyph the shaping asks for.
pub(crate) fn shape(program: &[u8], text: &str) -> Result<Run, ErrorBody> {
    if text.chars().count() > MAX_CHARS {
        return Err(refused("text_shaping_limit", "This text is too long to shape as one line; nothing was changed."));
    }
    let missing = || unavailable("The face cannot draw every contextual glyph this text needs; nothing was changed.");
    let font = FontRef::new(program).map_err(|_| missing())?;
    // shortcut: CFF outlines are refused (their codes cannot be checked against glyphs below), add when a user's only face is CFF.
    let (Ok(loca), Ok(glyf)) = (font.loca(None), font.glyf()) else { return Err(missing()) };
    let shaped = pdfcraft_fonts::source_shaping::shape(program, text).map_err(|_| missing())?;
    if shaped.glyphs.len() > MAX_GLYPHS {
        return Err(refused("text_shaping_limit", "This text is too long to shape as one line; nothing was changed."));
    }
    let mut glyphs = Vec::with_capacity(shaped.glyphs.len());
    for g in shaped.glyphs {
        let blank = !g.text.is_empty() && g.text.chars().all(char::is_whitespace);
        if !blank && !loca.get_glyf(g.id, &glyf).is_ok_and(|o| o.is_some()) {
            return Err(missing());
        }
        let id = u16::try_from(g.id.to_u32()).map_err(|_| missing())?;
        glyphs.push((id, g.text, g.position[0], g.position[1]));
    }
    Ok(Run { glyphs, advance: shaped.advance })
}

/// Whether `program` (the document's own face named `base_font`) may draw `text`.
fn usable(program: &[u8], base_font: &str, text: &str) -> bool {
    let subset = base_font
        .split_once('+')
        .is_some_and(|(p, _)| p.len() == 6 && p.bytes().all(|c| c.is_ascii_uppercase()));
    // A subsetter prunes contextual and mark tables, which would shape silently wrong. Only unpointed
    // Hebrew, which needs neither, is taken from a subset.
    let plain_hebrew = profile(text) == Some(Profile::Rtl)
        && !text.chars().any(|c| arabic(c) || matches!(u32::from(c), 0x0300..=0x036f | 0x0591..=0x05c7));
    (!subset || plain_hebrew) && pdfcraft_fonts::embedding::validate(program).is_ok() && shape(program, text).is_ok()
}

/// The complete program that will draw `text`: the first of the page fonts `names` that can, else a donor
/// face the user accepts.
pub(crate) fn face(
    document: &Document,
    page: &Page,
    names: &[String],
    like: Option<&str>,
    text: &str,
    class: &str,
    accept: Option<&str>,
) -> Result<(Vec<u8>, String, Option<Plan>), ErrorBody> {
    for name in names {
        let Ok(font) = fallback::font_dict(document, page, name) else { continue };
        let base = Metrics::from_dict(document, &font).base_font.clone();
        if fallback::math_name(&fallback::plain_name(&base)) {
            continue;
        }
        if let Some(program) = pdfcraft_fonts::pdf::embedded_sfnt(document, &font)
            && usable(&program, &base, text)
        {
            return Ok((program.to_vec(), fallback::plain_name(&base), None));
        }
    }
    let plan = Plan::for_shaped(document, page, like, text, class)?;
    shape(plan.program(), text)?;
    if accept != Some(plan.id()) {
        return Err(refused(
            "fallback_not_accepted",
            "No complete font of this page can shape the text. A font is offered; nothing was changed until it is accepted.",
        )
        .detail("fallback", plan.offer()));
    }
    Ok((plan.program().to_vec(), plan.name().to_owned(), Some(plan)))
}

/// Ascent and descent of `program` in em.
pub(crate) fn vertical(program: &[u8]) -> (f64, f64) {
    FontRef::new(program).map_or((0.8, -0.2), |f| {
        let m = f.metrics(Size::unscaled(), LocationRef::default());
        let upm = f64::from(m.units_per_em.max(1));
        (f64::from(m.ascent) / upm, f64::from(m.descent) / upm)
    })
}

/// The glyph each code of an Identity-H TrueType font draws.
fn glyph_map(document: &Document, font: &Dict) -> Option<impl Fn(u16) -> Option<u16>> {
    if font.name(b"Subtype") != Some(b"Type0") || font.name(b"Encoding") != Some(b"Identity-H") {
        return None;
    }
    let descendants = document.resolve(font.get(b"DescendantFonts")?);
    let descendant = document.dict(descendants.as_array()?.first()?)?;
    if descendant.name(b"Subtype") != Some(b"CIDFontType2") {
        return None;
    }
    let map = match descendant.get(b"CIDToGIDMap").map(|v| document.resolve(v)).as_deref() {
        None => None,
        Some(Object::Name(n)) if n == b"Identity" => None,
        Some(Object::Stream(s)) => Some(s.decoded_within(131_072).ok()?),
        _ => return None,
    };
    Some(move |code: u16| match &map {
        None => Some(code),
        Some(m) => Some(u16::from_be_bytes(m.get(usize::from(code) * 2..usize::from(code) * 2 + 2)?.try_into().ok()?)),
    })
}

/// A font resource of the page that draws rows: its name, metrics and the code of each glyph of each row.
pub(crate) struct Installed {
    pub resource: String,
    metrics: Metrics,
    /// Code and glyph of a space, the anchor that keeps the baseline when a row starts with a raised glyph.
    space: (u16, u16),
    codes: Vec<Vec<u16>>,
}

/// The codes of `runs` in the existing font `name`, when it embeds exactly `program` and already maps them all.
fn reuse(document: &Document, page: &Page, name: &str, program: &[u8], space: u16, runs: &[&Run]) -> Option<Installed> {
    let font = fallback::font_dict(document, page, name).ok()?;
    if pdfcraft_fonts::pdf::embedded_sfnt(document, &font)?.as_slice() != program {
        return None;
    }
    let gid = glyph_map(document, &font)?;
    let metrics = Metrics::from_dict(document, &font);
    let mut known = std::collections::HashMap::new();
    for code in 1..=u16::MAX {
        let Some(g) = gid(code).filter(|g| *g != 0) else { break };
        if let Some(text) = metrics.text_of(u32::from(code)) {
            known.entry((text.into_owned(), g)).or_insert(code);
        }
    }
    let codes = runs
        .iter()
        .map(|r| r.glyphs.iter().map(|g| known.get(&(cluster(&g.1), g.0)).copied()).collect())
        .collect::<Option<Vec<Vec<u16>>>>()?;
    let space = (*known.get(&(" ".to_owned(), space))?, space);
    Some(Installed { resource: name.to_owned(), metrics, space, codes })
}

/// The `/ToUnicode` entry of a glyph: the further glyphs of a cluster map to a zero width space, so that a
/// reader without `/ActualText` support never reads a letter twice.
fn cluster(text: &str) -> String {
    if text.is_empty() { "\u{200b}".to_owned() } else { text.to_owned() }
}

/// Give the page a font that draws `runs` from `program`, reusing `current` when it already can.
pub(crate) fn install(
    document: &mut Document,
    page: &Page,
    current: Option<&str>,
    program: &[u8],
    family: &str,
    runs: &[&Run],
) -> Result<Installed, ErrorBody> {
    let failed = || unavailable("The shaping face could not be embedded safely; nothing was changed.");
    let space = FontRef::new(program)
        .ok()
        .and_then(|f| f.charmap().map(' '))
        .and_then(|g| u16::try_from(g.to_u32()).ok())
        .filter(|g| *g != 0)
        .ok_or_else(failed)?;
    if let Some(found) = current.and_then(|name| reuse(document, page, name, program, space, runs)) {
        return Ok(found);
    }
    // The library shares the program stream between these fonts.
    // shortcut: a replaced line's earlier font stays in the resources, prune it if repeated edits add up.
    let mut mappings = vec![(" ".to_owned(), GlyphId::new(u32::from(space)))];
    let mut index = std::collections::HashMap::from([((" ".to_owned(), space), 1u16)]);
    let mut codes = Vec::with_capacity(runs.len());
    for run in runs {
        let mut row = Vec::with_capacity(run.glyphs.len());
        for glyph in &run.glyphs {
            let next = u16::try_from(mappings.len() + 1).map_err(|_| failed())?;
            let code = *index.entry((cluster(&glyph.1), glyph.0)).or_insert_with(|| {
                mappings.push((cluster(&glyph.1), GlyphId::new(u32::from(glyph.0))));
                next
            });
            row.push(code);
        }
        codes.push(row);
    }
    let unreadable = || refused("source_font_unavailable", "The page resources are unavailable.");
    let mut resources = match page.dict.get(b"Resources") {
        None => Dict::new(),
        Some(v) => document.dict(v).ok_or_else(unreadable)?,
    };
    let mut fonts = match resources.get(b"Font") {
        None => Dict::new(),
        Some(v) => document.dict(v).ok_or_else(unreadable)?,
    };
    let resource = pdfcraft_fonts::embedding::embed_mapping(document, &mut fonts, program, family, &mappings).map_err(|_| failed())?;
    resources.set(b"Font".to_vec(), Object::Dict(fonts.clone()));
    document.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).map_err(|_| failed())?;
    let font = fonts.get(resource.as_bytes()).and_then(|v| document.dict(v)).ok_or_else(failed)?;
    let metrics = Metrics::from_dict(document, &font);
    Ok(Installed { resource, metrics, space: (1, space), codes })
}

/// Every page resource is as it was, apart from at most one added font embedding `program`.
pub(crate) fn resources_preserved(before: &Document, a: &Page, after: &Document, b: &Page, program: &[u8]) -> bool {
    let split = |d: &Document, p: &Page| {
        let mut resources = fallback::resource_snapshot(d, p)?;
        let fonts = match resources.remove(b"Font") {
            Some(Object::Dict(f)) => f,
            None => Dict::new(),
            Some(_) => return None,
        };
        Some((resources, fonts))
    };
    let (Some((left, old)), Some((right, new))) = (split(before, a), split(after, b)) else { return false };
    let added: Vec<_> = new.iter().filter(|(name, _)| old.get(name).is_none()).collect();
    left == right
        && old.iter().all(|(name, value)| new.get(name) == Some(value))
        && added.len() <= 1
        && added.iter().all(|(_, v)| {
            after.dict(v).and_then(|f| pdfcraft_fonts::pdf::embedded_sfnt(after, &f)).is_some_and(|p| p.as_slice() == program)
        })
}

/// The `TJ` and `Ts` operators of row `row`, finishing at the run's advance; `rise` is the rise in effect.
pub(crate) fn row_ops(font: &Installed, row: usize, run: &Run, size: f64, rise: f64) -> Vec<Op> {
    let code = |c: u16| Object::String(PdfString { bytes: c.to_be_bytes().to_vec(), hex: true });
    let flush = |ops: &mut Vec<Op>, items: &mut Vec<Object>| {
        if !items.is_empty() {
            ops.push(Op::new("TJ", vec![Object::Array(std::mem::take(items))]));
        }
    };
    let (mut ops, mut items, mut pen, mut raised) = (Vec::new(), Vec::new(), 0.0, 0.0);
    // Moves the pen to `x` em from the start of the show.
    let seek = |items: &mut Vec<Object>, pen: &mut f64, x: f64| {
        if (*pen - x).abs() > 1e-6 {
            items.push(num((*pen - x) * 1000.));
            *pen = x;
        }
    };
    if run.glyphs.first().is_some_and(|g| g.3 != 0.0) {
        items.push(code(font.space.0));
        pen += font.metrics.width(u32::from(font.space.0));
    }
    for (glyph, &c) in run.glyphs.iter().zip(font.codes.get(row).into_iter().flatten()) {
        if glyph.3 != raised {
            flush(&mut ops, &mut items);
            raised = glyph.3;
            ops.push(Op::new("Ts", vec![num(rise + raised * size)]));
        }
        seek(&mut items, &mut pen, glyph.2);
        items.push(code(c));
        pen += font.metrics.width(u32::from(c));
    }
    if raised != 0.0 {
        flush(&mut ops, &mut items);
        ops.push(Op::new("Ts", vec![num(rise)]));
    }
    seek(&mut items, &mut pen, run.advance);
    flush(&mut ops, &mut items);
    ops
}

/// Moves the pen by `x` text units without drawing.
fn skip(x: f64, size: f64) -> Op {
    Op::new("TJ", vec![Object::Array(vec![num(-x * 1000. / size)])])
}

/// `ops` marked as drawing `text`.
pub(crate) fn actual_text(text: &str, ops: Vec<Op>) -> Vec<Op> {
    let mut properties = Dict::new();
    properties.set(b"ActualText".to_vec(), Object::String(PdfString::text(text)));
    let mut out = vec![Op::new("BDC", vec![Object::name("Span"), Object::Dict(properties)])];
    out.extend(ops);
    out.push(Op::new("EMC", vec![]));
    out
}

#[derive(Clone, Default)]
struct State {
    font: Vec<u8>,
    size: f64,
    tc: f64,
    tw: f64,
    rise: f64,
}
impl State {
    fn step(&mut self, op: &Op, saved: &mut Vec<State>) {
        match op.op.as_slice() {
            b"q" if saved.len() < 64 => saved.push(self.clone()),
            b"Q" => *self = saved.pop().unwrap_or_else(|| self.clone()),
            b"Tf" => {
                self.font = op.name(0).unwrap_or_default().to_vec();
                self.size = op.num(1).unwrap_or(0.);
            }
            b"Tc" => self.tc = op.num(0).unwrap_or(0.),
            b"Tw" | b"\"" => self.tw = op.num(0).unwrap_or(0.),
            b"Ts" => self.rise = op.num(0).unwrap_or(0.),
            _ => {}
        }
    }
}

/// The operators that draw one line and nothing else, and what they draw.
struct Drawn {
    /// Operator indices: one show, or a whole `/ActualText` span with its `BDC` and `EMC`.
    ops: Range<usize>,
    marked: bool,
    /// The one font size every show uses.
    size: f64,
    before: State,
    after: State,
    /// Each glyph's id (`None` when the font does not say), x and y in text units from where the first show starts, and advance.
    glyphs: Vec<(Option<u16>, f64, f64, f64)>,
    pen: f64,
}

fn drawn(document: &Document, page: &Page, ops: &[Op], last: usize) -> Option<Drawn> {
    let marked = ops.get(last)?.is("EMC");
    let range = if marked {
        let mut depth = 0usize;
        let open = (0..last).rev().find(|&i| match ops[i].op.as_slice() {
            b"EMC" => {
                depth += 1;
                false
            }
            b"BDC" | b"BMC" if depth == 0 => true,
            b"BDC" | b"BMC" => {
                depth -= 1;
                false
            }
            _ => false,
        })?;
        super::tag_properties(document, &super::resources_of(document, page), ops.get(open)?)?.get(b"ActualText")?;
        open..last + 1
    } else {
        last..last + 1
    };
    let inner = if marked { range.start + 1..range.end - 1 } else { range.clone() };
    let (mut state, mut saved) = (State::default(), Vec::new());
    for op in &ops[..range.start] {
        state.step(op, &mut saved);
    }
    let before = state.clone();
    let (mut glyphs, mut pen, mut size) = (Vec::new(), 0.0, None);
    for op in &ops[inner] {
        let items: Vec<&Object> = match (op.op.as_slice(), op.operands.as_slice()) {
            (b"TJ", [Object::Array(a)]) => a.iter().collect(),
            (b"Tj", [s]) => vec![s],
            (b"Tf" | b"Tc" | b"Ts", _) => {
                state.step(op, &mut saved);
                continue;
            }
            _ => return None,
        };
        // One size for the whole line, as positions are measured with it.
        if *size.get_or_insert(state.size) != state.size || state.size <= 0. {
            return None;
        }
        let font = fallback::font_dict(document, page, std::str::from_utf8(&state.font).ok()?).ok()?;
        let metrics = Metrics::from_dict(document, &font);
        let gid = glyph_map(document, &font);
        for item in items {
            match item {
                Object::String(s) => {
                    let mut at = 0;
                    for (code, len) in metrics.codes(&s.bytes) {
                        at += len;
                        let width = metrics.width(code) * state.size;
                        let id = gid.as_ref().filter(|_| len == 2 && at <= s.bytes.len()).and_then(|g| g(u16::try_from(code).ok()?));
                        glyphs.push((id, pen, state.rise, width));
                        pen += width + state.tc + if len == 1 && code == 32 { state.tw } else { 0. };
                        if glyphs.len() > MAX_GLYPHS {
                            return None;
                        }
                    }
                }
                other => pen -= other.as_f64()? / 1000. * state.size,
            }
        }
    }
    Some(Drawn { ops: range, marked, size: size?, before, after: state, glyphs, pen })
}

impl Drawn {
    /// The glyphs without the leading anchor of `row_ops`, when they are those of `run` in order.
    fn matching(&self, run: &Run, space: Option<u16>) -> Option<&[(Option<u16>, f64, f64, f64)]> {
        let skip = usize::from(self.glyphs.len() == run.glyphs.len() + 1 && space.is_some() && self.glyphs.first()?.0 == space);
        let glyphs = self.glyphs.get(skip..)?;
        (glyphs.len() == run.glyphs.len() && glyphs.iter().zip(&run.glyphs).all(|(d, r)| d.0 == Some(r.0))).then_some(glyphs)
    }
    /// Where the visible glyphs start and end.
    fn ends(glyphs: &[(Option<u16>, f64, f64, f64)]) -> (f64, f64) {
        glyphs.iter().fold((f64::MAX, f64::MIN), |(a, b), g| (a.min(g.1), b.max(g.1 + g.3)))
    }
}

fn space_of(program: &[u8]) -> Option<u16> {
    u16::try_from(FontRef::new(program).ok()?.charmap().map(' ')?.to_u32()).ok()
}

/// Whether `drawn` shows `line.text` exactly as shaping it with the line's own face draws it.
fn order_proven(document: &Document, page: &Page, line: &TextLine, drawn: &Drawn) -> bool {
    let Ok(font) = fallback::font_dict(document, page, &line.font) else { return false };
    let Some(program) = pdfcraft_fonts::pdf::embedded_sfnt(document, &font) else { return false };
    shape(&program, &line.text).is_ok_and(|run| drawn.matching(&run, space_of(&program)).is_some())
}

/// Checks, on the page as saved, that `line` draws `text` in the glyphs and positions shaping gives.
pub(crate) fn verify(document: &Document, page: &Page, line: &TextLine, text: &str, program: &[u8]) -> Result<(), ErrorBody> {
    let wrong = || failure("text_shaping_readback", "The shaped text did not read back with its glyphs and positions.");
    if line.text != text {
        return Err(wrong());
    }
    let ops = pieces(document, page, None)?.parse().ops;
    let drawn = drawn(document, page, &ops, line.paint_pos().1).filter(|d| d.marked).ok_or_else(wrong)?;
    let run = shape(program, text)?;
    let glyphs = drawn.matching(&run, space_of(program)).ok_or_else(wrong)?;
    let size = drawn.size;
    let (Some(first), Some(expected)) = (glyphs.first(), run.glyphs.first()) else { return Err(wrong()) };
    let close = |a: f64, b: f64| (a - b).abs() <= TOLERANCE * size;
    if glyphs.iter().zip(&run.glyphs).any(|(d, r)| {
        !close(d.1 - first.1, (r.2 - expected.2) * size) || !close(d.2 - drawn.before.rise, r.3 * size)
    }) {
        return Err(wrong());
    }
    Ok(())
}

/// A prepared replacement of one line by shaped text.
#[derive(Clone)]
pub(super) struct Replacement {
    full: String,
    program: Vec<u8>,
    family: String,
    plan: Option<Plan>,
}

impl Replacement {
    pub(super) fn text(&self) -> &str {
        &self.full
    }
}

/// The text `command` leaves in `old`, as the character-by-character path reads it.
fn requested(old: &TextLine, command: &Map<String, Value>) -> Option<String> {
    let new: String = command.get("new_text")?.as_str().filter(|s| s.len() <= super::MAX_TEXT)?.nfc().collect();
    let full = match command.get("expect_old").and_then(Value::as_str) {
        Some(expected) => {
            let start = old.text.find(expected)?;
            let mut full = old.text.clone();
            full.replace_range(start..start + expected.len(), &new);
            full
        }
        None => new,
    };
    (!full.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))).then_some(full)
}

/// `Some` when this replacement needs shaping: the new text does, or the line is already a shaped span.
/// `None` leaves the command to the character-by-character path, which names its own refusals.
pub(super) fn route(
    document: &Document,
    page: &Page,
    old: &TextLine,
    command: &Map<String, Value>,
    control: Option<&ExecutionControl>,
) -> Result<Option<Replacement>, ErrorBody> {
    let Some(full) = requested(old, command) else { return Ok(None) };
    let complex = profile(&old.text).is_some() || fallback::shaping_refusal(&old.text).is_some();
    let needed = profile(&full).is_some() || (full.is_empty() && complex);
    // Only an ActualText span or a line of complex text can already be a shaped one.
    let ops = pieces(document, page, control)?.parse().ops;
    let found = drawn(document, page, &ops, old.paint_pos().1);
    let span = found.as_ref().is_some_and(|d| d.marked && order_proven(document, page, old, d));
    if !needed && !span {
        return Ok(None);
    }
    if profile(&full).is_none()
        && let Some(error) = fallback::shaping_refusal(&full)
    {
        return Err(error);
    }
    // shortcut: the page's text matching compares a whole span, so blanks at a shaped line's ends are refused.
    if full != full.trim() {
        return Err(refused("text_shaping_edge_space", "Shaped text cannot start or end with a space; nothing was changed."));
    }
    if !old.decodable {
        return Err(unproven());
    }
    let found = found.ok_or_else(unproven)?;
    let proven = if complex || found.marked {
        order_proven(document, page, old, &found)
    } else {
        // A plain line: this one show must be all of it.
        let font = fallback::font_dict(document, page, &old.font)?;
        let metrics = Metrics::from_dict(document, &font);
        crate::partial::Parts::read(&metrics, found.size, (found.before.tc, found.before.tw, 1.), &ops[found.ops.start], true)
            // Word gaps made by kerning are no glyphs, so blanks are left out of the comparison.
            .is_ok_and(|parts| parts.glyphs().into_iter().flat_map(|g| g.1.chars().collect::<Vec<_>>()).filter(|c| !c.is_whitespace()).eq(old.text.chars().filter(|c| !c.is_whitespace())))
    };
    if !proven || found.before.font != old.font.as_bytes() && !found.marked {
        return Err(unproven());
    }
    if base_rtl(&old.text) && !base_rtl(&full) && full.chars().any(|c| hebrew(c) || arabic(c)) {
        return Err(refused(
            "text_shaping_bidi_mixed",
            "This right-to-left line would start with a left-to-right word, which changes its base direction; nothing was changed.",
        ));
    }
    // The line's own span is the one replacement text that may be rewritten; a layer or tag around it is not.
    let resources = super::resources_of(document, page);
    let mut tags = Vec::new();
    for op in &ops[..found.ops.start] {
        match op.op.as_slice() {
            b"BMC" | b"BDC" => tags.push(super::tag_replaces(document, &resources, op)),
            b"EMC" => {
                tags.pop();
            }
            _ => {}
        }
    }
    let [bx, by] = old.baseline();
    for ([x, y], why) in kept(document, page, &ops)? {
        let beside = x < old.rect[0] - 0.5 || x > old.rect[2] + 0.5 || y < old.rect[1] - 0.5 || y > old.rect[3] + 0.5;
        let own = matches!(why, Kept::Replaced) && found.marked && !tags.contains(&true) && (x - bx).hypot(y - by) < 0.5;
        if !beside && !own {
            return Err(refused(
                "text_edit_replacement_text",
                "This text is turned, clipped, in an optional layer or carries separate replacement text; nothing was changed.",
            ));
        }
    }
    text_clips(&ops)?.guard(old.rect, old.rect)?;
    if full.is_empty() {
        return Ok(Some(Replacement { full, program: Vec::new(), family: String::new(), plan: None }));
    }
    let (program, family, plan) = face(
        document,
        page,
        std::slice::from_ref(&old.font),
        Some(&old.font),
        &full,
        "sans",
        command.get("accept_fallback").and_then(Value::as_str),
    )?;
    Ok(Some(Replacement { full, program, family, plan }))
}

impl TextMutation {
    pub(super) fn apply_shaped(
        &self,
        replacement: &Replacement,
        document: &mut Document,
        page: &Page,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let full = &replacement.full;
        if *full == self.old.text {
            return Ok(None);
        }
        let run = (!full.is_empty()).then(|| shape(&replacement.program, full)).transpose()?;
        let installed = run
            .as_ref()
            .map(|run| install(document, page, Some(&self.old.font), &replacement.program, &replacement.family, &[run]))
            .transpose()?;
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page).ok_or_else(unproven)?;
        let content = pieces(document, &page, control)?;
        let ops = content.parse().ops;
        let old = drawn(document, &page, &ops, self.old.paint_pos().1).ok_or_else(unproven)?;
        let size = old.size;
        use crate::partial::font_op;
        let mut out = Vec::new();
        if let (Some(run), Some(font)) = (&run, &installed) {
            let (start, end) = if old.glyphs.is_empty() { (0., old.pen) } else { Drawn::ends(&old.glyphs) };
            // A right-to-left line keeps its right edge, every other line its left one.
            let lead = if base_rtl(&self.old.text) { end - run.advance * size } else { start };
            let advance = run.advance * size;
            out.push(font_op(font.resource.as_bytes(), size));
            out.push(Op::new("Tc", vec![num(0.)]));
            // The moves to and from the glyphs stay outside the span: a line's box counts every adjustment in
            // its shows, and would otherwise hide text that got longer from the overrun checks.
            out.push(skip(lead, size));
            out.extend(actual_text(full, row_ops(font, 0, run, size, old.before.rise)));
            out.push(skip(old.pen - lead - advance, size));
            out.push(Op::new("Tc", vec![num(old.after.tc)]));
            out.push(font_op(&old.after.font, old.after.size));
        } else {
            // Nothing is drawn, but the text after this line stays where it was.
            out.push(font_op(&old.after.font, size));
            out.push(skip(old.pen, size));
            out.push(font_op(&old.after.font, old.after.size));
        }
        let span = ops[old.ops.start].span.start..ops[old.ops.end - 1].span.end;
        let contents = content
            .splice(vec![(span, serialize_ops(&out))])
            .into_iter()
            .map(|bytes| Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), &bytes)))))
            .collect::<Vec<_>>();
        document
            .update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(contents)))
            .map_err(|_| unproven())?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects: [page.obj.num].into_iter().collect(),
                new_objects: true,
                pages: [self.page].into_iter().collect(),
                moves_text: true,
                ..Default::default()
            },
            fields: Map::from_iter([
                ("reason".into(), json!("Text replaced with shaped glyphs; its reading order is kept.")),
                ("font".into(), json!(if replacement.family.is_empty() { &self.old.base_font } else { &replacement.family })),
                ("fallback".into(), replacement.plan.as_ref().map_or(Value::Null, Plan::offer)),
                ("notes".into(), json!([])),
            ]),
        }))
    }

    pub(super) fn check_shaped(&self, replacement: &Replacement, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let changed = || failure("text_edit_runs", "Text editing moved or restyled unrelated text.");
        let page = |d: &Document| pdfcraft_model::pages(d).into_iter().nth(self.page).ok_or_else(changed);
        let (a, b) = (page(before)?, page(after)?);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for key in [b"Contents".as_slice(), b"Resources"] {
            ad.remove(key);
            bd.remove(key);
        }
        if ad != bd || !resources_preserved(before, &a, after, &b, &replacement.program) {
            return Err(failure("text_edit_resources", "Editing changed unrelated page attributes or font resources."));
        }
        let (old, new) = (source_lines(before, self.page)?, source_lines(after, self.page)?);
        let removed = usize::from(replacement.full.is_empty());
        if new.len() + removed != old.len() {
            return Err(changed());
        }
        for (i, line) in old.iter().enumerate().filter(|(i, _)| *i != self.line) {
            let j = if i > self.line { i - removed } else { i };
            if !new.get(j).is_some_and(|n| unchanged_line(line, n)) {
                return Err(changed());
            }
        }
        let shown = |p: &Page, d: &Document, r: [f64; 4]| crate::overlay::displayed_box(p, d, r);
        let size = self.old.size;
        // Marks may stand above or below the font's own box.
        let tall = |[x0, y0, x1, y1]: [f64; 4]| [x0, y0 - size * 0.3, x1, y1 + size * 0.3];
        let mut region = shown(&a, before, tall(self.old.rect))?;
        if removed == 0 {
            let line = new.get(self.line).ok_or_else(changed)?;
            verify(after, &b, line, &replacement.full, &replacement.program)?;
            if line.color != self.old.color
                || (line.size - self.old.size).abs() > 0.01
                || (line.baseline()[1] - self.old.baseline()[1]).abs() > 0.05
            {
                return Err(failure("text_edit_style", "The shaped text did not keep its colour, size and baseline."));
            }
            // A right-to-left line keeps its right edge, every other line its left one.
            let edge = if base_rtl(&self.old.text) { 2 } else { 0 };
            if (line.rect[edge] - self.old.rect[edge]).abs() > size * 0.25 {
                return Err(failure("text_shaping_readback", "The shaped line did not keep its anchored edge."));
            }
            let overrun = || refused("text_edit_overrun", "The new text would run into something beside it or off the page. Nothing was changed.");
            let crop = b.crop(after);
            let [x0, _, x1, _] = line.rect;
            if x0 < crop[0] - 0.5 || x1 > crop[2] + 0.5 {
                return Err(overrun());
            }
            let meets = |r: [f64; 4], o: [f64; 4]| r[0] < o[2] - 0.5 && o[0] < r[2] - 0.5 && r[1] < o[3] - 0.5 && o[1] < r[3] - 0.5;
            if old.iter().enumerate().any(|(i, o)| i != self.line && meets(line.rect, o.rect) && !meets(self.old.rect, o.rect)) {
                return Err(overrun());
            }
            text_clips(&pieces(before, &a, None)?.parse().ops)?.guard(self.old.rect, line.rect)?;
            let baseline = self.old.baseline()[1];
            let image = super::rgba(before, self.page)?;
            for (from, to) in [(x0, self.old.rect[0] - size * 0.2), (self.old.rect[2] + size * 0.2, x1)] {
                if from + 0.5 < to
                    && !crate::flow::one_colour(&image, shown(&a, before, [from, baseline - size * 0.15, to, baseline + size * 0.65])?)
                {
                    return Err(overrun());
                }
            }
            let next = shown(&b, after, tall(line.rect))?;
            region = [region[0].min(next[0]), region[1].min(next[1]), region[2].max(next[2]), region[3].max(next[3])];
        }
        super::pixel_guard(before, after, self.page, region)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const INTER: &[u8] = include_bytes!("../../../../assets/fonts/Inter-Regular.ttf");

    #[test]
    fn profiles_name_only_the_accepted_scripts() {
        for plain in ["office fi", "İstanbul", "漢字", "ﬁ"] {
            assert_eq!(profile(plain), None, "{plain}");
        }
        for (text, wanted) in [
            ("שלום world 2026", Profile::Rtl),
            ("see مرحبا now", Profile::Rtl),
            ("x\u{301} mark", Profile::Marks),
            ("नमस्ते", Profile::Devanagari),
            ("สวัสดี 12", Profile::Thai),
        ] {
            assert_eq!(profile(text), Some(wanted), "{text}");
        }
        for refused in ["abc\u{200f}", "a\u{200d}b", "שלום مرحبا", "नमस्ते word", "বাংলা", "ܫܠܡܐ"] {
            assert_eq!(profile(refused), None, "{refused}");
        }
        assert!(base_rtl("2026 שלום abc") && !base_rtl("abc שלום"));
    }

    #[test]
    fn a_face_without_the_glyphs_is_refused_and_marks_are_placed() {
        assert_eq!(shape(INTER, "שלום").err().map(|e| e.reason).as_deref(), Some("text_shaping_face_unavailable"));
        let run = shape(INTER, "x\u{301}y").unwrap();
        // The mark is drawn over its letter: it adds no advance.
        assert!((run.advance - shape(INTER, "xy").unwrap().advance).abs() < 1e-6);
        assert_eq!(run.glyphs.iter().map(|g| g.1.as_str()).collect::<String>(), "x\u{301}y");
    }
}
