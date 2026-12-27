//! Genuine vertical writing (WMode 1), one proven profile: a Type 0 font under Identity-V or an embedded two-byte
//! CMap, one upright column drawn by one positioned show, and characters the font already maps. The pinned line
//! reader measures every line along x, so geometry here is read from the operators with `/W2` and `/DW2`.
use super::{Clip, TextMutation, clip_shape, pieces, resources_of, tag_replaces, text_clips};
use crate::edit_metrics::{self, VerticalCodes};
use crate::fallback::{self, refused};
use crate::transaction::Staged;
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op, num, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, PdfString, Stream};
use pdfcraft_edit::text::TextLine;
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use unicode_normalization::UnicodeNormalization;

const MAX_GLYPHS: usize = 2048;
const MAX_METRICS: usize = 1 << 17;

/// Whether `font` writes downwards: a `-V` name, or an embedded CMap saying `/WMode 1`.
pub(crate) fn is_vertical(document: &Document, font: &Dict) -> bool {
    if font.name(b"Subtype") != Some(b"Type0") {
        return false;
    }
    match font.get(b"Encoding").map(|v| document.resolve(v)).as_deref() {
        Some(Object::Name(n)) => n.ends_with(b"-V"),
        Some(Object::Stream(s)) => match s.dict.int(b"WMode") {
            Some(mode) => mode == 1,
            None => s.decoded_within(1 << 20).is_ok_and(|data| {
                pdfcraft_content::parse(&data).ops.iter().any(|op| op.is("def") && op.name(0) == Some(b"WMode") && op.num(1) == Some(1.))
            }),
        },
        _ => false,
    }
}

fn unmeasured() -> ErrorBody {
    refused("source_font_vertical", "The vertical metrics of this font cannot be read, so its text cannot be placed; nothing was changed.")
}

struct Font {
    codes: VerticalCodes,
    /// `/W2`: single CIDs and CID ranges to (w1, vx, vy) in thousandths.
    single: HashMap<u32, [f64; 3]>,
    ranges: Vec<(u32, u32, [f64; 3])>,
    /// `/DW2`: (vy, w1).
    default: [f64; 2],
}

/// Width, vertical advance and position vector of one code, in em.
#[derive(Clone, Copy)]
struct Measure {
    w0: f64,
    w1: f64,
    vx: f64,
    vy: f64,
}

impl Font {
    fn read(document: &Document, font: &Dict) -> Result<Self, ErrorBody> {
        let codes = edit_metrics::vertical_codes(document, font).map_err(|reason| {
            refused(reason, "Only Identity-V and embedded two-byte vertical CMaps can be edited; nothing was changed.")
        })?;
        let descendants = font.get(b"DescendantFonts").map(|v| document.resolve(v));
        let descendant = descendants
            .as_deref()
            .and_then(Object::as_array)
            .and_then(|a| <&[Object; 1]>::try_from(a.as_slice()).ok())
            .and_then(|[d]| document.dict(d))
            .filter(|d| matches!(d.name(b"Subtype"), Some(b"CIDFontType0" | b"CIDFontType2")))
            .ok_or_else(unmeasured)?;
        let array = |key: &[u8]| -> Result<Option<Vec<Object>>, ErrorBody> {
            descendant
                .get(key)
                .map(|v| document.resolve(v).as_array().filter(|a| a.len() <= MAX_METRICS).cloned().ok_or_else(unmeasured))
                .transpose()
        };
        let number = |o: &Object| document.resolve(o).as_f64().filter(|v| v.is_finite() && v.abs() <= 1e5).ok_or_else(unmeasured);
        let cid = |o: &Object| number(o).and_then(|v| if v >= 0. && v.fract() == 0. { Ok(v as u32) } else { Err(unmeasured()) });
        let default = match array(b"DW2")? {
            None => [880., -1000.],
            Some(a) => match a.as_slice() {
                [vy, w1] => [number(vy)?, number(w1)?],
                _ => return Err(unmeasured()),
            },
        };
        let (mut single, mut ranges) = (HashMap::new(), Vec::new());
        let w2 = array(b"W2")?.unwrap_or_default();
        let mut i = 0;
        while i < w2.len() {
            let first = cid(&w2[i])?;
            let next = w2.get(i + 1).ok_or_else(unmeasured)?;
            if let Some(list) = document.resolve(next).as_array() {
                if list.len() % 3 != 0 || single.len() + list.len() / 3 > MAX_METRICS {
                    return Err(unmeasured());
                }
                for (k, m) in list.chunks_exact(3).enumerate() {
                    let at = u32::try_from(k).ok().and_then(|k| first.checked_add(k)).ok_or_else(unmeasured)?;
                    single.insert(at, [number(&m[0])?, number(&m[1])?, number(&m[2])?]);
                }
                i += 2;
            } else {
                let m = w2.get(i + 2..i + 5).ok_or_else(unmeasured)?;
                ranges.push((first, cid(next)?, [number(&m[0])?, number(&m[1])?, number(&m[2])?]));
                i += 5;
            }
        }
        Ok(Self { codes, single, ranges, default })
    }

    fn measure(&self, code: u16) -> Option<Measure> {
        let cid = self.codes.cid(u32::from(code)).filter(|c| *c != 0)?;
        let w0 = self.codes.metrics.width(u32::from(code));
        let [w1, vx, vy] = self
            .single
            .get(&cid)
            .or_else(|| self.ranges.iter().find(|(a, b, _)| (*a..=*b).contains(&cid)).map(|r| &r.2))
            .map_or([self.default[1] / 1000., w0 / 2., self.default[0] / 1000.], |m| m.map(|v| v / 1000.));
        Some(Measure { w0, w1, vx, vy })
    }
}

#[derive(Clone)]
struct Glyph {
    code: u16,
    text: String,
    /// The `TJ` number before it.
    adjust: f64,
    /// Where its cell starts along y, in text units from the show's start.
    pen: f64,
}

/// One show in a vertical font.
#[derive(Clone)]
pub(crate) struct Column {
    font: Rc<Font>,
    name: Vec<u8>,
    size: f64,
    tc: f64,
    th: f64,
    rise: f64,
    /// Text space to user space: upright, so only scales and the origin.
    matrix: [f64; 6],
    glyphs: Vec<Glyph>,
    /// The `TJ` number after the last glyph.
    tail: f64,
    pub text: String,
    /// Its glyphs' advance cells and em boxes, in user space.
    pub rect: [f64; 4],
    /// Why it must not be rewritten.
    why: Option<ErrorBody>,
}

impl Column {
    /// Sets every pen position and returns what these glyphs cover.
    fn place(&self, glyphs: &mut [Glyph]) -> Option<[f64; 4]> {
        let mut pen = 0.;
        let mut r = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
        for glyph in glyphs {
            let m = self.font.measure(glyph.code)?;
            pen -= glyph.adjust / 1000. * self.size;
            glyph.pen = pen;
            let x = -m.vx * self.size * self.th;
            let (top, next) = (self.rise + pen, self.rise + pen + m.w1 * self.size);
            // The outline hangs `vy` below the pen, which need not be where the advance cell is.
            let (low, high) = (top - (m.vy + 0.2) * self.size, top - (m.vy - 0.8) * self.size);
            r = [r[0].min(x), r[1].min(next).min(low), r[2].max(x + m.w0 * self.size * self.th), r[3].max(top).max(high)];
            // `Tw` is for one-byte code 32 only, which a two-byte encoding never writes.
            pen += m.w1 * self.size + self.tc;
        }
        let [a, _, _, d, e, f] = self.matrix;
        r.iter().all(|v| v.is_finite()).then(|| [e + a * r[0], f + d * r[1], e + a * r[2], f + d * r[3]])
    }
}

type Columns = BTreeMap<usize, Result<Column, ErrorBody>>;

/// Every show in a vertical font by operator index, with its column or why it has no geometry.
fn scan(document: &Document, page: &Page, ops: &[Op]) -> Columns {
    #[derive(Clone)]
    struct State {
        ctm: Matrix,
        font: Vec<u8>,
        size: f64,
        tc: f64,
        th: f64,
        rise: f64,
        leading: f64,
        mode: f64,
        clip: Option<&'static str>,
    }
    let resources = resources_of(document, page);
    let mut fonts: HashMap<Vec<u8>, Option<Result<Rc<Font>, ErrorBody>>> = HashMap::new();
    let mut state = State { ctm: Matrix::IDENTITY, font: Vec::new(), size: 0., tc: 0., th: 1., rise: 0., leading: 0., mode: 0., clip: None };
    let (mut saved, mut tags) = (Vec::new(), Vec::new());
    let (mut tm, mut tlm) = (Matrix::IDENTITY, Matrix::IDENTITY);
    // Whether the pen is where the line matrix says, and the column the last show drew.
    let (mut placed, mut last) = (true, None::<usize>);
    let mut out = Columns::new();
    let split = || {
        refused(
            "text_edit_vertical_split",
            "This column is drawn by more than one text operator without being positioned again; nothing was changed.",
        )
    };
    for (at, op) in ops.iter().enumerate() {
        let n = |i| op.num(i).unwrap_or(f64::NAN);
        match op.op.as_slice() {
            b"q" if saved.len() < 64 => saved.push(state.clone()),
            b"Q" => state = saved.pop().unwrap_or_else(|| state.clone()),
            b"cm" => state.ctm = op.nums::<6>().map_or(state.ctm, |m| Matrix(m).then(&state.ctm)),
            b"W" | b"W*" => {
                let shape = clip_shape(ops, at);
                let [_, b, c, ..] = state.ctm.0;
                if b != 0. || c != 0. {
                    state.clip = Some("text_edit_clip_turned");
                } else if !matches!(shape, Clip::Rect(_)) {
                    state.clip = Some(shape.reason());
                }
            }
            b"BMC" | b"BDC" => tags.push(tag_replaces(document, &resources, op)),
            b"EMC" => {
                tags.pop();
            }
            b"Tf" => {
                state.font = op.name(0).unwrap_or_default().to_vec();
                state.size = n(1);
            }
            b"Tc" => state.tc = n(0),
            b"Tz" => state.th = n(0) / 100.,
            b"Ts" => state.rise = n(0),
            b"Tr" => state.mode = n(0),
            b"TL" => state.leading = n(0),
            b"BT" => (tm, tlm, placed) = (Matrix::IDENTITY, Matrix::IDENTITY, true),
            b"Tm" => {
                tlm = op.nums::<6>().map_or(tlm, Matrix);
                (tm, placed) = (tlm, true);
            }
            b"Td" | b"TD" | b"T*" => {
                let [x, y] = if op.is("T*") { [0., -state.leading] } else { [n(0), n(1)] };
                if op.is("TD") {
                    state.leading = -y;
                }
                tlm = Matrix([1., 0., 0., 1., x, y]).then(&tlm);
                (tm, placed) = (tlm, true);
            }
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                let next_line = matches!(op.op.as_slice(), b"'" | b"\"");
                if op.is("\"") {
                    state.tc = n(1);
                }
                let follows = !placed && !next_line;
                if follows && let Some(Ok(before)) = last.and_then(|i| out.get_mut(&i)) {
                    before.why.get_or_insert_with(split);
                }
                (placed, last) = (false, None);
                let font = fonts.entry(state.font.clone()).or_insert_with(|| {
                    let name = std::str::from_utf8(&state.font).ok()?;
                    let dict = fallback::font_dict(document, page, name).ok()?;
                    is_vertical(document, &dict).then(|| Font::read(document, &dict).map(Rc::new))
                });
                let Some(font) = font.clone() else { continue };
                last = Some(at);
                let column = font.and_then(|font| {
                    let m = tm.then(&state.ctm).0;
                    if !(m[0] > 0. && m[3] > 0. && m[1].abs() <= 1e-6 * m[0] && m[2].abs() <= 1e-6 * m[3]) {
                        return Err(refused(
                            "text_edit_text_turned",
                            "This vertical text is turned or slanted; only an upright column can be edited and nothing was changed.",
                        ));
                    }
                    if !(state.size > 0. && state.th > 0. && state.tc.is_finite() && state.rise.is_finite()) {
                        return Err(unmeasured());
                    }
                    let why = if next_line || follows {
                        Some(split())
                    } else if tags.contains(&true) {
                        Some(refused(
                            "text_edit_replacement_text",
                            "This text is in an optional layer or carries separate replacement text; nothing was changed.",
                        ))
                    } else if let Some(reason) = state.clip {
                        Some(refused(reason, "This vertical text is cut to a shape that is not a plain upright rectangle; nothing was changed."))
                    } else if state.mode != 0. && state.mode != 2. {
                        Some(refused("text_edit_vertical_paint", "This vertical text is not painted as ordinary text; nothing was changed."))
                    } else {
                        None
                    };
                    let mut column = Column {
                        name: state.font.clone(),
                        size: state.size,
                        tc: state.tc,
                        th: state.th,
                        rise: state.rise,
                        matrix: m,
                        glyphs: Vec::new(),
                        tail: 0.,
                        text: String::new(),
                        rect: [0.; 4],
                        why,
                        font,
                    };
                    let items = match op.operands.last() {
                        Some(Object::Array(a)) => a.as_slice(),
                        Some(one) => std::slice::from_ref(one),
                        None => &[],
                    };
                    for item in items {
                        let Object::String(s) = item else {
                            column.tail += item.as_f64().ok_or_else(unmeasured)?;
                            continue;
                        };
                        if s.bytes.len() % 2 != 0 || column.glyphs.len() + s.bytes.len() / 2 > MAX_GLYPHS {
                            return Err(unmeasured());
                        }
                        for pair in s.bytes.as_chunks::<2>().0 {
                            let code = u16::from_be_bytes(*pair);
                            let text = column.font.codes.metrics.text_of(u32::from(code)).filter(|t| !t.is_empty()).ok_or_else(|| {
                                refused("source_encoding_ambiguous", "Not every character of this vertical text has a Unicode mapping; nothing was changed.")
                            })?;
                            let text = text.into_owned();
                            column.text.push_str(&text);
                            column.glyphs.push(Glyph { code, text, adjust: std::mem::take(&mut column.tail), pen: 0. });
                        }
                    }
                    let mut glyphs = std::mem::take(&mut column.glyphs);
                    column.rect = column.place(&mut glyphs).filter(|_| !glyphs.is_empty()).ok_or_else(unmeasured)?;
                    column.glyphs = glyphs;
                    Ok(column)
                });
                out.insert(at, column);
            }
            _ => {}
        }
    }
    out
}

/// The columns of the page that have a true box, by operator index; the overlay places its spans with them.
pub(crate) fn columns(document: &Document, page: &Page) -> Result<BTreeMap<usize, Column>, ErrorBody> {
    let vertical = fallback::fonts(document, page)
        .is_ok_and(|all| all.iter().any(|(_, f)| document.dict(f).is_some_and(|f| is_vertical(document, &f))));
    if !vertical {
        return Ok(BTreeMap::new());
    }
    let ops = pieces(document, page, None)?.parse().ops;
    Ok(scan(document, page, &ops).into_iter().filter_map(|(at, c)| Some((at, c.ok()?))).collect())
}

/// Punctuation, brackets, dashes and small kana are drawn differently upright and downwards, so a font's Unicode
/// map alone does not say which form a code draws.
fn has_vertical_form(c: char) -> bool {
    c.is_ascii_punctuation()
        || matches!(u32::from(c),
            0x2010..=0x2027 | 0x3001..=0x3002 | 0x3008..=0x3011 | 0x3013..=0x301f | 0x30a0 | 0x30fc | 0xff01..=0xff0f
            | 0xff1a..=0xff20 | 0xff3b..=0xff40 | 0xff5b..=0xff65 | 0xffe3 | 0x31f0..=0x31ff)
        || "ぁぃぅぇぉっゃゅょゎゕゖァィゥェォッャュョヮヵヶ".contains(c)
}

/// The code that draws `c` downwards: one a column of this page already uses, else the font's own map.
fn code_of(c: char, column: &Column, all: &Columns) -> Result<u16, ErrorBody> {
    let used = all
        .values()
        .filter_map(|other| other.as_ref().ok())
        .filter(|other| other.name == column.name)
        .flat_map(|other| &other.glyphs)
        .find(|g| g.text.chars().eq([c]));
    if let Some(glyph) = used {
        return Ok(glyph.code);
    }
    if has_vertical_form(c) {
        return Err(refused(
            "text_edit_vertical_form",
            "This character has a separate vertical shape and no column of this page shows which code draws it; nothing was changed.",
        )
        .detail("missing", json!([c.to_string()])));
    }
    let metrics = &column.font.codes.metrics;
    metrics
        .encode(c.encode_utf8(&mut [0; 4]))
        .and_then(|bytes| <[u8; 2]>::try_from(bytes).ok())
        .map(u16::from_be_bytes)
        .filter(|code| column.font.measure(*code).is_some() && metrics.text_of(u32::from(*code)).is_some_and(|t| t.chars().eq([c])))
        .ok_or_else(|| {
            refused("missing_glyph", "The vertical font has no glyph for some of the new text; nothing was changed.")
                .detail("missing", json!([c.to_string()]))
        })
}

/// A prepared rewrite of one column.
#[derive(Clone)]
pub(super) struct Replacement {
    pub full: String,
    pub column: Column,
    at: usize,
    glyphs: Vec<Glyph>,
}

/// The replacement `command` asks of the vertical line `line`, or the refusal that names why there is none.
pub(super) fn route(
    document: &Document,
    page: &Page,
    line: &TextLine,
    command: &Map<String, Value>,
    control: Option<&ExecutionControl>,
) -> Result<Replacement, ErrorBody> {
    if command.get("kind").and_then(Value::as_str) != Some("text.replace") {
        return Err(refused("text_style_vertical", "Only the characters of vertical text can be replaced; nothing was changed."));
    }
    let font = fallback::font_dict(document, page, &line.font)?;
    // Name the font's own problem before the column's.
    Font::read(document, &font)?;
    let at = line.paint_pos().1;
    let ops = pieces(document, page, control)?.parse().ops;
    let mut all = scan(document, page, &ops);
    let column = all.get(&at).cloned().ok_or_else(|| {
        refused("text_edit_vertical_split", "This column could not be told apart from the text beside it; nothing was changed.")
    })??;
    if let Some(why) = column.why.clone() {
        return Err(why);
    }
    all.retain(|_, c| c.is_ok());
    let new = command.get("new_text").and_then(Value::as_str).filter(|s| s.len() <= super::MAX_TEXT);
    let new: String = new.ok_or_else(|| super::bad("Give replacement text."))?.nfc().collect();
    let full = match command.get("expect_old").and_then(Value::as_str) {
        Some(expected) => {
            let start = column.text.find(expected).ok_or_else(|| {
                refused("expected_text_mismatch", "The selected source no longer contains the expected text; nothing was replaced.")
            })?;
            let mut full = column.text.clone();
            full.replace_range(start..start + expected.len(), &new);
            full
        }
        None => new,
    };
    if full.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')) {
        return Err(refused("text_edit_line_break", "A column replacement cannot introduce line breaks or control characters."));
    }
    if let Some(error) = fallback::shaping_refusal(&full) {
        return Err(error);
    }
    // Unchanged glyphs at both ends keep their codes (and so their vertical shapes) and adjustments.
    let old = &column.glyphs;
    let (mut head, mut tail, mut rest) = (0, old.len(), full.as_str());
    while head < tail && let Some(left) = rest.strip_prefix(old[head].text.as_str()) {
        (head, rest) = (head + 1, left);
    }
    while tail > head && let Some(left) = rest.strip_suffix(old[tail - 1].text.as_str()) {
        (tail, rest) = (tail - 1, left);
    }
    let mut glyphs = old[..head].to_vec();
    for c in rest.chars() {
        glyphs.push(Glyph { code: code_of(c, &column, &all)?, text: c.to_string(), adjust: 0., pen: 0. });
        if glyphs.len() > MAX_GLYPHS {
            return Err(super::limit());
        }
    }
    glyphs.extend_from_slice(&old[tail..]);
    column.place(&mut glyphs).ok_or_else(unmeasured)?;
    Ok(Replacement { full, column, at, glyphs })
}

/// The `TJ` that draws `glyphs`.
fn show(glyphs: &[Glyph], tail: f64) -> Op {
    let (mut items, mut bytes) = (Vec::new(), Vec::new());
    let string = |bytes: &mut Vec<u8>| Object::String(PdfString { bytes: std::mem::take(bytes), hex: true });
    for glyph in glyphs {
        if glyph.adjust != 0. {
            if !bytes.is_empty() {
                items.push(string(&mut bytes));
            }
            items.push(num(glyph.adjust));
        }
        bytes.extend(glyph.code.to_be_bytes());
    }
    if !bytes.is_empty() {
        items.push(string(&mut bytes));
    }
    if tail != 0. {
        items.push(num(tail));
    }
    Op::new("TJ", vec![Object::Array(items)])
}

impl TextMutation {
    pub(super) fn apply_vertical(
        &self,
        replacement: &Replacement,
        document: &mut Document,
        page: &Page,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        if replacement.full == replacement.column.text {
            return Ok(None);
        }
        let content = pieces(document, page, control)?;
        let ops = content.parse().ops;
        let span = ops.get(replacement.at).ok_or_else(super::unsupported)?.span.clone();
        // Every later show is positioned on its own (`scan` proved it), so the pen needs no correction.
        // shortcut: link annotations over the column keep their old height, move them when one is reported.
        let new = show(&replacement.glyphs, replacement.column.tail);
        let contents = content
            .splice(vec![(span, serialize_ops(&[new]))])
            .into_iter()
            .map(|bytes| Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), &bytes)))))
            .collect::<Vec<_>>();
        document
            .update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(contents)))
            .map_err(|_| super::unsupported())?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects: [page.obj.num].into_iter().collect(),
                new_objects: true,
                pages: [self.page].into_iter().collect(),
                moves_text: true,
                ..Default::default()
            },
            fields: Map::from_iter([
                ("reason".into(), json!("Vertical text replaced in its source font.")),
                ("font".into(), json!(self.old.base_font)),
                ("notes".into(), json!([])),
            ]),
        }))
    }

    pub(super) fn check_vertical(&self, replacement: &Replacement, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let changed = || failure("text_edit_runs", "Text editing moved or restyled unrelated text.");
        let unread = || failure("text_edit_readback", "The vertical text did not read back with its codes and positions.");
        let page = |d: &Document| pdfcraft_model::pages(d).into_iter().nth(self.page).ok_or_else(changed);
        let (a, b) = (page(before)?, page(after)?);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        ad.remove(b"Contents");
        bd.remove(b"Contents");
        if ad != bd {
            return Err(failure("text_edit_resources", "Editing changed unrelated page attributes or font resources."));
        }
        let was = pieces(before, &a, None)?.parse().ops;
        let now = pieces(after, &b, None)?.parse().ops;
        let at = replacement.at;
        if was.len() != now.len()
            || was.iter().zip(&now).enumerate().any(|(i, (x, y))| i != at && (x.op != y.op || x.operands != y.operands))
        {
            return Err(changed());
        }
        let column = &replacement.column;
        let old = column.rect;
        let mut new = old;
        if replacement.full.is_empty() {
            if now.get(at).is_none_or(|op| *op.operands != show(&[], column.tail).operands) {
                return Err(unread());
            }
        } else {
            let read = scan(after, &b, &now).remove(&at).and_then(Result::ok).ok_or_else(unread)?;
            if read.text != replacement.full
                || read.matrix.iter().zip(column.matrix).any(|(x, y)| (x - y).abs() > 1e-4)
                || (read.size - column.size).abs() > 1e-4
                || read.glyphs.len() != replacement.glyphs.len()
                || read.glyphs.iter().zip(&replacement.glyphs).any(|(x, y)| x.code != y.code || (x.pen - y.pen).abs() > 0.002 * column.size)
            {
                return Err(unread());
            }
            new = read.rect;
        }
        let overrun = || refused("text_edit_overrun", "The new column would run into something below it or off the page. Nothing was changed.");
        let crop = b.crop(after);
        if new[0] < crop[0] - 0.5 || new[1] < crop[1] - 0.5 || new[2] > crop[2] + 0.5 || new[3] > crop[3] + 0.5 {
            return Err(overrun());
        }
        text_clips(&was)?.guard(old, new)?;
        let em = column.size * column.matrix[3];
        // Whatever the longer column covers below the old one must have been blank.
        let top = old[1] - em * 0.05;
        if new[1] < top
            && !crate::flow::one_colour(
                &super::rgba(before, self.page)?,
                crate::overlay::displayed_box(&a, before, [new[0], new[1], new[2], top])?,
            )
        {
            return Err(overrun());
        }
        // Outlines may reach past their cells.
        let ink = em * 0.25;
        let region = [old[0].min(new[0]) - ink, old[1].min(new[1]) - ink, old[2].max(new[2]) + ink, old[3].max(new[3]) + ink];
        super::pixel_guard(before, after, self.page, crate::overlay::displayed_box(&a, before, region)?)
    }
}

/// What a click reports for a vertical line.
pub(super) fn info(replacement: &Replacement, line: &TextLine, page: &Page, document: &Document, bbox: [f64; 4], geo: &str) -> Value {
    let size = line.size * page.user_unit(document);
    let xref = match fallback::fonts(document, page).ok().and_then(|f| f.get(line.font.as_bytes()).cloned()) {
        Some(Object::Ref(r)) => r.num,
        _ => 0,
    };
    json!({"found":true,"geo":geo,"text":replacement.column.text,"font_res":line.font,"font_name":line.base_font,
        "font_size":size,"font_size_raw":line.size,"font_xref":xref,"bbox":bbox,"patchable":true,"vertical":true,
        "style":{"bold":line.bold,"italic":line.italic,"real_bold":false,"real_italic":false,"can_slant":false},
        "block":null,"paragraph":null,"marker":null,"font_tier":"B",
        "paragraph_refused":"Vertical text is edited one column at a time, without paragraph reflow."})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_edit::source_lines;
    use crate::transaction::Mutation;
    use skrifa::{FontRef, MetadataProvider};

    const INTER: &[u8] = include_bytes!("../../../../assets/fonts/Inter-Regular.ttf");

    fn gid(c: char) -> u16 {
        u16::try_from(FontRef::new(INTER).unwrap().charmap().map(c).unwrap().to_u32()).unwrap()
    }

    /// A 300 pt page whose font `V` is Inter under Identity-V, knowing `a b c d (`, drawing `body`.
    fn page(body: &str) -> Document {
        let mut doc = Document::new_empty();
        let id = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300., 300.).unwrap();
        let map: String = "abcd(".chars().map(|c| format!("<{:04X}> <{:04X}>\n", gid(c), u32::from(c))).collect();
        let unicode = format!("1 begincodespacerange <0000> <FFFF> endcodespacerange\n5 beginbfchar\n{map}endbfchar");
        let mut stream = |bytes: Vec<u8>| Object::Ref(doc.add(Object::Stream(Stream::from_raw(Dict::new(), bytes))));
        let (unicode, program, content) = (stream(unicode.into_bytes()), stream(INTER.to_vec()), stream(body.as_bytes().to_vec()));
        let dict = |entries: Vec<(&str, Object)>| {
            Object::Dict(entries.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
        };
        let descriptor = dict(vec![("Type", Object::name("FontDescriptor")), ("FontName", Object::name("Inter")), ("Flags", Object::Int(32)), ("FontFile2", program)]);
        let descendant = dict(vec![
            ("Type", Object::name("Font")),
            ("Subtype", Object::name("CIDFontType2")),
            ("BaseFont", Object::name("Inter")),
            ("CIDToGIDMap", Object::name("Identity")),
            // `b` alone advances half an em.
            ("W2", Object::Array(vec![Object::Int(i64::from(gid('b'))), Object::Array(vec![Object::Int(-500), Object::Int(300), Object::Int(880)])])),
            ("FontDescriptor", descriptor),
        ]);
        let font = dict(vec![
            ("Type", Object::name("Font")),
            ("Subtype", Object::name("Type0")),
            ("BaseFont", Object::name("Inter")),
            ("Encoding", Object::name("Identity-V")),
            ("ToUnicode", unicode),
            ("DescendantFonts", Object::Array(vec![descendant])),
        ]);
        let resources = dict(vec![("Font", dict(vec![("V", font)]))]);
        doc.update_dict(id, |d| {
            d.set(b"Resources".to_vec(), resources);
            d.set(b"Contents".to_vec(), content);
        })
        .unwrap();
        let bytes = pdfcraft_cos::write_incremental(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
        Document::open(std::sync::Arc::new(bytes)).unwrap()
    }

    fn hex(text: &str) -> String {
        text.chars().map(|c| format!("{:04X}", gid(c))).collect()
    }

    fn column(text: &str, rest: &str) -> Document {
        page(&format!("BT /V 20 Tf 1 0 0 1 100 250 Tm <{}> Tj ET {rest}", hex(text)))
    }

    fn replace(doc: &Document, new: &str) -> Result<Replacement, ErrorBody> {
        let page = pdfcraft_model::pages(doc).remove(0);
        let line = source_lines(doc, 0).unwrap().remove(0);
        let command = json!({"kind": "text.replace", "new_text": new});
        route(doc, &page, &line, command.as_object().unwrap(), None)
    }

    fn mutation(doc: &Document, replacement: Replacement) -> TextMutation {
        TextMutation {
            kind: "text.replace".into(),
            page: 0,
            line: 0,
            old: source_lines(doc, 0).unwrap().remove(0),
            source_box: [0.; 4],
            action: super::super::Action::Vertical(Box::new(replacement)),
            allow_shift: false,
        }
    }

    fn written(before: &Document, mutation: &TextMutation) -> Result<Document, ErrorBody> {
        let mut candidate = before.clone();
        mutation.apply(&mut candidate, None)?.unwrap();
        let bytes = pdfcraft_cos::write_incremental(&candidate, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        mutation.check(before, &after)?;
        Ok(after)
    }

    #[test]
    fn a_column_is_measured_downwards_from_w2_and_dw2() {
        let doc = column("abc", "");
        let page = pdfcraft_model::pages(&doc).remove(0);
        let found = columns(&doc, &page).unwrap().into_values().next().unwrap();
        assert_eq!(found.text, "abc");
        // 20 + 10 + 20 points down from the start; the last em box hangs 1.6 pt lower.
        assert!((found.rect[3] - 250.).abs() < 1e-6 && (found.rect[1] - 198.4).abs() < 1e-6, "{:?}", found.rect);
        assert!(found.rect[0] < 100. && found.rect[2] > 100.);
    }

    #[test]
    fn a_column_is_replaced_and_keeps_its_top() {
        let before = column("abc", "BT /V 20 Tf 1 0 0 1 200 100 Tm <0001> Tj ET");
        let after = written(&before, &mutation(&before, replace(&before, "abddc").unwrap())).unwrap();
        let page = pdfcraft_model::pages(&after).remove(0);
        let found = columns(&after, &page).unwrap().into_values().next().unwrap();
        assert_eq!(found.text, "abddc");
        assert!((found.rect[3] - 250.).abs() < 1e-6 && (found.rect[1] - 158.4).abs() < 1e-6, "{:?}", found.rect);
    }

    #[test]
    fn a_longer_column_never_covers_content_or_leaves_the_page() {
        let before = column("ab", "0 0 0 rg 80 170 40 20 re f");
        let longer = mutation(&before, replace(&before, "abcd").unwrap());
        assert_eq!(written(&before, &longer).unwrap_err().reason, "text_edit_overrun");
        let before = column("ab", "");
        let off = mutation(&before, replace(&before, &"a".repeat(20)).unwrap());
        assert_eq!(written(&before, &off).unwrap_err().reason, "text_edit_overrun");
    }

    #[test]
    fn what_is_not_proven_is_refused_by_name() {
        let reason = |doc: &Document, new: &str| replace(doc, new).err().map(|e| e.reason);
        assert_eq!(reason(&column("ab", ""), "az").as_deref(), Some("missing_glyph"));
        assert_eq!(reason(&column("ab", ""), "a(").as_deref(), Some("text_edit_vertical_form"));
        // Already used downwards, so its code is proven.
        assert_eq!(reason(&column("a(", ""), "(a").as_deref(), None);
        let split = page(&format!("BT /V 20 Tf 100 250 Td <{}> Tj <{}> Tj ET", hex("ab"), hex("cd")));
        assert_eq!(reason(&split, "a").as_deref(), Some("text_edit_vertical_split"));
        let turned = page(&format!("BT /V 20 Tf 0 1 -1 0 100 100 Tm <{}> Tj ET", hex("ab")));
        assert_eq!(reason(&turned, "a").as_deref(), Some("text_edit_text_turned"));
    }
}
