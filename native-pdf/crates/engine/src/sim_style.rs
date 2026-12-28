//! Simulated bold (outline stroke) and italic (sheared text matrix) for one whole source line
//! whose document embeds no matching face, as `pdf_style._fake_bold/_fake_italic` do. The page
//! gets new content streams; the old ones, every font and every resource stay byte-identical.
use crate::fallback::refused;
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op, Pieces, num, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_edit::text::TextLine;
use pdfcraft_model::Page;

/// tan(12 degrees), the lean common oblique faces and MuPDF's synthetic italic use.
pub const SHEAR: f64 = 0.21;
/// Stroke width as a fraction of the rendered size: about a real bold stem's extra weight.
const BOLD_STROKE: f64 = 0.045;
type M = [f64; 6];
const I: M = [1., 0., 0., 1., 0., 0.];

pub(crate) fn mul(a: M, b: M) -> M {
    [
        a[0] * b[0] + a[1] * b[2],
        a[0] * b[1] + a[1] * b[3],
        a[2] * b[0] + a[3] * b[2],
        a[2] * b[1] + a[3] * b[3],
        a[4] * b[0] + a[5] * b[2] + b[4],
        a[4] * b[1] + a[5] * b[3] + b[5],
    ]
}
fn unsupported() -> ErrorBody {
    refused(
        "text_style_run_unsupported",
        "Styling needs an independently identifiable text-showing operator; the text was left unchanged.",
    )
}

#[derive(Clone)]
struct Gs {
    ctm: M,
    fill: Vec<Op>,
    stroke: Vec<Op>,
    fill_space: Option<Op>,
    stroke_space: Option<Op>,
    width: f64,
    render: i64,
    /// Current font resource and size, character spacing, word spacing, horizontal scale (percent).
    font: Option<(Vec<u8>, f64)>,
    tc: f64,
    tw: f64,
    tz: f64,
    rise: f64,
    /// Lines are drawn dashed or with round or square ends.
    fancy: [bool; 2],
    /// The `ExtGState` resources applied so far.
    ext: Vec<Vec<u8>>,
}
/// Where a line's single show operator sits, with the graphics state its styling must restore.
pub struct Site {
    pieces: Pieces,
    read: std::rc::Rc<pdfcraft_content::Parsed>,
    index: usize,
    tm: M,
    gs: Gs,
    /// Whether a text matrix can be written here without moving the text that follows.
    pub slant: Result<(), String>,
}
impl Site {
    pub fn index(&self) -> usize {
        self.index
    }
    /// Whether an operator between the show at `from` and this one sets the text position, so the
    /// advance of the shows before it does not carry on to this one.
    pub fn repositioned_since(&self, from: usize) -> bool {
        self.read.ops[from + 1..self.index].iter().any(|op| {
            matches!(
                op.op.as_slice(),
                b"Td" | b"TD" | b"T*" | b"Tm" | b"BT" | b"ET" | b"'" | b"\""
            )
        })
    }
    pub fn op(&self) -> &Op {
        &self.read.ops[self.index]
    }
    pub fn tm(&self) -> [f64; 6] {
        self.tm
    }
    pub fn ctm(&self) -> [f64; 6] {
        self.gs.ctm
    }
    /// The font resource name and size the show operator draws with.
    pub fn font(&self) -> Option<&(Vec<u8>, f64)> {
        self.gs.font.as_ref()
    }
    pub fn spacing(&self) -> (f64, f64, f64) {
        (self.gs.tc, self.gs.tw, self.gs.tz / 100.)
    }
    /// The text rise (`Ts`) in effect at the show, text space.
    pub fn rise(&self) -> f64 {
        self.gs.rise
    }
    /// The operators that give strokes `color`, or else the colour the text is filled with.
    pub fn stroke_like_fill(&self, color: Option<[f64; 3]>) -> Vec<Op> {
        if let Some([r, g, b]) = color {
            return vec![Op::new("RG", vec![num(r), num(g), num(b)])];
        }
        let fill = &self.gs.fill;
        if fill.is_empty() {
            return vec![Op::new("G", vec![num(0.)])];
        }
        self.gs.fill_space.iter().chain(fill).map(upper).collect()
    }
    /// The `ET` that closes this show's text object, when only text operators lie between: drawing
    /// can go right after it under the very matrix the text has.
    pub fn text_object_end(&self) -> Option<std::ops::Range<usize>> {
        for op in &self.read.ops[self.index + 1..] {
            match op.op.as_slice() {
                b"ET" => return Some(op.span.clone()),
                b"q" | b"Q" | b"cm" | b"BT" => return None,
                _ => {}
            }
        }
        None
    }
    pub fn bold(&self) -> bool {
        self.gs.render == 2
    }
    pub fn render_mode(&self) -> i64 {
        self.gs.render
    }
    pub fn italic(&self) -> bool {
        self.tm[2].abs() > 1e-6
    }
}

pub fn locate(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
) -> Result<Site, ErrorBody> {
    locate_in(document, page, line, control, false)
}

/// `locate` for a replacement that rewrites only this show operator. pdfTeX draws a whole page in one
/// `BT`, so earlier shows in the same text object are fine here: the position check below still ties
/// the operator to the line's own start. Other chained shows require an exact Parts ownership proof.
pub fn locate_in(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
    allow_earlier_shows: bool,
) -> Result<Site, ErrorBody> {
    locate_core(
        document,
        page,
        line,
        control,
        allow_earlier_shows,
        line.paint_pos().1,
        true,
    )
}

/// The indices of the show operators up to and including the line's last one, in drawing order.
pub fn show_indices(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
) -> Result<Vec<usize>, ErrorBody> {
    let read = crate::text_edit::parsed(document, page, control)?;
    let ops = &read.ops;
    let last = line.paint_pos().1;
    Ok((0..=last.min(ops.len().saturating_sub(1)))
        .filter(|i| ops[*i].is("Tj") || ops[*i].is("TJ"))
        .collect())
}

/// `locate_in` for the show operator at `index`, one of several that draw a line. Such a run need not
/// start where the line starts, so only its baseline height is tied to the line.
pub fn locate_run(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
    index: usize,
) -> Result<Site, ErrorBody> {
    locate_core(document, page, line, control, true, index, false)
}

/// The graphics and text state while a page's operators are read in order.
struct Walk {
    gs: Gs,
    stack: Vec<Gs>,
    tm: M,
    tlm: M,
    lead: f64,
    shows: usize,
}
impl Walk {
    fn new() -> Self {
        Self {
            gs: Gs {
                ctm: I,
                fill: vec![],
                stroke: vec![],
                fill_space: None,
                stroke_space: None,
                width: 1.,
                render: 0,
                font: None,
                tc: 0.,
                tw: 0.,
                tz: 100.,
                rise: 0.,
                fancy: [false; 2],
                ext: vec![],
            },
            stack: vec![],
            tm: I,
            tlm: I,
            lead: 0.,
            shows: 0,
        }
    }
    fn td(&mut self, tx: f64, ty: f64) {
        self.tlm = mul([1., 0., 0., 1., tx, ty], self.tlm);
        self.tm = self.tlm;
    }
    fn step(&mut self, op: &Op) -> Result<(), ErrorBody> {
        match op.op.as_slice() {
            b"q" => self.stack.push(self.gs.clone()),
            b"Q" => {
                if let Some(saved) = self.stack.pop() {
                    self.gs = saved;
                }
            }
            b"cm" => self.gs.ctm = mul(op.nums::<6>().ok_or_else(unsupported)?, self.gs.ctm),
            b"BT" => (self.tm, self.tlm, self.shows) = (I, I, 0),
            b"Tm" => {
                self.tm = op.nums::<6>().ok_or_else(unsupported)?;
                self.tlm = self.tm;
                self.shows = 0;
            }
            b"Td" => {
                let [x, y] = op.nums::<2>().ok_or_else(unsupported)?;
                self.td(x, y);
            }
            b"TD" => {
                let [x, y] = op.nums::<2>().ok_or_else(unsupported)?;
                self.lead = -y;
                self.td(x, y);
            }
            b"TL" => self.lead = op.num(0).ok_or_else(unsupported)?,
            b"T*" => self.td(0., -self.lead),
            b"Tj" | b"TJ" => self.shows += 1,
            b"'" | b"\"" => return Err(unsupported()),
            b"w" => self.gs.width = op.num(0).ok_or_else(unsupported)?,
            b"d" => {
                self.gs.fancy[0] = !matches!(op.operands.first(), Some(Object::Array(a)) if a.is_empty());
            }
            b"J" => self.gs.fancy[1] = op.num(0) != Some(0.),
            b"Tf" => {
                self.gs.font = Some((
                    op.name(0).ok_or_else(unsupported)?.to_vec(),
                    op.num(1).ok_or_else(unsupported)?,
                ))
            }
            b"Tc" => self.gs.tc = op.num(0).ok_or_else(unsupported)?,
            b"Tw" => self.gs.tw = op.num(0).ok_or_else(unsupported)?,
            b"Ts" => self.gs.rise = op.num(0).ok_or_else(unsupported)?,
            b"gs" => self.gs.ext.push(op.name(0).ok_or_else(unsupported)?.to_vec()),
            b"Tz" => self.gs.tz = op.num(0).ok_or_else(unsupported)?,
            b"Tr" => self.gs.render = op.num(0).ok_or_else(unsupported)? as i64,
            b"g" | b"rg" | b"k" => (self.gs.fill, self.gs.fill_space) = (vec![op.clone()], None),
            b"G" | b"RG" | b"K" => (self.gs.stroke, self.gs.stroke_space) = (vec![op.clone()], None),
            b"cs" => {
                // Choosing a colour space also resets the colour.
                (self.gs.fill, self.gs.fill_space) = (vec![op.clone()], Some(op.clone()))
            }
            b"CS" => self.gs.stroke_space = Some(op.clone()),
            b"sc" | b"scn" => self.gs.fill = self.gs.fill_space.iter().cloned().chain([op.clone()]).collect(),
            b"SC" | b"SCN" => {
                self.gs.stroke = self.gs
                    .stroke_space
                    .iter()
                    .cloned()
                    .chain([op.clone()])
                    .collect()
            }
            _ => {}
        }
        Ok(())
    }
}

/// One show operator of a page with the state it draws in.
#[derive(Clone)]
pub struct Show {
    pub index: usize,
    /// Text space to page space at the point where the show starts; `None` after text that could not be read.
    pub at: Option<M>,
    pub font: Option<(Vec<u8>, f64)>,
    /// Character spacing, word spacing and horizontal scale (1 is normal).
    pub spacing: (f64, f64, f64),
    pub rise: f64,
    pub render: i64,
    /// The operators that set its fill colour.
    pub fill: Vec<Op>,
    pub ext: Vec<Vec<u8>>,
    pub parts: Option<crate::partial::Parts>,
}

/// A thin horizontal bar drawn on its own, such as the one in a fraction or over a root.
pub struct Rule {
    /// The operators of its path, the last of which paints it.
    pub ops: std::ops::Range<usize>,
    /// Where it runs from and to, its middle height and its thickness, in page space.
    pub x: [f64; 2],
    pub y: f64,
    pub thick: f64,
    /// Drawn as a line rather than a filled box, and the operators that set its colour.
    pub line: bool,
    pub paint: Vec<Op>,
    pub ext: Vec<Vec<u8>>,
}
/// A complete isolated stroke in the shape emitted by the character and row editors.
pub(crate) fn styled_bar(ops: &[Op], path: &std::ops::Range<usize>) -> Option<std::ops::Range<usize>> {
    let from = path.start.checked_sub(3)?;
    if ops.get(path.start)?.op.as_slice() != b"m" || !ops.get(path.end.checked_sub(1)?)?.is("S")
        || !ops.get(path.end)?.is("Q") || !ops[from].is("d") || !ops[from + 1].is("J") || !ops[from + 2].is("w") {
        return None;
    }
    let q = (from.saturating_sub(3)..from).rev().find(|i| ops[*i].is("q"))?;
    if !ops[q + 1..from].iter().all(|op| matches!(op.op.as_slice(), b"G" | b"RG" | b"K" | b"CS" | b"SC" | b"SCN")) {
        return None;
    }
    Some(q..path.end + 1)
}

/// The bar that the painting operator at `index` draws, if that is all it draws.
fn rule(ops: &[Op], index: usize, gs: &Gs) -> Option<Rule> {
    let line = ops[index].is("S");
    let from = index.checked_sub(if line { 2 } else { 1 })?;
    let path = |op: &Op| matches!(op.op.as_slice(), b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re" | b"W" | b"W*");
    if from > 0 && path(&ops[from - 1]) {
        return None;
    }
    let (a, b, thick) = if line {
        if !ops[from].is("m") || !ops[from + 1].is("l") || gs.fancy != [false; 2] {
            return None;
        }
        (ops[from].nums::<2>()?, ops[from + 1].nums::<2>()?, gs.width)
    } else {
        let [x, y, w, h] = ops[from].is("re").then(|| ops[from].nums::<4>())??;
        ([x, y + h / 2.], [x + w, y + h / 2.], h.abs())
    };
    let m = gs.ctm;
    let upright = m[1].abs() < 1e-6 && m[2].abs() < 1e-6 && m[0] > 0. && m[3] > 0.;
    // A line is as thick as the scale across it makes it.
    let thick = thick * m[3];
    let x = [a[0].min(b[0]), a[0].max(b[0])].map(|x| x * m[0] + m[4]);
    (upright && (a[1] - b[1]).abs() < 1e-3 && thick > 0. && thick <= 1.5 && x[1] - x[0] > thick).then(|| Rule {
        ops: from..index + 1,
        x,
        y: a[1] * m[3] + m[5],
        thick,
        line,
        paint: if line { gs.stroke.clone() } else { gs.fill.clone() },
        ext: gs.ext.clone(),
    })
}

/// Where the filled shape painted at `index` stands, if it is as small as the bullet of a list.
fn small_shape(ops: &[Op], index: usize, m: M) -> Option<[f64; 2]> {
    let (mut low, mut high) = ([f64::MAX; 2], [f64::MIN; 2]);
    for op in ops[..index].iter().rev().take(16) {
        let n = match op.op.as_slice() {
            b"m" | b"l" => op.nums::<2>()?.to_vec(),
            b"c" => op.nums::<6>()?.to_vec(),
            b"h" => continue,
            _ => break,
        };
        for p in n.chunks(2) {
            let at = [p[0] * m[0] + p[1] * m[2] + m[4], p[0] * m[1] + p[1] * m[3] + m[5]];
            for i in 0..2 {
                (low[i], high[i]) = (low[i].min(at[i]), high[i].max(at[i]));
            }
        }
    }
    (0..2).all(|i| (1.5..12.).contains(&(high[i] - low[i]))).then_some(low)
}

/// Every show operator, every thin bar and the place of every picture or small shape of the page, read in one pass.
pub fn scan(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<(Pieces, Vec<Op>, Vec<Show>, Vec<Rule>, Vec<[f64; 2]>), ErrorBody> {
    scan_with(document, page, control, false)
}

/// Faces of bullets and pictograms, whose codes often have no text.
const SYMBOL_FONTS: [&str; 4] = ["Symbol", "ZapfDingbats", "Wingdings", "Webdings"];

/// `scan`, where with `opaque` a show in a TeX math or symbol font may hold codes that have no text (see `Parts::read_in`).
// shortcut: CMEX (extensible and large signs, stacked pieces) stays unreadable, as do other fonts; upgrade when a corpus shows them moving with a word.
pub fn scan_with(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
    opaque: bool,
) -> Result<(Pieces, Vec<Op>, Vec<Show>, Vec<Rule>, Vec<[f64; 2]>), ErrorBody> {
    let pieces = crate::text_edit::pieces(document, page, control)?;
    let ops = pieces.parse().ops;
    let mut fonts = std::collections::HashMap::new();
    let (mut walk, mut pen, mut shows, mut rules, mut pictures) = (Walk::new(), Some(0.), vec![], vec![], vec![]);
    for (index, op) in ops.iter().enumerate() {
        if matches!(op.op.as_slice(), b"BT" | b"Tm" | b"Td" | b"TD" | b"T*") {
            pen = Some(0.);
        }
        if op.is("Tj") || op.is("TJ") {
            if let Some(control) = control {
                control.check()?;
            }
            let spacing = (walk.gs.tc, walk.gs.tw, walk.gs.tz / 100.);
            let parts = walk.gs.font.as_ref().and_then(|(name, size)| {
                fonts
                    .entry(name.clone())
                    .or_insert_with(|| {
                        let name = std::str::from_utf8(name).ok()?;
                        let font = crate::fallback::font_dict(document, page, name).ok()?;
                        Some(pdfcraft_fonts::pdf::Metrics::from_dict(document, &font))
                    })
                    .as_ref()
                    .and_then(|m| {
                        let base = m.base_font.split_once('+').map_or(m.base_font.as_str(), |b| b.1);
                        // A symbol face (list bullets and arrows) is read the same way: a code without text is kept as drawn.
                        let math = opaque
                            && (crate::text_edit::MATH_FONTS.iter().any(|f| *f != "CMEX" && base.starts_with(f))
                                || SYMBOL_FONTS.iter().any(|f| base.starts_with(f)));
                        crate::partial::Parts::read_in(m, *size, spacing, op, true, math).ok()
                    })
            });
            let at = pen.map(|x| mul([1., 0., 0., 1., x, walk.gs.rise], mul(walk.tm, walk.gs.ctm)));
            pen = pen.and_then(|x| parts.as_ref().map(|p| x + p.total_advance()));
            shows.push(Show {
                index,
                at,
                font: walk.gs.font.clone(),
                spacing,
                rise: walk.gs.rise,
                render: walk.gs.render,
                fill: walk.gs.fill.clone(),
                ext: walk.gs.ext.clone(),
                parts,
            });
        }
        if matches!(op.op.as_slice(), b"S" | b"f" | b"F" | b"f*") {
            rules.extend(rule(&ops, index, &walk.gs));
            pictures.extend((!op.is("S")).then(|| small_shape(&ops, index, walk.gs.ctm)).flatten());
        }
        if op.is("Do") || op.is("sh") {
            pictures.push([walk.gs.ctm[4], walk.gs.ctm[5]]);
        }
        walk.step(op)?;
    }
    Ok((pieces, ops, shows, rules, pictures))
}

fn locate_core(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
    allow_earlier_shows: bool,
    index: usize,
    own_start: bool,
) -> Result<Site, ErrorBody> {
    let pieces = crate::text_edit::pieces(document, page, control)?;
    let read = crate::text_edit::parsed(document, page, control)?;
    let ops = &read.ops;
    if !ops.get(index).is_some_and(|op| op.is("Tj") || op.is("TJ")) {
        return Err(unsupported());
    }
    let mut walk = Walk::new();
    for op in &ops[..index] {
        walk.step(op)?;
    }
    let Walk { gs, tm, shows, .. } = walk;
    let x = tm[4] * gs.ctm[0] + tm[5] * gs.ctm[2] + gs.ctm[4];
    let y = tm[4] * gs.ctm[1] + tm[5] * gs.ctm[3] + gs.ctm[5];
    let [bx, by] = line.baseline();
    if (shows == 0 || allow_earlier_shows)
        && (((x - bx).abs() > 0.05 && own_start) || (y - by).abs() > 0.05)
    {
        return Err(unsupported());
    }
    let mut slant = Ok(());
    for op in &ops[index + 1..] {
        let word = String::from_utf8_lossy(&op.op).into_owned();
        if matches!(word.as_str(), "Tm" | "BT" | "ET") {
            break;
        }
        if matches!(word.as_str(), "Tj" | "TJ" | "'" | "\"" | "Td" | "TD" | "T*") {
            slant = Err(format!(
                "Italic here would have to slant the text matrix, and the text after this run is positioned relative to it (the next {word} carries on from where this run ends). Slanting it would take the rest of the line with it. Editing the paragraph and setting the whole line in italic does work."
            ));
            break;
        }
    }
    let mut site = Site {
        pieces,
        read,
        index,
        tm,
        gs,
        slant,
    };
    if shows != 0 && !allow_earlier_shows {
        // Prove this is one complete run; reuse the source reader's measured text advance.
        crate::partial::Parts::new(document, page, line, &site, false)?;
        let (x, y) = Matrix(site.gs.ctm)
            .invert()
            .ok_or_else(unsupported)?
            .apply(bx, by);
        if !x.is_finite() || !y.is_finite() {
            return Err(unsupported());
        }
        site.tm[4] = x;
        site.tm[5] = y;
    }
    Ok(site)
}

fn upper(op: &Op) -> Op {
    Op {
        op: op.op.to_ascii_uppercase(),
        ..op.clone()
    }
}

/// The operators to put either side of text so it is drawn bold, leaning or in a colour, and
/// the operators that restore the page state after it.
pub fn wrap(
    site: &Site,
    size: f64,
    bold: bool,
    italic: bool,
    color: Option<[f64; 3]>,
) -> (Vec<Op>, Vec<Op>) {
    let (mut before, mut after) = (vec![], vec![]);
    let old = |space: &Option<Op>, ops: &[Op]| -> Vec<Op> {
        if ops.is_empty() {
            vec![]
        } else {
            space.iter().chain(ops).cloned().collect()
        }
    };
    let mut fill = old(&site.gs.fill_space, &site.gs.fill);
    if let Some([r, g, b]) = color {
        before.push(Op::new("rg", vec![num(r), num(g), num(b)]));
        after.extend(if fill.is_empty() {
            vec![Op::new("g", vec![num(0.)])]
        } else {
            fill.clone()
        });
        fill = vec![before[0].clone()];
        if site.bold() && !bold {
            before.push(upper(&before[0]));
            let stroke = old(&site.gs.stroke_space, &site.gs.stroke);
            after.extend(if stroke.is_empty() {
                vec![Op::new("G", vec![num(0.)])]
            } else {
                stroke
            });
        }
    }
    if bold {
        let scale = (size
            * (site.tm[0] * site.tm[3] - site.tm[1] * site.tm[2])
                .abs()
                .sqrt())
        .max(size * 1e-3);
        let width = (scale * BOLD_STROKE).max(0.05);
        before.push(Op::new("Tr", vec![num(2.)]));
        before.push(Op::new("w", vec![num((width * 1e4).round() / 1e4)]));
        before.extend(if fill.is_empty() {
            vec![Op::new("G", vec![num(0.)])]
        } else {
            fill.iter().map(upper).collect()
        });
        after.push(Op::new("Tr", vec![num(site.gs.render as f64)]));
        after.push(Op::new("w", vec![num(site.gs.width)]));
        let stroke = old(&site.gs.stroke_space, &site.gs.stroke);
        after.extend(if stroke.is_empty() {
            vec![Op::new("G", vec![num(0.)])]
        } else {
            stroke
        });
    }
    if italic {
        let t = site.tm;
        before.push(Op::new(
            "Tm",
            [
                t[0],
                t[1],
                SHEAR * t[0] + t[2],
                SHEAR * t[1] + t[3],
                t[4],
                t[5],
            ]
            .map(num)
            .to_vec(),
        ));
    }
    (before, after)
}

/// Stage the styling: wrap the line's show operator and give the page new content streams.
pub fn apply(
    document: &mut Document,
    page: &Page,
    site: &Site,
    line: &TextLine,
    bold: bool,
    italic: bool,
    color: Option<[f64; 3]>,
) -> Result<(), ErrorBody> {
    let (before, after) = wrap(site, line.size, bold, italic, color);
    let op = site.op();
    let mut edits = vec![(op.span.start..op.span.start, bytes_of(&before))];
    if !after.is_empty() {
        edits.push((op.span.end..op.span.end, bytes_of(&after)));
    }
    stage(document, page, site, edits)
}

pub fn bytes_of(ops: &[Op]) -> Vec<u8> {
    let mut bytes = vec![b' '];
    bytes.extend(serialize_ops(ops));
    bytes.push(b' ');
    bytes
}

/// A position written whole: rounding it to four places would nudge a carried line by up to 0.00005 pt,
/// enough to change anti-aliased pixels the edit has no business changing.
fn exact(v: f64) -> pdfcraft_cos::Object {
    if v.fract() == 0. && v.abs() < 1e15 { pdfcraft_cos::Object::Int(v as i64) } else { pdfcraft_cos::Object::Real(v) }
}

/// Replace the show operator's span with these operators.
pub fn replace(
    document: &mut Document,
    page: &Page,
    site: &Site,
    ops: &[Op],
) -> Result<(), ErrorBody> {
    let op = site.op();
    stage(document, page, site, vec![(op.span.clone(), bytes_of(ops))])
}

/// Distances in page space by show operator index.
pub type Shifts = std::collections::BTreeMap<usize, f64>;

/// The edits to text positions that start each show in `wants` that far right of where the source
/// has it, when the shows in `gains` become that much wider, and keep every other separately
/// placed show where it is. A show that simply continues from the one before it moves with it.
/// `None` when a position cannot be written without moving something else.
fn carry(
    ops: &[Op],
    gains: &Shifts,
    wants: &Shifts,
) -> Option<Vec<(std::ops::Range<usize>, Vec<u8>)>> {
    let (mut ctm, mut saved, mut scale) = (1., Vec::new(), 1.);
    // The leading (`TL`, `TD`), and the `T*` that placed the current line, which a `Td` can stand in for.
    let (mut lead, mut star): (Option<f64>, Option<usize>) = (None, None);
    // How far the line matrix and the current point are from where the source has them.
    let (mut line, mut point) = (0., 0.);
    // The operator that placed the current point, until a show uses it.
    let mut placed: Option<usize> = None;
    let mut fresh = false;
    let mut edits = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        match op.op.as_slice() {
            b"q" => saved.push((ctm, lead)),
            b"Q" => (ctm, lead) = saved.pop()?,
            b"TL" => lead = Some(op.num(0)?),
            b"cm" => ctm *= op.num(0)?,
            b"BT" => (line, point, scale, placed, fresh, star) = (0., 0., 1., None, true, None),
            b"Tm" => (line, point, scale, placed, fresh, star) = (0., 0., op.num(0)?, Some(i), true, None),
            b"Td" | b"TD" => {
                if op.is("TD") {
                    lead = Some(-op.num(1)?);
                }
                (point, placed, fresh, star) = (line, Some(i), true, None);
            }
            b"T*" => (point, placed, fresh, star) = (line, None, true, Some(i)),
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                if matches!(op.op.as_slice(), b"'" | b"\"") {
                    (point, placed, fresh, star) = (line, None, true, None);
                }
                let want = if let Some(want) = wants.get(&i) {
                    *want
                } else if fresh {
                    0.
                } else {
                    point
                };
                if (want - point).abs() > 1e-9 && placed.is_none() && fresh && star.is_some() {
                    // `T*` is `0 -TL Td`: written out, it can carry the shift back.
                    let unit = ctm * scale;
                    if unit == 0. {
                        return None;
                    }
                    let td = Op::new("Td", vec![exact((want - point) / unit), exact(-lead?)]);
                    edits.push((ops[star?].span.clone(), bytes_of(&[td])));
                    line += want - point;
                    point = want;
                } else if (want - point).abs() > 1e-9 {
                    let at = &ops[placed.filter(|_| fresh)?];
                    let (slot, unit) = if at.is("Tm") { (4, ctm) } else { (0, ctm * scale) };
                    if unit == 0. {
                        return None;
                    }
                    let mut moved = at.clone();
                    *moved.operands.get_mut(slot)? = exact(at.num(slot)? + (want - point) / unit);
                    edits.push((at.span.clone(), bytes_of(&[moved])));
                    line += want - point;
                    point = want;
                }
                point += gains.get(&i).unwrap_or(&0.);
                (placed, fresh, star) = (None, false, None);
            }
            _ => {}
        }
    }
    Some(edits)
}

/// Replaces shows of one page whose widths change by `gains`, and moves what `wants` names.
pub fn replace_and_carry(
    document: &mut Document,
    page: &Page,
    site: &Site,
    shows: Vec<(usize, Vec<Op>)>,
    gains: &Shifts,
    wants: &Shifts,
) -> Result<(), ErrorBody> {
    let mut edits = carry(&site.read.ops, gains, wants).ok_or_else(|| {
        refused(
            "text_edit_followers",
            "Text later on this line cannot be moved along with the change, so it would overlap or leave a gap. Nothing was changed.",
        )
    })?;
    for (index, ops) in shows {
        let show = site.read.ops.get(index).ok_or_else(unsupported)?;
        edits.push((show.span.clone(), bytes_of(&ops)));
    }
    edits.sort_by_key(|e| e.0.start);
    if edits.windows(2).any(|w| w[0].0.end > w[1].0.start) {
        return Err(unsupported());
    }
    stage(document, page, site, edits)
}

#[cfg(test)]
mod carry_tests {
    use super::*;

    fn moved(source: &str, edited: usize, members: &[usize], shift: f64) -> Option<String> {
        let ops = pdfcraft_content::parse(source.as_bytes()).ops;
        let shows: Vec<usize> = (0..ops.len())
            .filter(|i| ops[*i].is("Tj") || ops[*i].is("TJ"))
            .collect();
        let wants = members.iter().map(|m| (shows[*m], shift)).collect();
        let gains = [(shows[edited], shift)].into_iter().collect();
        let mut out = source.to_owned();
        let mut edits = carry(&ops, &gains, &wants)?;
        edits.sort_by_key(|e| std::cmp::Reverse(e.0.start));
        for (span, bytes) in edits {
            out.replace_range(span, String::from_utf8(bytes).unwrap().trim());
        }
        Some(out)
    }

    #[test]
    fn the_rest_of_the_line_moves_and_the_next_line_and_columns_stay() {
        // A chain of relative moves: the next line undoes the shift of its line matrix.
        assert_eq!(
            moved("BT 10 0 0 10 50 700 Tm (a) Tj 2 0 Td (b) Tj 3 0 Td (c) Tj -5 -1.2 Td (d) Tj ET", 0, &[1, 2], 5.),
            Some("BT 10 0 0 10 50 700 Tm (a) Tj 2.5 0 Td (b) Tj 3 0 Td (c) Tj -5.5 -1.2 Td (d) Tj ET".into())
        );
        // Absolute positions, a show that continues by itself, and a column that is not a member.
        assert_eq!(
            moved("BT 1 0 0 1 50 700 Tm (a) Tj (b) Tj 1 0 0 1 90 700 Tm (c) Tj 1 0 0 1 300 700 Tm (d) Tj ET", 0, &[1, 2], -4.),
            Some("BT 1 0 0 1 50 700 Tm (a) Tj (b) Tj 1 0 0 1 86 700 Tm (c) Tj 1 0 0 1 300 700 Tm (d) Tj ET".into())
        );
        // The page matrix scales the move.
        assert_eq!(
            moved("q 2 0 0 2 0 0 cm BT (a) Tj 10 0 Td (b) Tj ET Q", 0, &[1], 6.),
            Some("q 2 0 0 2 0 0 cm BT (a) Tj 13 0 Td (b) Tj ET Q".into())
        );
        // T* is written out as a Td that undoes the shift, when the leading is known; else the edit is refused.
        assert_eq!(
            moved("BT 12 TL (a) Tj 20 0 Td (b) Tj T* (c) Tj ET", 0, &[1], 5.),
            Some("BT 12 TL (a) Tj 25 0 Td (b) Tj -5 -12 Td (c) Tj ET".into())
        );
        assert_eq!(moved("BT (a) Tj 20 0 Td (b) Tj T* (c) Tj ET", 0, &[1], 5.), None);
        // A position is written whole, not rounded to four places.
        assert_eq!(
            moved("BT 12 TL (a) Tj 20 0 Td (b) Tj T* (c) Tj ET", 0, &[1], 5.123456),
            Some("BT 12 TL (a) Tj 25.123456 0 Td (b) Tj -5.123456 -12 Td (c) Tj ET".into())
        );
    }
}

/// Replace several show operators of one page in a single staging, each with its own operators.
pub fn replace_all(
    document: &mut Document,
    page: &Page,
    items: &[(Site, Vec<Op>)],
) -> Result<(), ErrorBody> {
    replace_with(document, page, items, vec![])
}

/// A span of the page's content and the bytes that take its place.
pub type Edit = (std::ops::Range<usize>, Vec<u8>);

/// `replace_all` together with further edits of the same content (drawing added or taken away).
pub fn replace_with(
    document: &mut Document,
    page: &Page,
    items: &[(Site, Vec<Op>)],
    extra: Vec<Edit>,
) -> Result<(), ErrorBody> {
    let first = items.first().ok_or_else(unsupported)?;
    let mut edits = items
        .iter()
        .map(|(site, ops)| (site.op().span.clone(), bytes_of(ops)))
        .chain(extra)
        .collect::<Vec<_>>();
    edits.sort_by_key(|e| e.0.start);
    if edits.windows(2).any(|w| w[0].0.end > w[1].0.start) {
        return Err(unsupported());
    }
    stage(document, page, &first.0, edits)
}

/// `replace_all` for the selection-styling callers.
pub fn replace_many(
    document: &mut Document,
    page: &Page,
    jobs: &mut [(Site, Vec<Op>)],
) -> Result<(), ErrorBody> {
    replace_all(document, page, jobs)
}

fn stage(
    document: &mut Document,
    page: &Page,
    site: &Site,
    edits: Vec<(std::ops::Range<usize>, Vec<u8>)>,
) -> Result<(), ErrorBody> {
    let contents = site
        .pieces
        .splice(edits)
        .into_iter()
        .map(|bytes| Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), &bytes)))))
        .collect::<Vec<_>>();
    document
        .update_dict(page.obj, |d| {
            d.set(b"Contents".to_vec(), Object::Array(contents))
        })
        .map_err(|_| {
            refused(
                "text_style_run_unsupported",
                "The page content could not be staged; the text was left unchanged.",
            )
        })
}
