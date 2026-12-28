//! Paragraph edits row by row, for paragraphs the pinned grouper splits or refuses: Word and Acrobat
//! draw one visual row as many touching runs. Rows are read from where the glyphs are drawn. Only the
//! rows from the changed word to the next unchanged line break are written again, and every glyph that
//! was not typed keeps its own code, font, colour and place within its word.
use crate::line_breaks::{SHY, cjk, no_break_space, opportunities, split_key, tie_key};
use std::collections::BTreeSet;
use crate::fallback::{self, refused};
use crate::para_format::{self, Align, Format, ListKind, State};
use crate::sim_style::{self, Show};
use crate::text_edit::Anchor;
use crate::verify::{AllowedChanges, failure};
use crate::transaction::{Mutation, Staged};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Op, num, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};

fn unsupported() -> ErrorBody {
    refused(
        "paragraph_source_unsupported",
        "This paragraph is drawn in a way the editor cannot rewrite; nothing was changed.",
    )
}
fn obstacle(kind: &str, message: &str) -> ErrorBody {
    refused("paragraph_obstacle", message).detail("reason", json!(kind))
}
/// What the space after a paragraph asks of the text below it.
pub(crate) fn room_wanted() -> ErrorBody {
    obstacle("text", "The space after the paragraph needs the text below it to move down.")
}
fn check(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

pub(crate) fn dot_leader(text: &str) -> bool {
    text.chars().filter(|c| !c.is_whitespace()).collect::<String>().contains(".....")
}

/// Whether two fill colours look the same, whichever operators set them and wherever those stand.
fn same_fill(a: &[Op], b: &[Op]) -> bool {
    let rgb = |fill: &[Op]| {
        let [op] = fill else { return fill.is_empty().then_some([0.; 3]) };
        let n = (0..op.operands.len()).map(|i| op.num(i)).collect::<Option<Vec<_>>>()?;
        match (op.op.as_slice(), n.as_slice()) {
            (b"g", [v]) => Some([*v; 3]),
            (b"rg", [r, g, b]) => Some([*r, *g, *b]),
            (b"k", [c, m, y, k]) => Some([c, m, y].map(|v| (1. - v) * (1. - k))),
            _ => None,
        }
    };
    match (rgb(a), rgb(b)) {
        (Some(a), Some(b)) => a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.01),
        (None, None) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.op == b.op && a.operands == b.operands),
        _ => false,
    }
}

pub(crate) fn leader_layout() -> ErrorBody {
    refused("paragraph_dot_leader", "This row has dot leaders that keep its entries aligned. Edit its text one line at a time.")
}

#[derive(Clone, PartialEq)]
struct Style {
    font: Vec<u8>,
    size: f64,
    tc: f64,
    rise: f64,
    h_scale: f64,
    /// Text units to page units, across (with the horizontal scale) and up.
    scale: [f64; 2],
    fill: Vec<Op>,
}
#[derive(Clone)]
struct Glyph {
    show: usize,
    style: usize,
    bytes: Vec<u8>,
    text: String,
    x: [f64; 2],
    y: f64,
    /// Explicit text rise in page units. Geometrically positioned TeX marks have zero rise.
    rise: f64,
    /// Type size on the page.
    size: f64,
    /// The bar of a formula instead of a letter: its number in `Sheet::rules`.
    rule: Option<usize>,
    /// It hangs below the point it is placed at, as large signs of TeX and roots do.
    hung: bool,
}
impl Glyph {
    fn baseline(&self) -> f64 {
        self.y - self.rise
    }
    /// A symbol the font gives no text for (TeX math without a text map): it is drawn again as it stands, with the
    /// unit it is glued to, and is no part of any string.
    fn opaque(&self) -> bool {
        self.rule.is_none() && self.text.is_empty() && !self.bytes.is_empty()
    }
    fn blank(&self) -> bool {
        self.rule.is_none() && !self.opaque() && self.text.trim().is_empty()
    }
    /// The ink a glyph may cover, tight enough that rows of ordinary leading stay apart.
    fn rect(&self) -> [f64; 4] {
        if self.rule.is_some() {
            return [self.x[0], self.y - 0.1, self.x[1], self.y + 0.1];
        }
        if self.hung {
            // A bracket of TeX is at least this tall, most are taller.
            let tall = self.opaque() || self.text.starts_with(|c| "()[]{}|‖".contains(c) || ('⎛'..='⎭').contains(&c));
            return [self.x[0], self.y - self.size * if tall { 1.2 } else { 0.9 }, self.x[1], self.y];
        }
        let tail = |c: char| !c.is_ascii_alphanumeric() || "gjpqyQJ".contains(c);
        if !self.opaque() && !self.text.chars().any(tail) {
            return [self.x[0], self.y - self.size * 0.03, self.x[1], self.y + self.size * 0.7];
        }
        [
            self.x[0],
            self.y - self.size * 0.2,
            self.x[1],
            self.y + self.size * 0.7,
        ]
    }
}
/// The glyphs of a page in drawing order, with the styles they use.
struct Sheet {
    pieces: pdfcraft_content::Pieces,
    ops: Vec<Op>,
    shows: Vec<Show>,
    /// Thin bars; in `Glyph::show` and `fixed` they are numbered after the shows.
    rules: Vec<sim_style::Rule>,
    /// Where pictures and small shapes are placed, the bullets of slides among them.
    pictures: Vec<[f64; 2]>,
    styles: Vec<Style>,
    glyphs: Vec<Glyph>,
    /// The base font of each style, without its subset tag.
    faces: Vec<String>,
    /// Shows that cannot be rewritten: unreadable, tilted, invisible or blended.
    fixed: Vec<bool>,
    /// Which of its operator's glyphs each show holds: cells or columns drawn by one operator are
    /// separate shows of it, so that one can be rewritten while the others stay.
    held: Vec<std::ops::Range<usize>>,
}
fn blended(document: &Document, page: &Page, ext: &[Vec<u8>]) -> bool {
    let states = page
        .dict
        .get(b"Resources")
        .and_then(|r| document.dict(r))
        .and_then(|r| document.dict(r.get(b"ExtGState")?));
    let (mut alpha, mut mode, mut mask) = (false, false, false);
    for name in ext {
        let Some(state) = states.as_ref().and_then(|s| document.dict(s.get(name)?)) else {
            return true;
        };
        let value = |key: &[u8]| state.get(key).map(|v| document.resolve(v));
        if let Some(v) = value(b"ca") {
            alpha = v.as_f64() != Some(1.);
        }
        if let Some(v) = value(b"BM") {
            mode = !matches!(v.as_name(), Some(b"Normal" | b"Compatible"));
        }
        if let Some(v) = value(b"SMask") {
            mask = v.as_name() != Some(b"None");
        }
    }
    alpha || mode || mask
}
fn sheet(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<Sheet, ErrorBody> {
    let (pieces, ops, shows, rules, pictures) = sim_style::scan_with(document, page, control, true)?;
    let (mut styles, mut glyphs, mut fixed) = (Vec::<Style>::new(), vec![], vec![]);
    // The further shows of an operator, numbered after all operators: (operator's show, its glyphs).
    let (mut held, mut more) = (vec![0..0; shows.len()], Vec::<(usize, std::ops::Range<usize>)>::new());
    for (n, show) in shows.iter().enumerate() {
        let (Some(at), Some((font, size)), Some(parts)) = (show.at, &show.font, &show.parts) else {
            fixed.push(true);
            continue;
        };
        let upright = at[1].abs() < 1e-6 && at[2].abs() < 1e-6 && at[0] > 0. && at[3] > 0.;
        fixed.push(!upright || show.render != 0 || show.spacing.2 <= 0.);
        if !upright {
            continue;
        }
        let style = Style {
            font: font.clone(),
            size: *size,
            tc: show.spacing.0,
            rise: show.rise,
            h_scale: show.spacing.2,
            scale: [at[0] * show.spacing.2, at[3]],
            fill: show.fill.clone(),
        };
        let index = styles.iter().position(|s| *s == style).unwrap_or_else(|| {
            styles.push(style);
            styles.len() - 1
        });
        let (mut id, mut from, mut end) = (n, 0, f64::MAX);
        for (k, (bytes, text, x0, x1)) in parts.glyphs().into_iter().enumerate() {
            // `x0`/`x1` already hold the horizontal scale.
            let x = [at[4] + x0 * at[0], at[4] + x1 * at[0]];
            if !x.iter().all(|v| v.is_finite()) || glyphs.len() > 200_000 {
                return Err(unsupported());
            }
            // A gap no word space has parts the operator: list markers, cells and columns.
            if !text.trim().is_empty() {
                if x[0] - end >= size * at[3] * SHOW_GAP {
                    if id == n { held[n] = from..k } else { more[id - shows.len()].1 = from..k }
                    (id, from) = (shows.len() + more.len(), k);
                    more.push((n, k..k));
                }
                end = x[1];
            }
            glyphs.push(Glyph {
                show: id,
                style: index,
                bytes,
                text,
                x,
                y: at[5],
                rise: show.rise * at[3],
                size: size * at[3],
                rule: None,
                hung: false,
            });
        }
        let count = parts.glyphs().len();
        if id == n { held[n] = from..count } else { more[id - shows.len()].1 = from..count }
    }
    let mut shows = shows;
    for (n, of) in more {
        shows.push(shows[n].clone());
        fixed.push(fixed[n]);
        held.push(of);
    }
    // Bars share one style, with no font, that nothing is ever typed or drawn in.
    if !rules.is_empty() {
        styles.push(Style {
            font: vec![],
            size: 0.,
            tc: 0.,
            rise: 0.,
            h_scale: 1.,
            scale: [1.; 2],
            fill: vec![],
        });
    }
    for (n, rule) in rules.iter().enumerate() {
        glyphs.push(Glyph {
            show: shows.len() + n,
            style: styles.len() - 1,
            bytes: vec![],
            text: String::new(),
            x: rule.x,
            y: rule.y,
            rise: 0.,
            size: rule.thick,
            rule: Some(n),
            hung: false,
        });
        fixed.push(false);
    }
    let fonts = Fonts::new(document, page);
    let faces: Vec<String> = styles
        .iter()
        .map(|s| {
            let base = std::str::from_utf8(&s.font).ok().and_then(|n| fonts.metrics(n).ok()).map(|m| m.base_font.clone()).unwrap_or_default();
            base.split_once('+').map_or(base.as_str(), |b| b.1).to_owned()
        })
        .collect();
    for g in &mut glyphs {
        let face = &faces[g.style];
        g.hung = face.to_uppercase().contains("CMEX") || face.contains("MathExt") || g.text == "√";
    }
    Ok(Sheet {
        pieces,
        ops,
        shows,
        rules,
        pictures,
        styles,
        glyphs,
        faces,
        fixed,
        held,
    })
}

/// A stretch of one printed row: its glyphs from left to right, blanks included.
#[derive(Clone)]
struct Row {
    glyphs: Vec<usize>,
    x: [f64; 2],
    y: f64,
    size: f64,
}
/// Runs further apart than this many type sizes are columns or cells, not words.
const COLUMN_GAP: f64 = 1.5;
/// A gap this wide (in type sizes) parts two words; the page reader uses the same rule.
const WORD_GAP: f64 = 0.2;
/// A tightly justified row has word gaps below `WORD_GAP`; this is the narrowest taken for one.
const TIGHT_GAP: f64 = 0.12;
/// A gap (in type sizes) inside one operator that parts it into separate shows.
const SHOW_GAP: f64 = 0.8;

/// A strip no text crosses between two columns set closer together than `COLUMN_GAP`.
struct Gutter {
    x: [f64; 2],
    /// The baselines of its first and last row, lowest first.
    y: [f64; 2],
}
impl Gutter {
    fn parts(&self, left: f64, right: f64, y: f64) -> bool {
        let middle = (self.x[0] + self.x[1]) / 2.;
        left < middle && middle < right && y > self.y[0] - 0.5 && y < self.y[1] + 0.5
    }
}
/// The strips neighbouring rows leave open at one place, with text on both sides: between columns, four long
/// stretches on either side, whose rows need not stand at one height; in a table, three rows whose right
/// cells start at one place. `lines` holds the glyphs of each baseline from left to right, top row first.
/// One wide gap is a stretched line, and what stands before a list item's text is its marker.
fn gutters(g: &[Glyph], lines: &[Vec<usize>]) -> Vec<Gutter> {
    // The stretches of text of each row, and its type size.
    let rows = lines
        .iter()
        .map(|line| {
            let mut parts: Vec<[f64; 2]> = vec![];
            for i in line {
                match parts.last_mut() {
                    Some(part) if g[*i].x[0] - part[1] < g[*i].size * 0.8 => part[1] = part[1].max(g[*i].x[1]),
                    _ => parts.push(g[*i].x),
                }
            }
            (parts, line.iter().map(|i| g[*i].size).fold(0., f64::max), g[line[0]].baseline())
        })
        .collect::<Vec<_>>();
    let wide = |p: &[f64; 2], size: f64, ems: f64| p[1] - p[0] > size * ems;
    let mut out: Vec<Gutter> = vec![];
    for (first, (parts, size, y)) in rows.iter().enumerate() {
        for pair in parts.windows(2).filter(|w| wide(&w[0], *size, 2.5)) {
            let (mut x, start) = ([pair[0][1], pair[1][0]], pair[1][0]);
            if out.iter().any(|o| o.parts(x[0], x[1], *y)) {
                continue;
            }
            // Where the strip ends, how many long stretches stand left and right of it, how many cells line up.
            let (mut last, mut sides, mut cells, mut table) = (*y, [0, 0], 0, *y);
            for (parts, _, below) in &rows[first..] {
                if last - below > size * 2.5 {
                    break;
                }
                let open = parts.windows(2).find_map(|w| {
                    let both = [x[0].max(w[0][1]), x[1].min(w[1][0])];
                    (both[1] - both[0] > size * 0.6).then_some((both, w))
                });
                if let Some((both, w)) = open {
                    x = both;
                    if wide(&w[0], *size, 2.5) && (w[1][0] - start).abs() < size * 0.3 {
                        cells += 1;
                        table = *below;
                    }
                } else {
                    // A row may reach a little into the strip, as a heading's first letter does.
                    let mut rest = x;
                    for p in parts {
                        if p[0] < rest[1] && p[1] > rest[0] {
                            rest = if p[0] <= rest[0] { [p[1], rest[1]] } else { [rest[0], p[0]] };
                        }
                    }
                    if rest[1] - rest[0] <= size * 0.6 {
                        break;
                    }
                    x = rest;
                }
                last = *below;
                let long = |right: bool| parts.iter().any(|p| (p[0] >= x[1] - 0.1) == right && wide(p, *size, 6.));
                sides = [sides[0] + i32::from(long(false)), sides[1] + i32::from(long(true))];
            }
            let columns = wide(&pair[0], *size, 6.) && wide(&pair[1], *size, 6.) && sides[0].min(sides[1]) >= 4;
            if columns || cells >= 3 {
                out.push(Gutter { x, y: [if columns { last } else { table }, *y] });
            }
        }
    }
    out
}
/// Whether text that fills `area` would run across the strip between two columns.
pub(crate) fn crosses_gutter(
    document: &Document,
    index: usize,
    area: [f64; 4],
    control: Option<&ExecutionControl>,
) -> Result<bool, ErrorBody> {
    let page = pdfcraft_model::pages(document).into_iter().nth(index).ok_or_else(unsupported)?;
    let sheet = sheet(document, &page, control)?;
    Ok(gutters(&sheet.glyphs, &baselines(&sheet.glyphs)).iter().any(|o| {
        let middle = (o.x[0] + o.x[1]) / 2.;
        area[0] < middle && middle < area[2] && area[1] < o.y[1] && area[3] > o.y[0]
    }))
}

/// The visible glyphs of each baseline from left to right, top row first.
fn baselines(g: &[Glyph]) -> Vec<Vec<usize>> {
    let mut order: Vec<usize> = (0..g.len())
        .filter(|i| !g[*i].blank() && g[*i].rule.is_none())
        .collect();
    order.sort_by(|a, b| g[*b].baseline().total_cmp(&g[*a].baseline()));
    let mut lines: Vec<Vec<usize>> = vec![];
    for i in order {
        match lines.last_mut() {
            Some(line) if (g[line[0]].baseline() - g[i].baseline()).abs() < g[i].size.min(g[line[0]].size) * 0.1 => {
                line.push(i);
            }
            _ => lines.push(vec![i]),
        }
    }
    for line in &mut lines {
        line.sort_by(|a, b| g[*a].x[0].total_cmp(&g[*b].x[0]));
    }
    lines
}

fn rows(sheet: &Sheet) -> Vec<Row> {
    let g = &sheet.glyphs;
    let lines = baselines(g);
    let gutters = gutters(g, &lines);
    let parted = |left: f64, right: f64, y: f64| gutters.iter().any(|o| o.parts(left, right, y));
    let mut out: Vec<Row> = vec![];
    for line in lines {
        let start = out.len();
        for i in line {
            let joins = out.get(start..).and_then(|r| r.last()).is_some_and(|row| {
                let size = row.size.max(g[i].size);
                g[i].x[0] - row.x[1] < size * COLUMN_GAP
                    && !parted(row.x[1], g[i].x[0], g[i].baseline())
                    && (row.size.min(g[i].size) > size * 0.85
                        || g[i].rise != 0.
                        || row.glyphs.iter().any(|j| g[*j].rise != 0.))
            });
            if joins && let Some(row) = out.last_mut() {
                row.glyphs.push(i);
                row.x[1] = row.x[1].max(g[i].x[1]);
                row.size = row.size.max(g[i].size);
            } else {
                out.push(Row {
                    glyphs: vec![i],
                    x: g[i].x,
                    y: g[i].baseline(),
                    size: g[i].size,
                });
            }
        }
    }
    formulas(sheet, &mut out);
    // Superscripts, accents, large operators and footnote marks belong to the row they sit on.
    // Large signs first: the limits of a sum belong to the row its sign is in.
    for signs in [true, false] {
        let mut s = 0;
        while s < out.len() {
            let small = &out[s];
            let hangs = small.glyphs.iter().all(|i| g[*i].hung);
            if signs && !hangs {
                s += 1;
                continue;
            }
            let middle = (small.x[0] + small.x[1]) / 2.;
            let owner = (0..out.len())
                .filter(|m| {
                    let row = &out[*m];
                    let off = small.y - row.y;
                    if *m == s {
                        return false;
                    }
                    if hangs {
                        // A formula may begin with such a sign, and its limits stand between it and the row.
                        return small.x[1] > row.x[0] - row.size * (COLUMN_GAP + 1.)
                            && small.x[0] < row.x[1] + row.size * COLUMN_GAP
                            && row.size >= small.size * 0.8
                            && off > -row.size * 0.2
                            && off < row.size * 1.6
                            && row.glyphs.iter().any(|i| !g[*i].hung);
                    }
                    let few = small.glyphs.len() <= 4 && row.glyphs.len() >= small.glyphs.len() * 4;
                    // Over or under a sum sign, or over an arrow.
                    let stacked = small.size < row.size * 0.85
                        && row.glyphs.iter().any(|i| {
                            let sign = &g[*i];
                            let arrow = sign.text.chars().any(|c| ('\u{2190}'..='\u{21ff}').contains(&c));
                            let sum = sign.hung || ["∑", "∏", "∫"].contains(&sign.text.as_str());
                            let reach = if sum { 1.3 } else { 0.85 };
                            // An integral sets its limits beside the sign, not over it.
                            let side = if sign.hung || sign.text.starts_with('∫') { 0.8 } else { 0.3 };
                            (sum || arrow)
                                && middle > sign.x[0] - row.size * 0.3
                                && middle < sign.x[1] + row.size * side
                                && off.abs() < row.size * reach
                        });
                    // Accents, signs and limits of any count or size that start within the row and stand lower than
                    // half a type size apart share its line: two lines of text are never so close.
                    let beside = off.abs() < row.size * 0.45 && small.size <= row.size * 1.3;
                    small.x[0] > row.x[0] - row.size * 0.1
                        && (stacked || small.x[0] < row.x[1] + row.size * 0.3)
                        && (stacked || beside || (small.size < row.size * 0.85 || few) && off.abs() < row.size * 0.6)
                })
                .min_by(|a, b| {
                    let far = |m: &usize| (small.y - out[*m].y).abs();
                    far(a).total_cmp(&far(b))
                });
            let Some(m) = owner else {
                s += 1;
                continue;
            };
            let small = out.remove(s);
            let row = &mut out[if s < m { m - 1 } else { m }];
            row.glyphs.extend(small.glyphs);
            row.glyphs
                .sort_by(|a, b| g[*a].x[0].total_cmp(&g[*b].x[0]));
            row.x = [row.x[0].min(small.x[0]), row.x[1].max(small.x[1])];
        }
    }
    // A row such a mark had parted is whole again; parts of one baseline still follow each other.
    let mut whole: Vec<Row> = vec![];
    for row in out {
        match whole.last_mut() {
            Some(last)
                if (last.y - row.y).abs() < row.size * 0.1
                    && last.size.min(row.size) > last.size.max(row.size) * 0.85
                    && row.x[0] > last.x[0]
                    && row.x[0] - last.x[1] < row.size * COLUMN_GAP
                    && !parted(last.x[1], row.x[0], row.y) =>
            {
                last.glyphs.extend(row.glyphs);
                last.x[1] = last.x[1].max(row.x[1]);
            }
            _ => whole.push(row),
        }
    }
    // A row of symbols alone has no word to be a paragraph of; they stay obstacles.
    whole.retain(|row| row.glyphs.iter().any(|i| !g[*i].opaque()));
    whole
}

/// Gives the bars of fractions and roots, and the parts above and below a fraction's bar, to the row
/// they are printed in, so a formula stays in one piece. Underlines, strike-throughs and table rules
/// are left out: they belong to words that may part.
fn formulas(sheet: &Sheet, rows: &mut Vec<Row>) {
    let g = &sheet.glyphs;
    for (r, bar) in g.iter().enumerate().filter(|b| b.1.rule.is_some()) {
        let over = |i: usize| {
            let wide = g[i].x[1] - g[i].x[0];
            g[i].x[1].min(bar.x[1]) - g[i].x[0].max(bar.x[0]) > wide * 0.3
        };
        // Letters the bar runs through, or right above it as over an underline.
        let near = |i: usize, low: f64, high: f64| {
            let off = (bar.y - g[i].y) / g[i].size;
            over(i) && off > low && off < high
        };
        let all = || rows.iter().flat_map(|row| row.glyphs.iter().copied());
        if all().any(|i| !g[i].hung && near(i, 0.05, 0.42)) {
            continue;
        }
        // Between the two parts of a fraction, at the height of a minus sign of its row.
        let parts = |m: usize, size: f64| {
            rows.iter()
                .enumerate()
                .filter(|(n, _)| *n != m)
                .flat_map(|(_, row)| row.glyphs.iter().copied())
                .filter(|i| {
                    let off = (g[*i].y - bar.y) / size;
                    g[*i].x[0] > bar.x[0] - 0.6
                        && g[*i].x[1] < bar.x[1] + 0.6
                        && g[*i].size < size * 1.05
                        && off > -1.2
                        && off < 0.75
                })
                .collect::<Vec<_>>()
        };
        // Small letters in between are not part of their row yet, so a piece of it may end well before.
        let away = |row: &Row| (bar.x[0] - row.x[1]).max(row.x[0] - bar.x[1]).max(0.) / row.size;
        let fraction = rows
            .iter()
            .enumerate()
            .filter(|(m, row)| {
                let off = (bar.y - row.y) / row.size;
                let parts = parts(*m, row.size);
                away(row) < 2.2
                    && off > 0.15
                    && off < 0.35
                    && parts.iter().any(|i| g[*i].y > bar.y)
                    && parts.iter().any(|i| g[*i].y < bar.y)
            })
            .max_by(|a, b| {
                a.1.size.total_cmp(&b.1.size).then(away(b.1).total_cmp(&away(a.1)))
            })
            .map(|(m, row)| (m, parts(m, row.size)));
        // Over letters it spans exactly: the bar of a root starts where the root sign ends.
        let root = all().any(|i| {
            g[i].hung && (g[i].x[1] - bar.x[0]).abs() < 1. && (g[i].y - bar.y).abs() < g[i].size
        });
        let taken = fraction.or_else(|| {
            let m = rows.iter().position(|row| {
                let off = (bar.y - row.y) / row.size;
                let mut under = row.glyphs.iter().filter(|i| over(**i)).peekable();
                let ends = |pick: fn(f64, f64) -> f64, side: usize, from: f64| {
                    row.glyphs.iter().filter(|i| over(**i)).map(|i| g[*i].x[side]).fold(from, pick)
                };
                under.peek().is_some()
                    && off > 0.42
                    && off < if root { 1.6 } else { 0.95 }
                    && (ends(f64::min, 0, f64::MAX) - bar.x[0]).abs() < row.size * 0.35
                    && (ends(f64::max, 1, f64::MIN) - bar.x[1]).abs() < row.size * 0.35
            });
            let below_words = all().any(|i| near(i, -0.35, 0.05));
            m.filter(|_| root || !below_words).map(|m| (m, vec![]))
        });
        let Some((m, parts)) = taken else {
            continue;
        };
        for row in rows.iter_mut() {
            row.glyphs.retain(|i| !parts.contains(i));
        }
        let row = &mut rows[m];
        row.glyphs.extend(parts);
        row.glyphs.push(r);
        row.glyphs.sort_by(|a, b| g[*a].x[0].total_cmp(&g[*b].x[0]));
        rows.retain(|row| !row.glyphs.is_empty());
        for row in rows.iter_mut() {
            row.x = row.glyphs.iter().fold([f64::MAX, f64::MIN], |x, i| {
                [x[0].min(g[*i].x[0]), x[1].max(g[*i].x[1])]
            });
        }
    }
}

/// A word as drawn, or the part of a hyphenated word on one row.
#[derive(Clone)]
struct Unit {
    glyphs: Vec<Glyph>,
    /// The word began on the row before, which ends with its hyphen.
    glued: bool,
    /// That hyphen is the word's own ("credit-default") and stays when the parts meet on one row.
    compound: bool,
    /// Which source unit this is; `None` for a typed word.
    source: Option<usize>,
    /// The source unit it is or takes the place of, whose underline and link it keeps.
    place: Option<usize>,
    /// How much wider than a word space the gap in front of it is, as after a formula or a tab.
    ahead: f64,
    /// The part of the gap behind it that TeX leaves for the slant of its last letter (`slant`).
    lean: f64,
}
impl Unit {
    fn start(&self) -> f64 {
        self.glyphs.iter().map(|g| g.x[0]).fold(f64::MAX, f64::min)
    }
    fn width(&self) -> f64 {
        self.glyphs.iter().map(|g| g.x[1]).fold(f64::MIN, f64::max) - self.start()
    }
    fn text(&self) -> String {
        self.glyphs.iter().map(|g| g.text.as_str()).collect()
    }
    /// Holds a fraction or a root, which reaches above and below its row.
    fn tall(&self) -> bool {
        self.glyphs.iter().any(|g| g.rule.is_some())
    }
    fn extends_row(&self) -> bool {
        self.tall() || self.glyphs.iter().any(|g| g.rise != 0.)
    }
    /// The unit without the hyphen that split its word.
    fn joined(mut self) -> Self {
        if self.text().ends_with(HYPHENS) {
            self.glyphs.pop();
        }
        self
    }
}
/// The words as the reader sees them, each with the units that draw it.
fn words_of(units: &[Unit]) -> Vec<(String, std::ops::Range<usize>)> {
    let mut out: Vec<(String, std::ops::Range<usize>)> = vec![];
    for (i, unit) in units.iter().enumerate() {
        match out.last_mut() {
            Some((word, range)) if unit.glued => {
                if !unit.compound {
                    word.pop();
                }
                word.push_str(&unit.text());
                range.end = i + 1;
            }
            _ => out.push((unit.text(), i..i + 1)),
        }
    }
    out
}
/// How many characters of its word unit `i` holds: not the hyphen that split it.
fn part_len(units: &[Unit], i: usize) -> usize {
    let split = units.get(i + 1).is_some_and(|u| u.glued && !u.compound);
    units[i].text().chars().count() - usize::from(split)
}
/// A row's first word in `Memo::breaks`: the word, and above this bit how many of its characters stand before the row.
const INSIDE: usize = 1 << 20;
/// At most this many remembered splits and ties are kept for a paragraph.
const MAX_HINTS: usize = 128;
/// One source row of the paragraph: which units it holds and where it sits.
struct Line {
    units: std::ops::Range<usize>,
    x: [f64; 2],
    y: f64,
}
/// A line under or through whole words, which goes where they go.
struct Stroke {
    /// Its bars, drawn end to end; the first one's colour and weight serve them all.
    bars: Vec<usize>,
    units: std::ops::Range<usize>,
    /// How far it starts before and ends after the words, and lies below their baseline.
    out: [f64; 2],
    drop: f64,
    /// A native underline whose endpoints are inside words. Those boundary words must stay intact.
    partial: [bool; 2],
}
mod link;
pub(crate) use link::{Link, Part, Row as LinkRow, describe, digest_of, join, record, resolve};

pub struct Paragraph {
    page: usize,
    sheet: Sheet,
    lines: Vec<Line>,
    units: Vec<Unit>,
    /// Right edge of the text column.
    right: f64,
    /// A row on its own that is centred or set against the right edge keeps its centre or right edge
    /// (`at`) and may take the room `span`; every other paragraph is anchored at its left.
    anchor: Anchor,
    span: [f64; 2],
    size: f64,
    leading: f64,
    /// The normal gap between words.
    gap: f64,
    justified: bool,
    /// Justified, and its last row is no end of a paragraph: that row stays as wide as the others.
    open: bool,
    strokes: Vec<Stroke>,
    /// The end of a line whose beginning is not part of this text.
    tail: bool,
    /// Digests of the places where words were split and of the words tied by no-break spaces (`line_breaks`).
    hints: BTreeSet<String>,
    /// The block writer can rewrite it too, so it may also be widened or broken into lines.
    pub block: bool,
    /// A heading or a displayed equation stands right above or below it, which the block writer would join.
    pub parted: bool,
    /// What the last edit of these rows left on the page: the column it was set in, and the first wording's breaks.
    memo: Option<Memo>,
    /// The bullet or number in front of the first row, which is no part of the text.
    marker: Vec<Unit>,
    /// The first row has a bullet drawn as a picture or shape, which no text edit can move.
    marker_object: bool,
    /// The item's marker is turned text, which stays where it is.
    marker_turned: bool,
    /// Set when an earlier edit made it smaller or closer to fit: its type size and row distance as parts of the
    /// original ones, and the original word space.
    fit: Option<[f64; 3]>,
}
/// How a paragraph is set to need less height, counted from its original setting however often it was edited.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Fit {
    pub size: f64,
    /// Every row is filled as far as the word spaces allow, and the rows stand closer, down to `CLOSEST`.
    pub tight: bool,
}
/// The smallest row distance and the type sizes tried, as parts of the original.
const CLOSEST: f64 = 0.97;
pub(crate) const SMALLER: [f64; 2] = [0.975, 0.95];

/// Page entry that keeps the column of an edited paragraph, so the next edit starts from the same width
/// instead of from its longest row, which shrinks whenever a row's last word moves down.
pub(crate) const MEMORY: &[u8] = b"DFVFlowColumns";
const MEMORY_MAX: usize = 32;
#[derive(Clone)]
struct Memo {
    /// Where the rows stood when it was written: left, baseline and right end of each.
    rows: Vec<[f64; 3]>,
    right: f64,
    justified: bool,
    /// Digest of the first wording's words and the word each of its rows began with.
    first: String,
    breaks: Option<Vec<usize>>,
    /// The paragraph format its rows were set with (alignment, indents, spacing), once one was applied.
    fmt: Option<State>,
    /// `Paragraph::hints`, which the rewritten rows no longer show.
    hints: Vec<String>,
    /// These rows are one page's part of a paragraph that goes on across pages.
    link: Option<Link>,
    /// `Paragraph::fit`.
    fit: Option<[f64; 3]>,
}
impl Memo {
    fn json(&self) -> Value {
        let mut v = json!({"s": self.rows, "r": self.right, "j": self.justified, "o": self.first, "b": self.breaks});
        if let Some(f) = &self.fmt { v["f"] = f.json(); }
        if !self.hints.is_empty() { v["h"] = json!(self.hints); }
        if let Some(l) = &self.link { v["l"] = l.json(); }
        if let Some(f) = &self.fit { v["z"] = json!(f); }
        v
    }
    fn parse(v: &Value) -> Option<Self> {
        let rows = v["s"].as_array()?.iter().map(|r| Some([r[0].as_f64()?, r[1].as_f64()?, r[2].as_f64()?])).collect::<Option<Vec<_>>>()?;
        let breaks = match &v["b"] {
            Value::Null => None,
            b => Some(b.as_array()?.iter().map(|n| n.as_u64().map(|n| n as usize)).collect::<Option<Vec<_>>>()?),
        };
        Some(Self { rows, right: v["r"].as_f64()?, justified: v["j"].as_bool().unwrap_or(false), first: v["o"].as_str()?.to_owned(), breaks, fmt: State::parse(&v["f"]),
            hints: v["h"].as_array().into_iter().flatten().filter_map(|h| h.as_str().filter(|h| h.len() == 16)).take(MAX_HINTS).map(str::to_owned).collect(),
            link: Link::parse(&v["l"]),
            fit: <[f64; 3]>::try_from(v["z"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect::<Vec<_>>()).ok()
                .filter(|f| (0.9..=1.).contains(&f[0]) && (0.9..=1.).contains(&f[1]) && f[2] > 0. && f[2] < 1000.) })
    }
    /// Whether its rows begin where these do; a line edited on its own ends elsewhere.
    fn begins(&self, rows: &[[f64; 3]]) -> bool {
        self.rows.len() == rows.len() && self.rows.iter().zip(rows).all(|(a, b)| (a[0] - b[0]).abs() < 0.5 && (a[1] - b[1]).abs() < 0.5)
    }
    /// Whether it describes rows standing where these do.
    fn matches(&self, rows: &[[f64; 3]]) -> bool {
        self.rows.len() == rows.len()
            && self.rows.iter().zip(rows).all(|(a, b)| a.iter().zip(b).all(|(p, q)| (p - q).abs() < 0.5))
    }
}
/// The entries of a page, newest last.
fn memos(document: &Document, page: &Page) -> Vec<Memo> {
    let Some(Object::String(s)) = page.dict.get(MEMORY).map(|v| (*document.resolve(v)).clone()) else {
        return vec![];
    };
    if s.bytes.len() > (256 << 10) {
        return vec![];
    }
    let crop = page.crop(document);
    serde_json::from_slice::<Vec<Value>>(&s.bytes)
        .map(|v| v.iter().skip(v.len().saturating_sub(MEMORY_MAX)).filter_map(Memo::parse)
            .filter(|m| m.right >= crop[0] && m.right <= crop[2] && m.rows.len() <= 256 && m.first.len() == 64)
            .collect())
        .unwrap_or_default()
}
fn write_memos(document: &mut Document, page: &Page, all: &[Memo]) -> Result<(), ErrorBody> {
    // The oldest go first, but an entry that knows an original size goes last: without it the paragraph would shrink again.
    let mut skip = all.len().saturating_sub(MEMORY_MAX);
    let mut kept = all.iter().filter(|m| {
        let gone = skip > 0 && m.fit.is_none();
        skip -= usize::from(gone);
        !gone
    }).map(Memo::json).collect::<Vec<_>>();
    let kept = kept.split_off(kept.len().saturating_sub(MEMORY_MAX));
    let bytes = serde_json::to_vec(&kept).map_err(|_| unsupported())?;
    document.update_dict(page.obj, |d| {
        if !kept.is_empty() { d.set(MEMORY.to_vec(), crate::partial::string(bytes)); }
        else { d.remove(MEMORY); }
    }).map_err(|_| unsupported())
}

/// Paragraph layout records follow rows moved within the column. A partly moved record no longer describes a whole paragraph.
pub(crate) fn shift_memos(document: &mut Document, page: &Page, column: [f64; 2], band: &crate::below::Band, zone: f64, height: f64) -> Result<(), ErrorBody> {
    let mut records = memos(document, page);
    let mut changed = false;
    let tolerance = (band.size * 0.25).max(1.0);
    records.retain_mut(|m| {
        let count = m.rows.iter().filter(|r| r[0] >= column[0] - tolerance && r[2] <= column[1] + tolerance && r[1] < band.bottom && r[1] > zone).count();
        if count == 0 { return true; }
        changed = true;
        if count != m.rows.len() { return false; }
        for row in &mut m.rows { row[1] -= height; }
        true
    });
    if changed { write_memos(document, page, &records)?; }
    Ok(())
}

/// Layout records of a paragraph moved as a whole follow it; a partly moved one is dropped.
pub(crate) fn move_memos(document: &mut Document, page: &Page, moved: &[[f64; 4]], by: [f64; 2]) -> Result<(), ErrorBody> {
    let mut records = memos(document, page);
    let mut changed = false;
    records.retain_mut(|m| {
        let count = m.rows.iter().filter(|r| moved.iter().any(|a| r[0] >= a[0] - 1. && r[2] <= a[2] + 1. && r[1] > a[1] && r[1] < a[3])).count();
        if count == 0 { return true; }
        changed = true;
        if count != m.rows.len() { return false; }
        for row in &mut m.rows { *row = [row[0] + by[0], row[1] + by[1], row[2] + by[0]]; }
        m.right += by[0];
        true
    });
    if changed { write_memos(document, page, &records)?; }
    Ok(())
}

fn words_digest<'a>(words: impl Iterator<Item = &'a str>) -> String {
    crate::verify::digest(words.collect::<Vec<_>>().join(" ").as_bytes())
}

/// A character that is a bullet by itself.
fn sign(g: &Glyph) -> bool {
    let mut text = g.text.chars();
    text.next().is_some_and(|c| "•◦‣▪▫●○◾◽▶►▻➢➤✓✔■□◆".contains(c)) && text.next().is_none()
}
/// The glyphs of a bullet or symbol that stands alone left of the text `left` of `row`, on its baseline: one the row
/// did not take in (it is set in its own size) or one the font gives no text for. It is kept as it is drawn and moves with its item.
/// shortcut: one or two glyphs on the row's own baseline, in shows that hold nothing else; a raised or turned marker
/// keeps today's refusal, upgrade when a corpus shows markers set off the baseline.
fn apart_marker(sheet: &Sheet, row: &Row, left: f64, size: f64) -> Vec<usize> {
    let near = (0..sheet.glyphs.len())
        .filter(|i| {
            let g = &sheet.glyphs[*i];
            g.rule.is_none()
                && !g.blank()
                && g.x[1] <= left - 0.5
                && g.x[0] > left - size * 3.
                && (g.baseline() - row.y).abs() < size * 0.8
        })
        .collect::<Vec<_>>();
    let marks = |i: &usize| {
        let g = &sheet.glyphs[*i];
        (g.opaque() || sign(g)) && (g.baseline() - row.y).abs() < size * 0.02 && !sheet.fixed[g.show] && g.rise == 0.
    };
    let alone = near.iter().all(|i| {
        sheet.glyphs.iter().enumerate().filter(|(_, o)| o.show == sheet.glyphs[*i].show).all(|(k, _)| near.contains(&k))
    });
    if (1..=2).contains(&near.len()) && near.iter().all(marks) && alone { near } else { vec![] }
}
/// The room TeX leaves behind a slanted letter of a formula, in type sizes (the italic correction of the font's metrics);
/// behind V and Y it is as wide as a narrow word space.
/// shortcut: Computer Modern and Latin Modern only, the corrections from a tenth of the type size on; upgrade with the values of
/// another math italic whose formulas come apart.
fn slant(face: &str, text: &str, alone: bool) -> f64 {
    if ["CMMI", "LMMathItalic"].iter().any(|m| face.starts_with(m)) {
        return match text {
            "V" | "Y" => 0.222,
            "F" | "P" | "T" | "W" | "Γ" | "Ψ" => 0.139,
            "M" | "N" | "U" | "f" => 0.109,
            _ => 0.,
        };
    }
    // Beamer sets the variables of its formulas in the text italic: a letter on its own is one.
    match text {
        _ if !alone || !["CMSSI", "LMSans"].iter().any(|m| face.starts_with(m)) || face.starts_with("LMSans") && !face.ends_with("Oblique") => 0.,
        "f" => 0.217,
        "V" | "W" | "Y" => 0.165,
        "C" | "E" | "F" | "G" | "I" | "K" | "T" | "X" | "Z" => 0.127,
        "g" | "r" | "v" | "w" | "y" => 0.108,
        _ => 0.,
    }
}
fn split(sheet: &Sheet, row: &Row) -> Vec<Unit> {
    let mut blanks: Vec<f64> = sheet
        .glyphs
        .iter()
        .filter(|g| g.blank() && (g.y - row.y).abs() < row.size * 0.1)
        .map(|g| (g.x[0] + g.x[1]) / 2.)
        .collect();
    blanks.sort_by(f64::total_cmp);
    // A "word" of more than 25 letters holding two or more thinner gaps is several words set tight.
    let word_gap = {
        let (mut letters, mut thin, mut end, mut tight) = (0, 0, f64::MIN, false);
        for g in row.glyphs.iter().map(|i| &sheet.glyphs[*i]) {
            let gap = g.x[0] - end;
            if gap > row.size * WORD_GAP || blanks.iter().any(|b| *b > end && *b < g.x[0]) {
                (letters, thin) = (0, 0);
            } else if gap > row.size * TIGHT_GAP {
                thin += 1;
            }
            letters += g.text.chars().count();
            tight |= letters > 25 && thin >= 2;
            end = end.max(g.x[1]);
        }
        row.size * if tight { TIGHT_GAP } else { WORD_GAP }
    };
    let mut units: Vec<Unit> = vec![];
    let mut end = f64::MIN;
    for i in &row.glyphs {
        let g = &sheet.glyphs[*i];
        let spaced = blanks.iter().any(|b| *b > end - row.size * 0.05 && *b < g.x[0] + row.size * 0.05);
        // No word begins with closing punctuation: a thin space before it belongs to a formula.
        let closing = g.text.starts_with([',', '.', ';', ':', ')', ']']);
        let mut apart = g.x[0] - end > if closing { row.size * WORD_GAP } else { word_gap } || spaced;
        if let Some(unit) = units.last_mut().filter(|_| apart && !spaced)
            && let Some(last) = unit.glyphs.last().filter(|l| l.rule.is_none())
        {
            let lean = slant(&sheet.faces[last.style], &last.text, unit.glyphs.len() == 1) * last.size;
            let gap = g.x[0] - end;
            if lean > 0. && (gap - lean).abs() < last.size * 0.03 {
                apart = false;
            } else if gap - lean > word_gap {
                unit.lean = lean;
            }
        }
        match units.last_mut() {
            Some(unit) if !apart => unit.glyphs.push(g.clone()),
            _ => units.push(Unit {
                glyphs: vec![g.clone()],
                glued: false,
                compound: false,
                source: None,
                place: None,
                ahead: 0.,
                lean: 0.,
            }),
        }
        end = end.max(g.x[1]);
    }
    glue_opaque(units, row.size)
}
/// An opaque symbol stands apart from the letters around it by a math space at most (a thick space stretched
/// to its limit, 0.56 type sizes). A unit of nothing else goes with the unit before it, or at the start of a row
/// with the one after it, which must be near enough that a list bullet is not taken for part of its text; one
/// with no such neighbour is left out of the units, so its show stays where it is and the raster check sees it.
// shortcut: the reaches (0.6 and 0.3 type sizes) are fixed; a symbol set further from its neighbour is no part of any word, upgrade when a corpus shows symbols glued over wider gaps.
fn glue_opaque(units: Vec<Unit>, size: f64) -> Vec<Unit> {
    let (reach, start) = (size * 0.6, size * 0.3);
    let only = |u: &Unit| u.glyphs.iter().all(Glyph::opaque);
    let end = |u: &Unit| u.start() + u.width();
    let mut out: Vec<Unit> = vec![];
    let mut head: Vec<Unit> = vec![];
    for unit in units {
        if !only(&unit) {
            let mut unit = unit;
            // The symbols before the first word, as far as each follows the next at a math space.
            while let Some(symbol) = head.pop() {
                if unit.start() - end(&symbol) > start {
                    break;
                }
                unit.glyphs.splice(0..0, symbol.glyphs);
            }
            head.clear();
            out.push(unit);
        } else if let Some(last) = out.last_mut() {
            if unit.start() - end(last) <= reach {
                last.glyphs.extend(unit.glyphs);
            }
        } else {
            head.push(unit);
        }
    }
    out
}

/// The right edge of a column from where its rows end, and whether it is set justified: then most
/// rows end together, and one that sticks out does not widen the column.
fn edge(ends: &[f64]) -> (f64, bool) {
    let shared = |at: f64| ends.iter().filter(|e| (at - **e).abs() <= 1.).count();
    let common = ends
        .iter()
        .copied()
        .max_by(|a, b| shared(*a).cmp(&shared(*b)).then(a.total_cmp(b)))
        .unwrap_or(0.);
    if ends.len() > 2 && shared(common) * 10 >= (ends.len() - 1) * 6 {
        (common, true)
    } else {
        (ends.iter().copied().fold(f64::MIN, f64::max), false)
    }
}
/// `edge` of a column's rows `[start, end]`. Rows that end together but start apart are set right, not justified:
/// justified rows share their left edge too (a first-row indent aside).
fn measure(rows: &[[f64; 2]]) -> (f64, bool) {
    let ends = rows.iter().map(|x| x[1]).collect::<Vec<_>>();
    match edge(&ends) {
        (_, true) if !edge(&rows.iter().map(|x| -x[0]).collect::<Vec<_>>()).1 => (ends.iter().copied().fold(f64::MIN, f64::max), false),
        found => found,
    }
}
pub(crate) const HYPHENS: [char; 3] = ['-', '\u{2010}', '\u{ad}'];
pub(crate) fn bare(word: &str) -> String {
    word.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase()
}
/// Whether a row's last word `head`, which ends with a hyphen, and the next row's first word are one
/// word split for the line break, rather than a compound with a hyphen of its own. The rest of the
/// page decides; without evidence, two parts that are words themselves make a compound.
pub(crate) fn splits(words: &std::collections::HashSet<String>, head: &str, tail: &str) -> bool {
    let Some(start) = head.strip_suffix(HYPHENS) else {
        return false;
    };
    if head.ends_with('\u{ad}') {
        return true;
    }
    let (a, b) = (bare(start), bare(tail));
    if a.is_empty()
        || !tail.starts_with(char::is_lowercase)
        || !start.ends_with(char::is_alphabetic)
        || start.contains(HYPHENS)
    {
        return false;
    }
    words.contains(&format!("{a}{b}"))
        || !words.contains(&format!("{a}-{b}")) && !(words.contains(&a) && words.contains(&b))
}
/// Whether a row ends inside a compound, after the hyphen of its own: the next row goes on without a
/// space. A hyphen that stands for a part named later ("pre- and post-war") is followed by one.
pub(crate) fn compound(head: &str, tail: &str) -> bool {
    const LINKS: [&str; 16] = [
        "and", "or", "nor", "to", "und", "oder", "bis", "et", "ou", "y", "o", "e", "ve", "veya", "ile", "ya",
    ];
    head.ends_with(cjk) && tail.starts_with(cjk)
        || head.strip_suffix(['-', '\u{2010}']).is_some_and(|start| start.ends_with(char::is_alphanumeric))
            && tail.starts_with(char::is_alphanumeric)
            && !LINKS.contains(&bare(tail).as_str())
}
/// The text of rows that end in hyphens, as the words are meant: a split word without its hyphen, a
/// compound with it. `page` is every line of the page, which tells the two apart.
pub(crate) fn join_rows<'a>(rows: impl Iterator<Item = &'a str>, page: &[pdfcraft_edit::text::TextLine]) -> String {
    let words = whole_words(page.iter().map(|l| l.text.split_whitespace().map(str::to_string).collect()));
    let mut out = String::new();
    for row in rows.map(str::trim).filter(|r| !r.is_empty()) {
        let head = out.split_whitespace().next_back().unwrap_or_default();
        let tail = row.split_whitespace().next().unwrap_or_default();
        if splits(&words, head, tail) {
            out.pop();
        } else if !out.is_empty() && !compound(head, tail) {
            out.push(' ');
        }
        out.push_str(row);
    }
    out
}

/// The reader's line that is the printed row at `y` between `x` (its furthest-reaching piece).
fn own_line(lines: &[pdfcraft_edit::text::TextLine], y: f64, size: f64, x: [f64; 2]) -> Option<&pdfcraft_edit::text::TextLine> {
    lines
        .iter()
        .filter(|l| (l.baseline()[1] - y).abs() < size * 0.1 && l.rect[0] < x[1] && l.rect[2] > x[0])
        .max_by(|a, b| a.rect[2].total_cmp(&b.rect[2]))
}

/// The words of a page. The halves of a word parted at the end of a row are none.
fn vocabulary(sheet: &Sheet, rows: &[Row]) -> std::collections::HashSet<String> {
    whole_words(rows.iter().map(|r| split(sheet, r).iter().map(|u| u.text().to_string()).collect()))
}

pub(crate) fn whole_words(rows: impl Iterator<Item = Vec<String>>) -> std::collections::HashSet<String> {
    let mut words = std::collections::HashSet::new();
    let mut parted = false;
    for mut row in rows {
        // The number in the margin of a row comes before the rest of the word.
        let Some(first) = row.iter().position(|w| w.contains(char::is_alphabetic)) else { continue };
        let first = if parted { first + 1 } else { 0 };
        parted = row.pop_if(|w| w.ends_with(HYPHENS)).is_some();
        words.extend(row.iter().skip(first).map(|w| bare(w)));
    }
    words
}

/// The paragraph printed at a displayed point, when its rows follow one column.
pub fn find(
    document: &Document,
    index: usize,
    x: f64,
    y: f64,
    control: Option<&ExecutionControl>,
) -> Result<Paragraph, ErrorBody> {
    let page = pdfcraft_model::pages(document)
        .into_iter()
        .nth(index)
        .ok_or_else(unsupported)?;
    crate::text_edit::preflight(document, &page, control)?;
    let mut sheet = sheet(document, &page, control)?;
    let rows = rows(&sheet);
    let bounds = |r: &Row| {
        let mut bounds = [r.x[0], r.y - r.size * 0.25, r.x[1], r.y + r.size * 0.9];
        for g in r.glyphs.iter().map(|i| &sheet.glyphs[*i]).filter(|g| g.rise != 0.) {
            let rect = g.rect();
            bounds[1] = bounds[1].min(rect[1]);
            bounds[3] = bounds[3].max(rect[3]);
        }
        bounds
    };
    let [x, y, _, _] = crate::overlay::user_box(&page, document, [x, y, x, y])?;
    let clicked = rows.iter().enumerate().filter_map(|(i, r)| {
        let [left, bottom, right, top] = bounds(r);
        (x >= left && x <= right && y >= bottom && y <= top)
            .then_some((i, ((bottom + top) / 2. - y).abs()))
    }).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i).ok_or_else(unsupported)?;
    let has_leader = |row: &Row| {
        dot_leader(&row.glyphs.iter().map(|i| sheet.glyphs[*i].text.as_str()).collect::<String>())
    };
    if has_leader(&rows[clicked]) {
        return Err(leader_layout());
    }
    // Rows of the same size straight above and below, one leading apart.
    let next = |from: usize, down: bool| {
        let r = &rows[from];
        let mut near = rows
            .iter()
            .enumerate()
            .filter(|(i, n)| {
                let step = if down { r.y - n.y } else { n.y - r.y };
                *i != from
                    && step > r.size * 0.8
                    && step < r.size * 2.5
                    && n.x[0] < r.x[1]
                    && n.x[1] > r.x[0]
            })
            .collect::<Vec<_>>();
        near.sort_by(|a, b| (a.1.y - r.y).abs().total_cmp(&(b.1.y - r.y).abs()));
        let (i, n) = *near.first()?;
        // Two pieces on that row: columns or cells, not a continuation.
        let alone = near.get(1).is_none_or(|(_, o)| (o.y - n.y).abs() > r.size * 0.1);
        // A maths font may be set up to a twentieth larger than the text around it.
        (alone && (n.size - r.size).abs() < r.size * 0.06).then_some((i, (n.y - r.y).abs()))
    };
    let mut leading = [next(clicked, false), next(clicked, true)]
        .into_iter()
        .flatten()
        .map(|n| n.1)
        .fold(f64::MAX, f64::min);
    if leading == f64::MAX {
        leading = rows[clicked].size * 1.2;
    }
    let ended = |r: &Row| {
        let last = r.glyphs.iter().rev().map(|g| &sheet.glyphs[*g]).find(|g| !g.blank() && g.rule.is_none());
        last.is_none_or(|g| g.text.ends_with(['.', '!', '?', ':', ';']))
    };
    // A full row of a justified text that ends in the middle of a sentence goes on below, although a formula in the next
    // row, or a program that rounds its row places, sets that a little further down.
    let runs_on = |upper: &Row, lower: &Row| {
        (upper.x[0] - lower.x[0]).abs() < upper.size * 0.3 && !ended(upper)
            && rows.iter().filter(|o| (o.x[1] - upper.x[1]).abs() <= 1. && (o.y - upper.y).abs() < upper.size * 8. && (o.x[0] - upper.x[0]).abs() < upper.size * 3.).count() > 2
    };
    let mut column = vec![clicked];
    for down in [false, true] {
        let mut at = clicked;
        while let Some((i, step)) = next(at, down) {
            check(control)?;
            // TeX sets a row with a fraction or a root a little further from its neighbours.
            let tall = |i: usize| rows[i].glyphs.iter().any(|g| sheet.glyphs[*g].rule.is_some());
            let (upper, lower) = if down { (at, i) } else { (i, at) };
            let spread = if tall(at) || tall(i) || tall(clicked) { rows[i].size * 0.9 }
                else if step > leading && runs_on(&rows[upper], &rows[lower]) { rows[i].size * 0.3 }
                else { 0.8 };
            if (step - leading).abs() > spread || column.len() > 400 {
                break;
            }
            if tall(clicked) {
                leading = leading.min(step);
            }
            if down {
                column.push(i);
            } else {
                column.insert(0, i);
            }
            at = i;
        }
    }
    let c = column
        .iter()
        .position(|i| *i == clicked)
        .ok_or_else(unsupported)?;
    let (mut right, mut justified) = measure(&column.iter().map(|i| rows[*i].x).collect::<Vec<_>>());
    // A line on its own may grow as far as the line editor lets it.
    let reach = |row: &Row| -> Result<f64, ErrorBody> {
        let lines = crate::text_edit::source_lines(document, index)?;
        let own = own_line(&lines, row.y, row.size, row.x).ok_or_else(unsupported)?;
        Ok(crate::text_edit::line_limit_in(document, &page, &lines, own))
    };
    if column.len() == 1 {
        right = right.max(reach(&rows[clicked])?);
    }
    let words = column
        .iter()
        .map(|i| split(&sheet, &rows[*i]))
        .collect::<Vec<_>>();
    let row = |i: usize| &rows[column[i]];
    let mut gaps = vec![];
    for units in &words {
        for pair in units.windows(2) {
            gaps.push(pair[1].start() - pair[0].start() - pair[0].width() - pair[0].lean);
        }
    }
    gaps.sort_by(f64::total_cmp);
    let size = row(c).size;
    // A justified column spreads most gaps, so its normal one is among the smaller.
    let han = |u: &Unit| u.text().chars().filter(|c| cjk(*c)).count();
    let gap = gaps
        .get(gaps.len() / if justified { 4 } else { 2 })
        .copied()
        // Chinese and Japanese rows may hold no word space at all.
        .or_else(|| words.iter().flatten().any(|u| han(u) > 0).then_some(size * 0.25))
        // A row of one word shows none: its font's own space, if it has one.
        .or_else(|| (words.len() == 1 && words[0].len() == 1).then(|| {
            let style = words[0][0].glyphs.first().map(|g| &sheet.styles[g.style])?;
            let name = std::str::from_utf8(&style.font).ok()?;
            let fonts = Fonts::new(document, &page);
            Some(plain(&*fonts.metrics(name).ok()?, &fonts.code(name, ' ').ok()?, style))
        }).map(|own| own.filter(|w| *w > 0.).unwrap_or(size * 0.3)))
        .ok_or_else(unsupported)?
        .clamp(size * 0.205, size * 0.6);
    let fonts = Fonts::new(document, &page);
    let stress = |unit: &Unit| {
        unit.glyphs.first().is_some_and(|g| {
            let face = &sheet.faces[g.style];
            let name = std::str::from_utf8(&sheet.styles[g.style].font).ok();
            bold_face(face)
                || ["Italic", "Oblique", "CMTI", "SFTI"].iter().any(|f| face.contains(f))
                || name.and_then(|n| fonts.metrics(n).ok()).is_some_and(|m| m.bold)
        })
    };
    // Where paragraphs begin within the column.
    let own_space = |i: usize| {
        let mut own = words[i].windows(2).map(|p| p[1].start() - p[0].start() - p[0].width() - p[0].lean).collect::<Vec<_>>();
        own.sort_by(f64::total_cmp);
        own.get(own.len() / 2).copied()
    };
    let spread = |v: &[f64]| v.iter().copied().fold(f64::MIN, f64::max) - v.iter().copied().fold(f64::MAX, f64::min);
    // Entries of one length above a longer row are a list, not a justified text: the rows of one share out what is left.
    if justified && let widest = column.iter().map(|i| rows[*i].x[1]).fold(right, f64::max) && widest - right > size * 4. {
        let level = (0..column.len()).filter(|i| (row(*i).x[1] - right).abs() <= 1.).collect::<Vec<_>>();
        if level.len() > 2 && (level.iter().all(|i| ended(row(*i))) || spread(&level.iter().filter_map(|i| own_space(*i)).collect::<Vec<_>>()) < 0.25) {
            (right, justified) = (widest, false);
        }
    }
    let heavy = column.iter().map(|i| weights(document, &page, &sheet, &rows[*i])).collect::<Vec<_>>();
    let (mut starts, mut apart) = (vec![true], vec![false]);
    for i in 1..column.len() {
        let (left, above) = (row(i).x[0], row(i - 1).x[0]);
        // A heading of one or more bold rows, and an equation displayed on a row of its own: set far in, and
        // neither centred nor ranged right with the row beside it, or further away than rows of one text are.
        let heading = heavy[i - 1][1] && !heavy[i][0] || !heavy[i - 1][2] && heavy[i][1];
        let [a, b] = [row(i - 1).x, row(i).x];
        let alike = (a[0] + a[1] - b[0] - b[1]).abs() < size * 2. || (a[1] - b[1]).abs() < size * 0.5;
        let wordless = |i: usize| {
            let texts = words[i].iter().map(Unit::text).collect::<Vec<_>>();
            texts.iter().any(|t| t.contains(['=', '→', '⟶', '≤', '≥', '∼', '−', '>', '<']))
                && !texts.iter().any(|t| t.chars().filter(|c| c.is_alphabetic()).count() > 3)
        };
        let displayed = (left - above).abs() > size * 4.
            && (!alike || row(i - 1).y - row(i).y > size * 1.7 || left > above && wordless(i) && !wordless(i - 1));
        // List entries can have separately painted bullets, and slide labels can be distinguished by colour.
        // A citation, a year or "(A)" can begin a wrapped row too. A bullet never does; a number or a dash
        // begins an entry after a short row, or with a gap behind it where the text above has ended or hangs.
        // Of a run of Chinese or Japanese, one character is enough to carry on.
        let lead = &words[i][0];
        let lead = if lead.text().starts_with(cjk) { lead.glyphs[0].x[1] - lead.glyphs[0].x[0] } else { lead.width() };
        let short = right - row(i - 1).x[1] > gap + lead + 1.;
        let first = words[i][0].text();
        let entry = crate::text_edit::marker_prefix(&format!("{first} body")).is_some_and(|marker| {
            let ended = words[i - 1].last().is_some_and(|last| last.text().ends_with(['.', '!', '?', ':', ';']));
            let spaced = words[i].get(1).is_some_and(|w| w.start() - words[i][0].start() - words[i][0].width() > gap * 1.3);
            marker.2 == "bullet" && !matches!(first.as_str(), "-" | "–" | "—" | "*")
                || short
                || spaced && (ended || left < above - 1.)
        });
        // Slides draw their bullets as small pictures or shapes just left of the row.
        // Or as a character set a little higher than the text, so that it is no part of the row.
        let signs = sheet.glyphs.iter().filter(|g| {
            let mut sign = g.text.chars();
            sign.next().is_some_and(|c| "•◦‣▪▫●○◾◽▶►▻➢➤✓✔■□◆".contains(c)) && sign.next().is_none()
        });
        let pictured = signs.map(|g| [g.x[0], g.y]).chain(sheet.pictures.iter().copied()).any(|p| {
            p[0] < left - 1. && p[0] > left - size * 3. && (p[1] - row(i).y).abs() < size * 0.8
        });
        let arrow = matches!(first.as_str(), "⇒" | "⟹" | "→" | "∴") && (left - above).abs() > 1.;
        let entry = entry || pictured || arrow;
        // Entries far apart: the next word had room on the row above, which double-spaced text would have used.
        let separated_sentence = row(i - 1).y - row(i).y > size * 1.7
            && words[i - 1].last().is_some_and(|last| last.text().ends_with(['.', '!', '?']))
            && words[i].first().is_some_and(|first| first.text().starts_with(char::is_uppercase))
            && reach(row(i - 1)).is_ok_and(|end| end - row(i - 1).x[1] > gap + words[i][0].width() + 1.);
        let labelled = words[i].iter().take(4).position(|word| word.text().ends_with(':'))
            .and_then(|label| words[i].get(label + 1).map(|body| (label, body)))
            .is_some_and(|(label, body)| {
                let fill = |unit: &Unit| &sheet.styles[unit.glyphs[0].style].fill;
                // Text in the colour of the row above that leads to a link is no label.
                let above = words[i - 1].last().is_some_and(|last| same_fill(fill(last), fill(&words[i][0])));
                !above && same_fill(fill(&words[i][0]), fill(&words[i][label])) && !same_fill(fill(&words[i][label]), fill(body))
            });
        // An equation on a row of its own can begin close to where the text does.
        let formula = |units: &[Unit]| {
            let texts = units.iter().map(Unit::text).collect::<Vec<_>>();
            texts.iter().any(|t| t == "=")
                && !texts.iter().any(|t| t.chars().count() > 1 && t.chars().all(char::is_alphabetic))
        };
        let equation = row(i - 1).y - row(i).y > size * 1.7
            && (left - above).abs() > 1.
            && formula(&words[i - 1]) != formula(&words[i]);
        // A solution set in its own colour under the question.
        let ink = |units: &[Unit]| {
            // The bars of fractions are painted by other operators, so only letters tell the colour.
            let mut fills = units.iter().flat_map(|u| &u.glyphs).filter(|g| g.rule.is_none()).map(|g| &sheet.styles[g.style].fill);
            let first = fills.next();
            first.filter(|f| fills.all(|o| same_fill(o, f)))
        };
        let recoloured = matches!((ink(&words[i - 1]), ink(&words[i])), (Some(a), Some(b)) if !same_fill(a, b));
        // The pieces of one large brace stand over each other: its rows are the cases of a formula, not running text.
        let pieces = |i: usize| row(i).glyphs.iter().map(|k| &sheet.glyphs[*k]).filter(|g| g.hung && g.text != "√");
        let braced = pieces(i - 1).any(|a| pieces(i).any(|b| (a.x[0] - b.x[0]).abs() < 0.5));
        // An entry set off by a wide step, whose own next row follows much closer, starts there.
        let step = row(i - 1).y - row(i).y;
        let spaced_entry = step > size * 1.7
            && words[i].first().is_some_and(|first| first.text().starts_with(char::is_uppercase))
            && rows.iter().any(|next| {
                let own = row(i).y - next.y;
                (next.x[0] - left).abs() < size * 3. && own > size * 0.8 && own < step * 0.7
            });
        // A new item behind a finished sentence: it begins with its own bold or italic label ("Step 2:", "Solution.").
        let stressed = words[i].iter().take(7).take_while(|w| stress(w)).count();
        let labelled_item = (1..7).contains(&stressed)
            && words[i].len() > stressed
            && words[i][stressed - 1].text().ends_with([':', '.'])
            && words[i - 1].last().is_some_and(|last| last.text().ends_with(['.', '!', '?']) && !stress(last));
        // A bold case title that is otherwise a formula ("Case III: a = b") is a row of its own.
        let case = words[i - 1].first().is_some_and(|w| stress(w))
            && !words[i].first().is_some_and(|w| stress(w))
            && words[i - 1].iter().take(3).position(|w| w.text().ends_with(':')).is_some_and(|k| {
                let rest = &words[i - 1][k + 1..];
                !rest.is_empty() && rest.iter().all(|w| w.text().chars().filter(|c| c.is_alphabetic()).count() < 3)
                    && rest.iter().any(|w| w.text().contains('='))
            });
        // A date or name set far below and well inside the line above it is a line of a title, not its wrap.
        let title = row(i - 1).y - row(i).y > size * 2.1
            && left - above > size * 2.
            && row(i - 1).x[1] - row(i).x[1] > size * 4.
            && !entry
            && words[i - 1].first().is_some_and(|w| crate::text_edit::marker_prefix(&format!("{} body", w.text())).is_none());
        apart.push(labelled_item || case || title || heading || displayed || entry || separated_sentence || spaced_entry || labelled || equation || recoloured || braced);
        let below = (i + 1 < column.len()).then(|| row(i + 1).x[0]);
        // The second row of a list item hangs under the item's text, not under its bullet, and is no new indent
        // although the next item begins further left again.
        let hanging = words[i - 1].first().is_some_and(|w| crate::text_edit::marker_prefix(&format!("{} body", w.text())).is_some())
            && words[i - 1].iter().skip(1).take(3).any(|u| (u.start() - left).abs() <= 1.);
        // Nor does a paragraph end in the middle of a sentence on a full row at the margin: the indented row
        // below is that row going on (a reference entry, hanging). Nothing stands before such a row and it begins
        // with a word; a bullet, readable or not, begins an item.
        let bare = || !sheet.glyphs.iter().filter(|g| (g.opaque() || !g.blank()) && g.rule.is_none()).map(|g| [g.x[0], g.y])
            .chain(sheet.pictures.iter().copied())
            .chain(sheet.shows.iter().filter(|s| s.parts.is_none()).filter_map(|s| s.at.map(|at| [at[4], at[5]])))
            .any(|p| p[0] < left - 1. && p[0] > left - size * 3. && (p[1] - row(i).y).abs() < size * 0.8);
        let unfinished = !short && right - row(i - 1).x[1] < size && column.iter().all(|j| rows[*j].x[0] > above - 1.)
            && words[i - 1].last().is_some_and(|w| w.text().ends_with(|c: char| c.is_alphabetic() || c == ','))
            && first.starts_with(char::is_alphanumeric) && bare();
        // The room at the side of a fraction or a sign is no indent.
        let goes_on = justified && (row(i - 1).x[1] - right).abs() <= 1. && runs_on(row(i - 1), row(i));
        let indented = !hanging && !unfinished && !goes_on && left > above + 0.6 && below.is_some_and(|b| left > b + 0.6);
        let moved = (left - above).abs() > 1. && !starts[i - 1] && !goes_on;
        starts.push(apart[i] || indented || short || moved);
    }
    let memos = memos(document, &page);
    // A verified edit can leave a short row inside its own paragraph. Recover those exact contiguous
    // rows before applying the normal short-row boundaries, but respect independently detected headings and list entries.
    let remembered = memos.iter().rev().find_map(|m| {
        let len = m.rows.len();
        if len < 1 || len > column.len() { return None; }
        (c.saturating_sub(len - 1)..=c.min(column.len() - len)).find_map(|start| {
            let end = start + len;
            if apart[start + 1..end].iter().any(|a| *a) { return None; }
            let matches = m.rows.iter().zip(start..end).all(|(a, i)| {
                let r = row(i);
                // The record begins behind the marker of the first row.
                let begins = (r.x[0] - a[0]).abs() < 0.5 || i == start && words[i].iter().skip(1).take(3).any(|u| (u.start() - a[0]).abs() < 0.5);
                begins && (r.y - a[1]).abs() < 0.5 && (r.x[1] - a[2]).abs() < 0.5
            });
            matches.then_some((start, end, m.rows[0][0]))
        })
    });
    let (from, to) = remembered.map(|m| (m.0, m.1)).unwrap_or_else(|| (
        (0..=c).rev().find(|i| starts[*i]).unwrap_or(0),
        (c + 1..column.len()).find(|i| starts[*i]).unwrap_or(column.len()),
    ));
    let full = from..to.saturating_sub(1).max(from);
    let ends = full.clone().map(|i| row(i).x[1]).collect::<Vec<_>>();
    let spaces = full.filter_map(own_space).collect::<Vec<_>>();
    if justified && ragged(&ends, &spaces, right, size) {
        justified = false;
        right = ends.iter().copied().fold(right, f64::max);
    }
    // The column says nothing where its entries hang or stand at several depths; the paragraph's own rows do.
    let far = ends.iter().copied().fold(f64::MIN, f64::max);
    let begins = (from + 1..to).map(|i| row(i).x[0]).collect::<Vec<_>>();
    if !justified && ends.len() > 2 && spread(&ends) <= 1. && spread(&begins) <= 1. && spaces.len() > 2 && spread(&spaces) >= 0.1 {
        (right, justified) = (far, true);
    }
    // Its last row is full and stops in a sentence: the text goes on where it was not read, on the next page or in another box.
    let open = justified && (row(to - 1).x[1] - right).abs() <= 1. && !ended(row(to - 1));
    if (from..to).any(|i| has_leader(row(i))) {
        return Err(leader_layout());
    }
    let count = words[from..to].iter().flatten().map(|u| han(u).max(1)).sum::<usize>();
    // Short rows are table cells, labels or headings: text must not run from one into the next. Rows this
    // writer set before are no such guess, and the heading above may end where their column seems to.
    // A title or date of a word or two, centred on the page, is a row of its own all the same.
    let centred = || {
        let (all, line) = (crate::text_edit::source_lines(document, index).ok()?, row(from));
        let own = own_line(&all, line.y, size, line.x)?;
        Some(to - from == 1 && crate::text_edit::lone_anchor(&all, own, line.x, page.crop(document)).0 == Anchor::Centre)
    };
    if count > 4000
        || remembered.is_none() && (count < 3 * (to - from) || right - row(c).x[0] < size * 8.) && centred() != Some(true)
    {
        return Err(unsupported());
    }
    if to - from == 1 && column.len() > 1 {
        right = right.max(reach(row(c)).unwrap_or(right));
    }
    // A bullet or number in front of the first row is not part of the text and never moves: the text
    // begins where the next row does, or after a gap wider than a word space.
    let marker = {
        let first = &words[from];
        let hung = (from + 1 < to).then(|| row(from + 1).x[0]).and_then(|left| {
            (left > row(from).x[0] + 0.6)
                .then(|| first.iter().position(|u| (u.start() - left).abs() <= 1.))
                .flatten()
        });
        let spaced = first.get(1).is_some_and(|second| {
            let text = first[0].text();
            second.start() - first[0].start() - first[0].width() > gap * 1.3
                && (text.chars().count() == 1 && !text.chars().all(char::is_alphanumeric)
                    || crate::text_edit::marker_prefix(&format!("{text} body")).is_some())
        });
        // A paragraph set before says where its text begins; one row of it shows no indent to tell it from.
        let known = remembered.and_then(|m| first.iter().take(4).position(|u| (u.start() - m.2).abs() < 0.5)).filter(|n| *n > 0);
        known.or(hung.filter(|n| *n <= 3)).unwrap_or(usize::from(spaced))
    };
    let vocabulary = vocabulary(&sheet, &rows);
    let mut hints = memos.iter().flat_map(|m| m.hints.iter().cloned()).collect::<BTreeSet<_>>();
    // Some programs use the no-break space for every space; it ties words only where ordinary ones are used too.
    let spaced_plainly = sheet.glyphs.iter().any(|g| g.text == " ");
    let (mut units, mut lines) = (Vec::<Unit>::new(), vec![]);
    for i in from..to {
        let start = units.len();
        let skip = if i == from { marker } else { 0 };
        for (n, mut unit) in words[i].iter().skip(skip).cloned().enumerate() {
            (unit.source, unit.place) = (Some(units.len()), Some(units.len()));
            if n > 0 && !justified && let Some(last) = units.last() {
                let wide = unit.start() - last.start() - last.width() - last.lean;
                unit.ahead = if wide > gap * 2.2 { wide - gap } else { 0. };
            }
            if let Some(last) = units.last().filter(|_| n == 0 && i > from) {
                let (head, rest) = (last.text(), unit.text());
                // A hyphen this writer drew, or once found splitting a word, is no part of it.
                let split = head.strip_suffix(HYPHENS).is_some_and(|a| hints.contains(&split_key(a, &rest)))
                    || splits(&vocabulary, &head, &rest);
                unit.compound = !split && compound(&head, &rest);
                unit.glued = split || unit.compound;
            }
            if let Some(last) = units.last().filter(|_| n > 0 && spaced_plainly) {
                let (a, b) = (last.start() + last.width(), unit.start());
                if sheet.glyphs.iter().any(|g| {
                    g.text.starts_with(no_break_space) && (g.y - row(i).y).abs() < size * 0.1 && g.x[0] < b && g.x[1] > a
                }) {
                    hints.insert(tie_key(&last.text(), &unit.text()));
                }
            }
            units.push(unit);
        }
        let left = units.get(start).map_or(row(i).x[0], Unit::start);
        lines.push(Line {
            units: start..units.len(),
            x: [left, row(i).x[1]],
            y: row(i).y,
        });
    }
    for (word, range) in words_of(&units) {
        let mut before = 0;
        for i in range.start..range.end - 1 {
            before += part_len(&units, i);
            if !units[i + 1].compound && let Some((at, _)) = word.char_indices().nth(before) {
                hints.insert(split_key(&word[..at], &word[at..]));
            }
        }
    }
    // The end of a line whose beginning is read apart (a formula stands between): nothing may wrap under it.
    let tail = lines.len() == 1 && {
        let mut before = sheet.glyphs.iter()
            .filter(|g| !g.blank() && g.rule.is_none() && (g.y - lines[0].y).abs() < size * 0.5 && g.x[1] <= lines[0].x[0] + 0.5)
            .collect::<Vec<_>>();
        before.sort_by(|a, b| b.x[1].total_cmp(&a.x[1]));
        let (mut at, mut text) = (lines[0].x[0], String::new());
        for g in before {
            if at - g.x[1] > size * 2. {
                break;
            }
            at = at.min(g.x[0]);
            text.insert_str(0, &g.text);
        }
        let mark = text.chars().count() == 1 && !text.chars().all(char::is_alphanumeric);
        !text.is_empty() && !mark && crate::text_edit::marker_prefix(&format!("{text} body")).is_none()
    };
    // The column of an earlier edit of these very rows, which their longest row no longer shows.
    let shape = lines.iter().map(|l| [l.x[0], l.y, l.x[1]]).collect::<Vec<_>>();
    let fit = memos.iter().rev().find(|m| m.begins(&shape)).and_then(|m| m.fit);
    let memo = memos.into_iter().rev().find(|m| m.matches(&shape));
    let linked = memo.as_ref().is_some_and(|m| m.link.is_some());
    if let Some(m) = memo.as_ref().filter(|_| lines.len() > 1 || linked) {
        justified = m.justified;
        right = if justified { m.right } else { right.max(m.right) };
    } else if let Some(m) = &memo {
        right = right.max(m.right);
    }
    let strokes = strokes(&sheet, &lines, &units, size);
    own_bars(&sheet, &lines, &mut units, &strokes, size);
    // A bullet or symbol of its own size or without text, set left of the first row.
    let text_left = words[from].first().map_or(row(from).x[0], Unit::start);
    let beside = if marker == 0 { apart_marker(&sheet, row(from), text_left, size) } else { vec![] };
    let mut marker_units = words[from].iter().take(marker).cloned().collect::<Vec<_>>();
    if !beside.is_empty() {
        marker_units.push(Unit {
            glyphs: beside.iter().map(|i| sheet.glyphs[*i].clone()).collect(),
            glued: false,
            compound: false,
            source: None,
            place: None,
            ahead: 0.,
            lean: 0.,
        });
    }
    // A symbol that no unit holds is not moved: its show is unreadable for what follows, as it was before it was read.
    let held = units
        .iter()
        .chain(&marker_units)
        .flat_map(|u| &u.glyphs)
        .filter(|g| g.opaque())
        .map(|g| (g.show, g.x[0].to_bits(), g.y.to_bits()))
        .collect::<std::collections::HashSet<_>>();
    for g in sheet.glyphs.iter().filter(|g| g.opaque() && !held.contains(&(g.show, g.x[0].to_bits(), g.y.to_bits()))) {
        sheet.fixed[g.show] = true;
    }
    // A bullet drawn as a picture or a shape just left of the first row.
    let marker_object = marker == 0 && {
        let left = row(from).x[0];
        let signs = sheet.glyphs.iter().enumerate().filter(|(i, g)| !beside.contains(i) && sign(g)).map(|(_, g)| g);
        signs.map(|g| [g.x[0], g.y]).chain(sheet.pictures.iter().copied()).any(|p| {
            p[0] < left - 1. && p[0] > left - size * 3. && (p[1] - row(from).y).abs() < size * 0.8
        })
    };
    let rects = lines.iter().map(|l| band(l.x, l.y, size)).collect::<Vec<_>>();
    if !crate::text_edit::share_clips(document, &page, &rects, control)? {
        return Err(refused(
            "paragraph_clip",
            "The lines of this paragraph are drawn in separate clipped areas, so only single lines can be edited.",
        ));
    }
    // The item's own turned marker (rotated, mirrored or sheared) stays where it is: wholly left of the text, it
    // collides with no row, and only a format that would have to move it refuses.
    let turned = if !marker_units.is_empty() {
        vec![]
    } else {
        let all = crate::text_edit::source_lines(document, index)?;
        crate::reflow::marker_pairs(&all)
            .into_iter()
            .filter(|(m, n)| {
                let (m, n) = (&all[*m], &all[*n]);
                (n.baseline()[1] - row(from).y).abs() < size * 0.1 && (n.rect[0] - text_left).abs() < size && m.rect[2] <= text_left - 0.5
            })
            .map(|(m, _)| all[m].rect)
            .collect::<Vec<_>>()
    };
    for rect in &rects {
        crate::text_edit::rewritable_with(document, &page, *rect, size, control, &turned)?;
    }
    for unit in &units {
        for g in &unit.glyphs {
            if sheet.fixed[g.show] {
                return Err(unsupported());
            }
        }
    }
    // A row on its own keeps its centre or its right edge when the page shows it set that way.
    let (anchor, span) = match lines.as_slice() {
        [line] if !linked => {
            let all = crate::text_edit::source_lines(document, index)?;
            own_line(&all, line.y, size, line.x)
                .map_or((Anchor::Left, [0.; 2]), |own| {
                    crate::below::cell_anchor(document, &page, &all, own)
                        .unwrap_or_else(|| crate::text_edit::lone_anchor(&all, own, line.x, page.crop(document)))
                })
        }
        rows if !linked && marker_units.is_empty() && !marker_object && right_set(rows, size) => {
            (Anchor::Right, [rows.iter().map(|l| l.x[0]).fold(f64::MAX, f64::min), rows[0].x[1]])
        }
        rows if !linked && !justified && marker_units.is_empty() && !marker_object && centre_set(rows, size) => {
            let left = rows.iter().map(|l| l.x[0]).fold(f64::MAX, f64::min);
            (Anchor::Centre, [left, rows.iter().map(|l| l.x[1]).fold(f64::MIN, f64::max)])
        }
        _ => (Anchor::Left, [0.; 2]),
    };
    if anchor != Anchor::Left {
        right = span[1];
    }
    let tail = tail && !linked;
    Ok(Paragraph {
        page: index,
        sheet,
        lines,
        units,
        right,
        anchor,
        span,
        size,
        leading,
        gap,
        justified,
        open,
        strokes,
        tail,
        hints,
        block: false,
        parted: (from > 0 && apart[from]) || (to < column.len() && apart[to]),
        memo,
        marker: marker_units,
        marker_object,
        marker_turned: !turned.is_empty(),
        fit,
    })
}
/// Whether rows (the last one left out) show a ragged right side: one ends short of the column's edge `right` although their
/// word spaces are all alike, which justified rows cannot do. A justified column around them says nothing about them. Less
/// than an em short proves nothing, and a row that sticks out is no sign either.
fn ragged(ends: &[f64], spaces: &[f64], right: f64, size: f64) -> bool {
    let spread = |v: &[f64]| v.iter().copied().fold(f64::MIN, f64::max) - v.iter().copied().fold(f64::MAX, f64::min);
    ends.len() > 2 && spaces.len() > 2 && ends.iter().any(|e| right - e > size) && spread(spaces) < 0.25
}
/// Whether rows are centred on one line although they begin apart.
fn centre_set(rows: &[Line], size: f64) -> bool {
    let middle = |l: &Line| (l.x[0] + l.x[1]) / 2.;
    rows.len() > 1
        // Rows that begin far apart are centred also where a space or an accent at an end puts one a little off.
        && { let off = if rows.windows(2).all(|w| (w[0].x[0] - w[1].x[0]).abs() > size * 2.) { size * 0.15 } else { 1. };
            rows.iter().all(|l| (middle(l) - middle(&rows[0])).abs() <= off.max(1.)) }
        && rows.windows(2).all(|w| (w[0].x[0] - w[1].x[0]).abs() > size * 0.5)
}
/// Rows that end together and begin apart are set at the right. An indented first row, or a hanging one, of a filled
/// paragraph begins apart too, but the rows below it begin together, and with two rows it is not indented so far.
fn right_set(rows: &[Line], size: f64) -> bool {
    let start = |n: usize| rows[n].x[0];
    rows.len() > 1
        && rows.iter().all(|l| (l.x[1] - rows[0].x[1]).abs() <= 0.3)
        && match rows.len() {
            2 => start(1) - start(0) > size * 1.5 || start(0) - start(1) > size * 4.,
            n => (1..n).all(|i| (start(i) - start(i - 1)).abs() > size * 0.5),
        }
}

/// The bold faces of TeX, which do not say so in words.
pub(crate) fn bold_face(base_font: &str) -> bool {
    let face = base_font.split_once('+').map_or(base_font, |f| f.1);
    face.ends_with("-Medi") || ["CMBX", "CMSSBX", "SFBX", "SFSX"].iter().any(|b| face.starts_with(b))
}
/// Whether the letters of a row are bold: its first one, all of them, its last one.
fn weights(document: &Document, page: &Page, sheet: &Sheet, row: &Row) -> [bool; 3] {
    let fonts = Fonts::new(document, page);
    let bold = row
        .glyphs
        .iter()
        .map(|i| &sheet.glyphs[*i])
        .filter(|g| g.text.chars().any(char::is_alphabetic))
        .map(|g| {
            let name = std::str::from_utf8(&sheet.styles[g.style].font).ok();
            name.and_then(|n| fonts.metrics(n).ok()).is_some_and(|m| m.bold || bold_face(&m.base_font))
        })
        .collect::<Vec<_>>();
    let [first, last] = [bold.first(), bold.last()].map(|b| b.copied().unwrap_or(false));
    [first, !bold.is_empty() && bold.iter().all(|b| *b), last]
}
/// The underlines and strike-throughs of the paragraph. One that begins or ends inside a word is
/// left out, and then stays in the way of an edit.
fn strokes(sheet: &Sheet, lines: &[Line], units: &[Unit], size: f64) -> Vec<Stroke> {
    let used = units.iter().flat_map(|u| &u.glyphs).filter_map(|g| g.rule).collect::<Vec<_>>();
    let mut out: Vec<Stroke> = vec![];
    for line in lines {
        let mut bars = (0..sheet.rules.len())
            .filter(|n| {
                let r = &sheet.rules[*n];
                let drop = (line.y - r.y) / size;
                !used.contains(n) && drop > -0.42 && drop < 0.35 && r.x[0] < line.x[1] && r.x[1] > line.x[0]
            })
            .collect::<Vec<_>>();
        bars.sort_by(|a, b| sheet.rules[*a].x[0].total_cmp(&sheet.rules[*b].x[0]));
        // Word draws one underline in several pieces.
        let mut chains: Vec<(Vec<usize>, [f64; 2])> = vec![];
        for n in bars {
            let r = &sheet.rules[n];
            match chains.last_mut() {
                Some((chain, x))
                    if (sheet.rules[chain[0]].y - r.y).abs() < 0.1
                        && (sheet.rules[chain[0]].thick - r.thick).abs() < 0.1
                        && r.x[0] - x[1] < 0.6 =>
                {
                    chain.push(n);
                    x[1] = x[1].max(r.x[1]);
                }
                _ => chains.push((vec![n], r.x)),
            }
        }
        for (bars, x) in chains {
            let over = |u: &Unit| {
                let (a, b) = (u.start(), u.start() + u.width());
                b.min(x[1]) - a.max(x[0]) > (b - a) * 0.5
            };
            let hit = line.units.clone().filter(|n| over(&units[*n])).collect::<Vec<_>>();
            if let (Some(first), Some(last)) = (hit.first(), hit.last()) {
                let ends = [units[*first].start() - x[0], x[1] - units[*last].start() - units[*last].width()];
                let isolated = bars.len() == 1 && sim_style::styled_bar(&sheet.ops, &sheet.rules[bars[0]].ops).is_some();
                let tolerance = if isolated { 0.1 } else { size * 0.35 };
                if ends.iter().all(|e| e.abs() < tolerance) {
                    out.push(Stroke {
                        units: *first..last + 1, out: ends,
                        drop: line.y - sheet.rules[bars[0]].y, bars,
                        partial: [false; 2],
                    });
                    continue;
                }
            }
            // Character styling can underline a few letters, not necessarily a whole word. The
            // endpoints must coincide with the drawn glyphs, and only an isolated stroke qualifies.
            if bars.len() != 1 || sim_style::styled_bar(&sheet.ops, &sheet.rules[bars[0]].ops).is_none() {
                continue;
            }
            let letters = line.units.clone().flat_map(|i| units[i].glyphs.iter().map(move |g| (i, g)))
                .filter(|(_, g)| g.rule.is_none() && !g.blank() && g.x[0] < x[1] && g.x[1] > x[0])
                .collect::<Vec<_>>();
            let (Some((first, a)), Some((last, b))) = (letters.first(), letters.last()) else { continue };
            if (a.x[0] - x[0]).abs() > 0.1 || (b.x[1] - x[1]).abs() > 0.1 {
                continue;
            }
            let ends = [units[*first].start() - x[0], x[1] - units[*last].start() - units[*last].width()];
            out.push(Stroke {
                units: *first..last + 1, out: ends,
                drop: line.y - sheet.rules[bars[0]].y, bars,
                partial: ends.map(|e| e < -0.1),
            });
        }
    }
    out
}
/// A bar drawn exactly across whole letters inside a word, as `\underline{x}` or an overbar, which `strokes`
/// leaves because it does not span the word: it moves with the letters whose outer edges it meets. A bar
/// that ends anywhere else, or crosses two words, stays what it was, an obstacle.
// shortcut: one word per bar and horizontal bars only; a bar over several words or a hat drawn as a curve stays an obstacle, upgrade when a corpus shows them.
fn own_bars(sheet: &Sheet, lines: &[Line], units: &mut [Unit], strokes: &[Stroke], size: f64) {
    let owned = |units: &[Unit], n: usize| units.iter().flat_map(|u| &u.glyphs).any(|g| g.rule == Some(n));
    let taken = |n: usize| strokes.iter().any(|s| s.bars.contains(&n));
    for (n, bar) in sheet.rules.iter().enumerate() {
        if taken(n) || owned(units, n) || sim_style::styled_bar(&sheet.ops, &bar.ops).is_some() {
            continue;
        }
        let mut near = lines
            .iter()
            .filter(|l| (-0.4..1.1).contains(&((bar.y - l.y) / size)))
            .flat_map(|l| l.units.clone());
        // Exactly one word may match, or the bar's owner is not certain.
        let found = near.find(|k| span(&units[*k], bar, size).is_some());
        if near.any(|k| span(&units[k], bar, size).is_some()) {
            continue;
        }
        let Some(k) = found else { continue };
        let glyph = Glyph {
            show: sheet.shows.len() + n,
            style: sheet.styles.len().saturating_sub(1),
            bytes: vec![],
            text: String::new(),
            x: bar.x,
            y: bar.y,
            rise: 0.,
            size: bar.thick,
            rule: Some(n),
            hung: false,
        };
        let at = units[k].glyphs.partition_point(|g| g.x[0] <= glyph.x[0]);
        units[k].glyphs.insert(at, glyph);
    }
}
/// Whether the bar runs across the letters of the unit from the outer edge of the first to that of the last.
fn span(unit: &Unit, bar: &sim_style::Rule, size: f64) -> Option<()> {
    let over = unit
        .glyphs
        .iter()
        .filter(|g| g.rule.is_none() && !g.blank() && g.x[1].min(bar.x[1]) - g.x[0].max(bar.x[0]) > (g.x[1] - g.x[0]) * 0.5)
        .collect::<Vec<_>>();
    let (a, b) = (over.first()?, over.last()?);
    ((a.x[0] - bar.x[0]).abs() < size * 0.1 && (b.x[1] - bar.x[1]).abs() < size * 0.1).then_some(())
}
fn band(x: [f64; 2], y: f64, size: f64) -> [f64; 4] {
    [x[0], y - size * 0.25, x[1], y + size * 0.8]
}

impl Paragraph {
    pub fn rows(&self) -> usize {
        self.lines.len()
    }
    /// Character state and attached strokes need the source-aware row writer.
    pub(crate) fn styled(&self) -> bool {
        !self.strokes.is_empty() || self.units.iter().flat_map(|u| &u.glyphs).any(|g| {
            let s = &self.sheet.styles[g.style];
            s.rise != 0. || s.tc != 0. || s.h_scale != 1.
        })
    }
    /// Holds a fraction or a root, whose bar only this writer moves.
    pub fn formulas(&self) -> bool {
        self.units.iter().any(Unit::tall)
    }
    /// These rows are one part of a paragraph that goes on across pages.
    pub(crate) fn linked(&self) -> bool {
        self.memo.as_ref().is_some_and(|m| m.link.is_some())
    }
    /// An earlier edit made it smaller or closer to fit.
    pub(crate) fn fitted(&self) -> bool {
        self.fit.is_some()
    }
    /// The end of a line whose beginning is not part of this text.
    pub(crate) fn is_tail(&self) -> bool {
        self.tail
    }
    /// A title: one or two rows larger than most of the page's text, or bold throughout. Its size marks its rank.
    pub(crate) fn heading(&self) -> bool {
        if self.lines.len() > 2 {
            return false;
        }
        let mut sizes = std::collections::BTreeMap::<i64, usize>::new();
        for g in self.sheet.glyphs.iter().filter(|g| g.rule.is_none() && !g.blank()) {
            *sizes.entry((g.size * 10.).round() as i64).or_default() += 1;
        }
        let usual = sizes.into_iter().max_by_key(|s| s.1).map_or(self.size, |s| s.0 as f64 / 10.);
        self.size > usual * 1.05 || self.units.iter().flat_map(|u| &u.glyphs).filter(|g| g.rule.is_none()).all(|g| bold_face(&self.sheet.faces[g.style]))
    }
    /// This writer set these very rows last (its column record still describes them).
    pub fn written(&self) -> bool {
        self.memo.is_some()
    }
    fn words(&self) -> Vec<(String, std::ops::Range<usize>)> {
        words_of(&self.units)
    }
    /// Ends row `row` early: `find` would end the paragraph there, so a test cannot draw it.
    #[cfg(test)]
    pub(crate) fn end_row_early(&mut self, row: usize, by: f64) {
        self.lines[row].x[1] -= by;
    }
    /// The widest word space a justified row may be given: the usual limit, or that of the source's loosest row
    /// that is drawn out to the right edge. A row that ends early tells nothing about spacing.
    pub(crate) fn widest_space(&self) -> f64 {
        let last = self.lines.len().saturating_sub(1);
        self.lines[..last].iter().filter(|l| (l.x[1] - self.right).abs() <= crate::reflow::JUSTIFY_TOL).filter_map(|l| {
            let row = &self.units[l.units.clone()];
            let gaps = row.iter().skip(1).filter(|u| !u.glued).count();
            let wide = row.iter().map(Unit::width).sum::<f64>()
                + row.iter().skip(1).map(|u| u.ahead).sum::<f64>()
                + row.iter().rev().skip(1).map(|u| u.lean).sum::<f64>();
            (gaps > 0).then(|| (self.right - l.x[0] - wide) / gaps as f64 + 0.01)
        }).fold(self.gap * STRETCH, f64::max)
    }
    /// The narrowest mean word space of a full source row, the last one too: TeX sets such rows closer than the paragraph's usual space.
    fn narrowest_space(&self) -> f64 {
        self.lines.iter().filter(|l| (l.x[1] - self.right).abs() <= 1.).filter_map(|l| {
            let row = &self.units[l.units.clone()];
            let gaps = row.iter().skip(1).filter(|u| !u.glued).count();
            let wide = row.iter().map(Unit::width).sum::<f64>()
                + row.iter().skip(1).map(|u| u.ahead).sum::<f64>()
                + row.iter().rev().skip(1).map(|u| u.lean).sum::<f64>();
            // A row of a few words says too little about its spaces.
            (gaps > 2).then(|| (l.x[1] - l.x[0] - wide) / gaps as f64)
        }).fold(f64::INFINITY, f64::min)
    }
    /// Whether a unit holds a word of prose: two letters side by side at its full size, in no math font.
    fn wordy(&self, u: &Unit) -> bool {
        let face = |g: &Glyph| crate::text_edit::MATH_FONTS.iter().any(|m| self.sheet.faces[g.style].starts_with(m));
        let mut run = 0;
        let full = u.glyphs.iter().filter(|g| g.rule.is_none()).map(|g| g.size).fold(0., f64::max) * 0.85;
        u.glyphs.iter().filter(|g| g.rule.is_none() && g.size >= full).any(|g| {
            run = if !face(g) && g.text.chars().all(char::is_alphabetic) && !g.text.is_empty() { run + g.text.chars().count() } else { 0 };
            run > 1
        })
    }
    /// Whether the rows are a displayed formula: math signs and no word of prose.
    fn is_formula(&self) -> bool {
        self.units.iter().any(operator) && !self.units.iter().any(|u| self.wordy(u))
    }
    /// Whether a brace over or under a part of a row, which is no part of the text, would stay behind when that part moves.
    fn leaves_brace(&self, rows: &[Placed]) -> bool {
        let owned = |g: &Glyph| self.units.iter().chain(&self.marker).flat_map(|u| &u.glyphs).any(|o| o.show == g.show && o.x == g.x && o.y == g.y);
        let braces = self.sheet.glyphs.iter().filter(|g| {
            g.hung && self.lines.iter().any(|l| (l.y - self.size * 0.8..l.y + self.size * 1.2).contains(&g.y) && g.x[1] > l.x[0] && g.x[0] < l.x[1])
        });
        let braces = braces.filter(|g| !owned(g)).collect::<Vec<_>>();
        !braces.is_empty() && self.lines.iter().any(|l| l.units.clone().any(|i| {
            let old = &self.units[i];
            let x = [old.start(), old.start() + old.width()];
            braces.iter().any(|g| (l.y - self.size * 0.8..l.y + self.size * 1.2).contains(&g.y) && g.x[1] > x[0] && g.x[0] < x[1])
                && rows.iter().flat_map(|r| r.units.iter().map(move |u| (r.y, u))).any(|(y, (u, at))| u.source == Some(i) && ((at - x[0]).abs() > 0.3 || (y - l.y).abs() > 0.3))
        }))
    }
    /// The width justified rows are set to.
    pub(crate) fn justified_width(&self) -> Option<f64> {
        self.justified.then(|| self.right - self.left())
    }
    /// Where each row begins: its word, and how far inside it (`INSIDE`).
    fn breaks(&self) -> Option<Vec<usize>> {
        let words = self.words();
        self.lines
            .iter()
            .map(|l| {
                let w = words.iter().position(|w| w.1.contains(&l.units.start))?;
                let inside = (words[w].1.start..l.units.start).map(|i| part_len(&self.units, i)).sum::<usize>();
                Some(w + inside * INSIDE)
            })
            .collect()
    }
    pub fn text(&self) -> String {
        self.words()
            .into_iter()
            .map(|w| w.0)
            .collect::<Vec<_>>()
            .join(" ")
    }
    /// The furthest the source rows or the column reach.
    fn reach(&self) -> f64 {
        self.lines.iter().map(|l| l.x[1]).fold(self.right, f64::max)
    }
    fn left(&self) -> f64 {
        self.lines.iter().map(|l| l.x[0]).fold(f64::MAX, f64::min)
    }
    /// The rows' boxes; `None` when the item has a marker, which is not part of them.
    pub(crate) fn row_boxes(&self) -> Option<Vec<[f64; 4]>> {
        (self.marker.is_empty() && !self.marker_object && !self.marker_turned)
            .then(|| self.lines.iter().map(|l| [l.x[0], l.y - self.size * 0.25, l.x[1], l.y + self.size * 0.9]).collect())
    }
    pub fn old_box(&self, document: &Document) -> Result<[f64; 4], ErrorBody> {
        let first = &self.lines[0];
        let last = &self.lines[self.lines.len() - 1];
        self.displayed(
            document,
            [
                self.left(),
                last.y - self.size * 0.25,
                // A lone row may grow far to the right; its box is the text, not that room.
                if self.lines.len() == 1 { first.x[1] } else { self.reach() },
                first.y + self.size * 0.9,
            ],
        )
    }
    fn displayed(&self, document: &Document, rect: [f64; 4]) -> Result<[f64; 4], ErrorBody> {
        let page = pdfcraft_model::pages(document)
            .into_iter()
            .nth(self.page)
            .ok_or_else(unsupported)?;
        crate::overlay::displayed_box(&page, document, rect)
    }
    pub fn describe(&self, document: &Document) -> Result<Value, ErrorBody> {
        let state = self.state();
        Ok(json!({"lines":self.lines.len(),"text":self.text(),"column_width":self.right-self.left(),
            "warnings":[],"leading":self.leading,"size":self.size,"justified":state.align == Align::Justify,
            "align":state.align.name(),"box":self.old_box(document)?,
            "block_id":null,"mode":"text",
            "format":self.format_json(&state, self.leading, self.marker_text().as_deref())}))
    }
    /// The paragraph format as the editor shows it.
    pub fn format_now(&self) -> Value {
        self.format_json(&self.state(), self.leading, self.marker_text().as_deref())
    }
    /// The text of the bullet or number in front of the first row.
    fn marker_text(&self) -> Option<String> {
        (!self.marker.is_empty()).then(|| self.marker.iter().map(Unit::text).collect())
    }
    /// The paragraph format as the rows show it, or as the last format edit set it.
    fn state(&self) -> State {
        if let Some(state) = self.memo.as_ref().and_then(|m| m.fmt) {
            return state;
        }
        let align = if self.justified {
            Align::Justify
        } else {
            match self.anchor {
                Anchor::Left => Align::Left,
                Anchor::Centre => Align::Centre,
                Anchor::Right => Align::Right,
            }
        };
        let (none, text) = (0., self.lines[0].x[0]);
        if self.anchor != Anchor::Left {
            return State { align, base: self.span[0], left: none, first: none, before: none, after: none };
        }
        let rest = self.lines[1..].iter().map(|l| l.x[0]).reduce(f64::min);
        match self.marker.first().map(Unit::start) {
            Some(m) => {
                let base = rest.map_or(text, |r| r.min(text)).min(m);
                State { align, base, left: text - base, first: m - text, before: none, after: none }
            }
            None => {
                let rest = rest.unwrap_or(text);
                let base = rest.min(text);
                State { align, base, left: rest - base, first: text - rest, before: none, after: none }
            }
        }
    }
    /// The format as the editor shows it: indents from the paragraph's base edge, spacing as last set.
    fn format_json(&self, state: &State, leading: f64, marker: Option<&str>) -> Value {
        let list = marker.map(|m| {
            let level = ((state.marker_left() - state.base) / para_format::LEVEL_STEP).round().clamp(0., 8.);
            let kind = if para_format::marker_kind(m) == ListKind::Number { "number" } else { "bullet" };
            json!({"kind": kind, "marker": m, "level": level, "number": para_format::marker_number(m)})
        });
        json!({"align": state.align.name(), "left_indent": state.left, "first_indent": state.first, "leading": leading,
            "space_before": state.before, "space_after": state.after, "list": list, "marker_object": self.marker_object})
    }
}

/// Whether two neighbouring words are parts of one inline expression (`u ∈ ℝⁿ`): each a symbol, a math-font word or a single
/// character, and at least one of them in a math font.
fn tied_pair(a: &str, a_math: bool, b: &str, b_math: bool) -> bool {
    let symbol = |t: &str, math: bool| math || t.chars().count() <= 1;
    // As in TeX, no row begins with a lone math sign, however long what stands before it.
    let sign = |t: &str| t.chars().count() == 1 && !t.chars().any(|c| c.is_alphanumeric() || "([{".contains(c));
    b_math && sign(b) || (a_math || b_math) && symbol(a, a_math) && symbol(b, b_math)
}
/// Whether a unit begins with a relation or an operator of a formula.
fn operator(b: &Unit) -> bool {
    b.glyphs.first().is_some_and(|g| g.opaque() && !g.hung) || b.text().starts_with(|c| "=<>≤≥≠≈∼≃≡∝∈∉⊂⊆→⇒↦−+±×·∪∩∧∨⊕⊗".contains(c))
}
/// Whether a unit is nothing but a relation or an operator of a formula, or ends with one that has no readable text.
fn behind_sign(a: &Unit) -> bool {
    a.text().chars().count() == 1 && operator(a) || a.glyphs.last().is_some_and(|g| g.opaque() && !g.hung)
}
/// Whether TeX would never end a row between these neighbours of one formula: before a relation or an operator (it breaks behind
/// them), behind a large sign and its limits, behind a comma inside brackets, and before the `dx` of an integral.
fn unbroken(a: &Unit, b: &Unit, inside: bool) -> bool {
    let full = a.glyphs.iter().filter(|g| g.rule.is_none()).map(|g| g.size).fold(0., f64::max) * 0.85;
    // A sign without readable text shows by its limits, the small letters behind it.
    let limits = a.glyphs.last().is_some_and(|g| g.rule.is_none() && g.size < full);
    let sign = a.glyphs.iter().rfind(|g| g.rule.is_none() && g.size >= full).is_some_and(|g| "∑∏∫∮".contains(g.text.as_str()) && !g.text.is_empty() || g.opaque() && limits || g.hung && (g.text.is_empty() || !"√)]}".contains(g.text.as_str())));
    let text = b.text();
    let mut end = text.trim_end_matches(['.', ',', ';', ')', ']', '}']).chars();
    let differential = a.tall() && end.next() == Some('d') && end.next().is_some_and(char::is_alphabetic) && end.next().is_none();
    operator(b) || sign || differential || inside && a.text().ends_with(',')
}
/// How far a justified row's word spaces may stretch, in word spaces (a row beyond it is refused, not set).
const STRETCH: f64 = 3.5;
/// The badness of a row of one unit before the last: it cannot be stretched and ends short, so it is taken only where
/// every setting with as few rows has one.
const LONE: f64 = 1e3;

/// Total-fit line breaking of `n` words (Knuth and Plass without hyphenation): the ends of the rows with the fewest rows, and among
/// those the least total badness (the squared stretch or shrink of each word space, as a part of what is allowed), so that a long
/// word spreads its cost over the paragraph instead of leaving one row over-stretched. `rooms` is the width of the first row and of
/// every later one; `measure(a, e)` the words' width and the gaps of a row of words `a..e`; `most` is the widest word space a row may have; `tied[e]` forbids a break before word
/// `e`; `extra[e]` is added to the badness of a row that ends before it, which a break inside a word has. The last row is ragged and costs nothing. `None` when no break sequence keeps every row within the room and `most`.
/// shortcut: every row after the first is taken to have the room of the second; upgrade if indented continuation rows need
/// weighing.
fn total_fit(n: usize, rooms: [f64; 2], gap: f64, tight: f64, most: f64, tied: &[bool], extra: &[f64], measure: impl Fn(usize, usize) -> (f64, usize)) -> Option<Vec<usize>> {
    let shrink = (gap - tight).max(1e-6);
    // For each start: the cost (rows, badness) of the best setting of the rest, and where its first row ends.
    let mut best: Vec<Option<((usize, f64), usize)>> = vec![None; n + 1];
    best[n] = Some(((0, 0.), n));
    for a in (0..n).rev() {
        let room = rooms[usize::from(a > 0)];
        for e in a + 1..=n {
            let (wide, gaps) = measure(a, e);
            // A row too wide stays too wide with more words.
            if wide + gaps as f64 * tight > room + 0.05 {
                break;
            }
            let Some((rest, _)) = best[e].filter(|_| e == n || !tied[e]) else { continue };
            let bad = if e == n {
                0.
            } else if gaps == 0 {
                LONE
            } else {
                let even = (room - wide) / gaps as f64;
                if even > most {
                    continue;
                }
                let r = if even >= gap { (even - gap) / (gap * (STRETCH - 1.)) } else { (gap - even) / shrink };
                r * r
            };
            let cost = (rest.0 + 1, rest.1 + bad + if e < n { extra.get(e).copied().unwrap_or(0.) } else { 0. });
            if best[a].is_none_or(|(c, _)| cost < c) {
                best[a] = Some((cost, e));
            }
        }
    }
    let mut ends = vec![];
    let mut a = 0;
    while a < n {
        a = best[a]?.1;
        ends.push(a);
    }
    Some(ends)
}
/// Where the first row of `units` ends in the total-fit breaking of all of them, measured as the row writer measures a row.
fn fit_first(units: &[Unit], tied: &[bool], extra: &[f64], rooms: [f64; 2], gap: f64, tight: f64, most: f64) -> Option<usize> {
    let w = units.iter().map(Unit::width).collect::<Vec<_>>();
    // A word that its row goes on after loses the hyphen that split it (as `set` does).
    let prefix = |f: &dyn Fn(usize) -> f64| {
        std::iter::once(0.).chain((0..units.len()).scan(0., |s, i| { *s += f(i); Some(*s) })).collect::<Vec<_>>()
    };
    let joined = prefix(&|i| match units.get(i + 1) {
        Some(next) if next.glued && !next.compound => units[i].clone().joined().width(),
        _ => w[i],
    });
    let ahead = prefix(&|i| units[i].ahead + if i > 0 { units[i - 1].lean } else { 0. });
    let spaces = prefix(&|i| f64::from(!units[i].glued));
    let measure = |a: usize, e: usize| {
        (joined[e - 1] - joined[a] + w[e - 1] + ahead[e] - ahead[a + 1], (spaces[e] - spaces[a + 1]) as usize)
    };
    total_fit(units.len(), rooms, gap, tight, most, tied, extra, measure)?.first().copied()
}
/// Whether row `j`, ending before word `end`, stands where the first wording's breaks put it; every row does when none is restored.
fn at_break(restore: Option<&[usize]>, j: usize, end: usize, units: usize) -> bool {
    restore.is_none_or(|b| b.get(j + 1).copied().unwrap_or(units) == end)
}
/// Which old word each new word is (longest common subsequence), by index.
fn kept(old: &[&str], new: &[&str]) -> Vec<Option<usize>> {
    let pre = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let suf = old[pre..]
        .iter()
        .rev()
        .zip(new[pre..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let (a, b) = (&old[pre..old.len() - suf], &new[pre..new.len() - suf]);
    let mut out = (0..pre).map(Some).collect::<Vec<_>>();
    // shortcut: a rewrite of most of a very long paragraph pairs no words in the middle; they are
    // then typed afresh in their neighbours' style.
    if a.len() * b.len() > 4_000_000 {
        out.extend(b.iter().map(|_| None));
    } else {
        let w = b.len() + 1;
        let mut best = vec![0u32; (a.len() + 1) * w];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                best[i * w + j] = if a[i] == b[j] {
                    best[(i + 1) * w + j + 1] + 1
                } else {
                    best[(i + 1) * w + j].max(best[i * w + j + 1])
                };
            }
        }
        let mut i = 0;
        for j in 0..b.len() {
            while i < a.len() && a[i] != b[j] && best[(i + 1) * w + j] >= best[i * w + j + 1] {
                i += 1;
            }
            if i < a.len() && a[i] == b[j] {
                out.push(Some(pre + i));
                i += 1;
            } else {
                out.push(None);
            }
        }
    }
    out.extend((0..suf).map(|n| Some(old.len() - suf + n)));
    out
}
/// One row to draw: its units with their left edges.
struct Placed {
    y: f64,
    /// Baseline the units were read at is replaced by `y`, keeping raised and lowered marks.
    units: Vec<(Unit, f64)>,
    /// How many of the units, from the first, are a list marker and no text.
    lead: usize,
}
struct Plan {
    /// Source rows that are written again or go away.
    old: Vec<usize>,
    new: Vec<Placed>,
    rows: usize,
    /// The format the rows are set in, when one applies, with the leading and marker text it shows.
    fmt: Option<(State, f64, Option<String>)>,
    /// How far what follows must move down for the space after the paragraph.
    after: f64,
    /// `Paragraph::fit` of the new rows.
    fit: Option<[f64; 3]>,
}
/// A paragraph format applied to the rows: where each row begins, how they are spaced and which marker leads.
struct Layout {
    state: State,
    marker: Option<(Vec<(Unit, f64)>, String)>,
    /// Whether a marker leads the first row, drawn here or left where it stands.
    marked: bool,
    /// The marker is written again, with the rows.
    moves_marker: bool,
    leading: f64,
    /// The rows take new baselines from `top` and `leading`.
    vertical: bool,
    top: f64,
    after: f64,
    /// The rows end up different from the source.
    changed: bool,
}

/// A page too full for the rewritten paragraph: the rows that stay and the rows that go on at the next page's top.
pub(crate) struct Carry {
    pub keep: usize,
    pub moved: usize,
    /// How far each carried row stands below the first one.
    drops: Vec<f64>,
    /// The height the carried rows take on the next page, with one leading under the last.
    pub height: f64,
    /// The baseline of the old row that becomes the first carried one, if the paragraph had that many rows.
    pub old: Option<f64>,
}
/// The carried rows as drawn on the next page.
pub(crate) struct Tail {
    pub ops: Vec<Op>,
    /// Resource names of the fonts the rows use.
    pub fonts: Vec<Vec<u8>>,
    /// Left edge, baseline and text without blanks of each row.
    pub rows: Vec<(f64, f64, String)>,
    pub ink: Vec<[f64; 4]>,
    pub size: f64,
    /// Every letter drawn, and whether marks above, below or under the row make it read back as several lines.
    pub letters: String,
    pub mixed: bool,
    /// Fraction bars and underlines drawn.
    pub bars: usize,
    /// How much higher the rows stand than they would have on their own page.
    pub lift: f64,
}

pub struct FlowMutation {
    pub target: Paragraph,
    source: String,
    /// What the new text says about its breaks (soft hyphens, no-break spaces).
    hints: BTreeSet<String>,
    grow: bool,
    /// Draw a row again even when nothing changed, so the editor has a first preview.
    preview: bool,
    /// The paragraph format to set, from the command's `format`.
    format: Option<Format>,
    /// The room below was made already, so no more is asked for.
    room_made: bool,
    /// Set by `apply` when the rows stand on a background (a box, picture or shading that covers them): the operator the
    /// new rows were written in front of, or `None` when they are drawn last.
    backed: std::sync::Mutex<Option<Option<usize>>>,
    /// Only this many rows stay on the page; the rest go on the next one (`below::next`).
    pub(crate) split: Option<usize>,
    /// The page's fonts widened for letters of the new text they lack (`widen`), found once.
    letters: std::sync::OnceLock<Vec<crate::extend::Extension>>,
    /// A preview may draw missing letters in the nearest installed face, which the person then accepts or not.
    offer: bool,
    /// What such a preview took: the letters and the face.
    near: std::sync::Mutex<BTreeSet<(String, char)>>,
    /// The paragraph is set again as a whole, this large and this close.
    fit: Option<Fit>,
}
impl FlowMutation {
    pub fn parse(target: Paragraph, command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let bad = |m: &str| ErrorBody::new(dfv_pdf_protocol::errors::INVALID_ARGUMENT, m);
        let source = command
            .get("new_text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty() && s.len() <= 128 << 10)
            .ok_or_else(|| bad("Give nonempty bounded paragraph text."))?;
        if source.trim().chars().any(char::is_control) {
            return Err(refused(
                "paragraph_line_break",
                "This paragraph is rewritten row by row, so it cannot take a line break of its own; nothing was changed.",
            ));
        }
        let width = target.right - target.left();
        if command
            .get("width")
            .and_then(Value::as_f64)
            .is_some_and(|w| (w - width).abs() > 0.5)
        {
            return Err(refused(
                "paragraph_width_unsupported",
                "This paragraph keeps its column width; nothing was changed.",
            ));
        }
        let hints = crate::line_breaks::hints(source);
        // A soft hyphen is drawn only where a row breaks at it; one the page itself holds is a letter like any other.
        let source = if target.text().contains(SHY) { source.to_owned() } else { source.replace(SHY, "") };
        if source.trim().is_empty() {
            return Err(bad("Give nonempty bounded paragraph text."));
        }
        Ok(Self {
            target,
            source,
            hints,
            grow: command.get("allow_growth").and_then(Value::as_bool) == Some(true),
            preview: false,
            format: Format::parse(command)?,
            room_made: command.get("room_made").and_then(Value::as_bool) == Some(true),
            backed: Default::default(),
            split: None,
            letters: Default::default(),
            offer: false,
            near: Default::default(),
            fit: None,
        })
    }
    /// Sets the whole paragraph again as `fit` says. A changed format is set as asked, at the size the text has.
    pub(crate) fn refit(mut self, fit: Fit) -> Self {
        if self.format.is_some() {
            return self;
        }
        let k = fit.size / self.target.fit.map_or(1., |f| f[0]);
        let sheet = &mut self.target.sheet;
        // The styles at the new size stand behind the page's own, in the same order; a second call replaces them.
        let own = if self.fit.is_some() { sheet.styles.len() / 2 } else { sheet.styles.len() };
        sheet.styles.truncate(own);
        sheet.faces.truncate(own);
        sheet.styles.extend_from_within(..);
        sheet.faces.extend_from_within(..);
        for style in &mut sheet.styles[own..] {
            style.scale = style.scale.map(|v| v * k);
        }
        self.fit = Some(fit);
        self
    }
    /// How much larger the words are drawn than they stand on the page.
    fn enlarged(&self) -> f64 {
        self.fit.map_or(1., |f| f.size / self.target.fit.map_or(1., |t| t[0]))
    }
    /// `unit` at the new size, around its left edge and the baseline of its row.
    /// shortcut: a list marker and the weight of a formula's bars stay as they are, at most a twentieth too large;
    /// scale them too if that ever shows.
    fn resized(&self, unit: &mut Unit, k: f64) {
        let (start, own) = (unit.start(), self.target.sheet.styles.len() / 2);
        let row = unit.source.and_then(|i| self.target.lines.iter().find(|l| l.units.contains(&i))).map(|l| l.y);
        for g in &mut unit.glyphs {
            let base = row.or_else(|| self.base(g)).unwrap_or(g.y);
            g.x = g.x.map(|x| start + (x - start) * k);
            g.y = base + (g.y - base) * k;
            g.rise *= k;
            if g.rule.is_none() {
                g.size *= k;
                g.style += own;
            }
        }
        unit.ahead *= k;
        unit.lean *= k;
    }
    /// Space after the paragraph asks for room below it even where nothing would be overlapped.
    pub(crate) fn forces_room(&self) -> bool {
        // More space before or after moves what follows down by as much, even where nothing is overlapped.
        let state = self.target.state();
        !self.room_made
            && self.format.as_ref().is_some_and(|f| {
                f.after.is_some_and(|a| a - state.after > 0.001) || f.before.is_some_and(|b| b - state.before > 0.001)
            })
    }
    pub fn for_preview(mut self) -> Self {
        self.preview = true;
        self
    }
    /// Whether the new text can be typed in the paragraph's own fonts.
    /// Missing letters may come from a face that looks different, for the preview to offer.
    pub(crate) fn offering(mut self, offer: bool) -> Self {
        self.offer = offer;
        self
    }
    pub fn typeable(&self, document: &Document) -> bool {
        self.page(document)
            .and_then(|p| self.draft(document, &p))
            .is_ok()
    }
    fn page(&self, document: &Document) -> Result<Page, ErrorBody> {
        pdfcraft_model::pages(document)
            .into_iter()
            .nth(self.target.page)
            .ok_or_else(unsupported)
    }

    /// A glyph of `c` in `style`: the code the paragraph already uses for it, else the font's own.
    fn typed(
        &self,
        fonts: &Fonts,
        c: char,
        like: &Glyph,
        x: f64,
    ) -> Result<Glyph, ErrorBody> {
        let style = &self.target.sheet.styles[like.style];
        let name = std::str::from_utf8(&style.font).map_err(|_| unsupported())?;
        let mut buffer = [0; 4];
        let text: &str = c.encode_utf8(&mut buffer);
        let known = self
            .target
            .sheet
            .glyphs
            .iter()
            .find(|g| self.target.sheet.styles[g.style].font == style.font && g.text == text);
        let bytes = match known {
            Some(glyph) => glyph.bytes.clone(),
            None => fonts.code(name, c).map_err(|e| e.detail("resource", json!(name)))?,
        };
        let width = plain(&*fonts.metrics(name)?, &bytes, style);
        Ok(Glyph {
            x: [x, x + width],
            bytes,
            text: text.to_owned(),
            ..like.clone()
        })
    }
    /// Whether the glyph is set in a math font.
    fn math_font(&self, fonts: &Fonts, g: &Glyph) -> bool {
        let name = std::str::from_utf8(&self.target.sheet.styles[g.style].font).ok();
        let base = name.and_then(|n| fonts.metrics(n).ok()).map(|m| m.base_font.clone());
        let base = base.as_deref().unwrap_or("");
        let base = base.split_once('+').map_or(base, |b| b.1);
        crate::text_edit::MATH_FONTS.iter().any(|m| base.starts_with(m))
    }

    /// For each unit, whether it stands in an inline expression with the one before it, so that no row ends between them:
    /// short symbols (`tied_pair`), and the places where TeX never breaks a formula of any length (`unbroken`).
    /// shortcut: judged from fonts and characters, so `x = y` in a text font is not tied; upgrade if such expressions split.
    /// With each: whether the place lies inside the brackets of a formula.
    fn tied(&self, units: &[Unit]) -> Vec<(bool, bool)> {
        let sheet = &self.target.sheet;
        let face = |g: &Glyph| crate::text_edit::MATH_FONTS.iter().any(|m| sheet.faces[g.style].starts_with(m));
        let mut math = units.iter().map(|u| u.glyphs.iter().any(face)).collect::<Vec<_>>();
        // A relation set in the text font belongs to the formula beside it.
        for i in 0..units.len() {
            let beside = i > 0 && math[i - 1] || math.get(i + 1).is_some_and(|m| *m);
            math[i] |= beside && matches!(units[i].text().as_str(), "=" | "<" | ">" | "+");
        }
        let short = |i: usize| math[i] && units[i].text().chars().count() <= 4;
        let words = units.iter().map(|u| self.target.wordy(u)).collect::<Vec<_>>();
        let mut depth = 0i32;
        (0..units.len())
            .map(|i| {
                if i == 0 {
                    return (false, false);
                }
                let (a, b) = (&units[i - 1], &units[i]);
                for c in a.text().chars() {
                    depth = match c {
                        '(' | '[' | '{' if !words[i - 1] => depth + 1,
                        ')' | ']' | '}' => (depth - 1).max(0),
                        _ => depth,
                    };
                }
                if words[i - 1] {
                    depth = 0;
                }
                let tied = tied_pair(&a.text(), short(i - 1), &b.text(), short(i))
                    || b.glyphs.first().is_some_and(|g| face(g) && !g.hung && operator(b))
                    || (math[i - 1] || math[i] || a.tall() || b.tall()) && !words[i - 1] && (!words[i] || a.tall()) && unbroken(a, b, depth > 0);
                (tied, depth > 0 && (math[i - 1] || math[i]))
            })
            .collect()
    }

    /// The new word, reusing the glyphs at both ends it shares with the old word `like`.
    fn word(
        &self,
        fonts: &Fonts,
        like: &[Glyph],
        new: &str,
        whole: bool,
    ) -> Result<Unit, ErrorBody> {
        if like.iter().any(|g| g.rule.is_some() || self.math_font(fonts, g)) {
            return Err(refused(
                "formula_not_editable",
                "That is part of a formula (math symbols, scripts or operators); the editor changes the text beside it, not the formula.",
            ));
        }
        let first = like.first().ok_or_else(unsupported)?;
        let (mut head, mut rest) = (vec![], new);
        let (mut tail, mut from) = (vec![], like.len());
        if whole {
            while let Some(g) = like.get(head.len())
                && let Some(after) = rest.strip_prefix(g.text.as_str())
            {
                head.push(g.clone());
                rest = after;
            }
            while from > head.len()
                && let Some(before) = rest.strip_suffix(like[from - 1].text.as_str())
            {
                from -= 1;
                tail.insert(0, like[from].clone());
                rest = before;
            }
        }
        let model = head
            .last()
            .or(tail.first())
            .unwrap_or(first)
            .clone();
        // Some programs set a letter spacing and take it back with every letter, so the step from
        // letter to letter is read from the word itself.
        let end = |g: &Glyph| -> Result<f64, ErrorBody> {
            let style = &self.target.sheet.styles[g.style];
            let name = std::str::from_utf8(&style.font).map_err(|_| unsupported())?;
            Ok(g.x[0] + plain(&*fonts.metrics(name)?, &g.bytes, style))
        };
        let mut steps = vec![];
        for pair in like.windows(2).filter(|p| p[0].style == p[1].style && p[0].y == p[1].y) {
            steps.push(pair[1].x[0] - end(&pair[0])?);
        }
        steps.sort_by(f64::total_cmp);
        let step = steps.get(steps.len() / 2).copied().unwrap_or(0.);
        let mut x = match head.last() {
            Some(g) => end(g)? + step,
            None => first.x[0],
        };
        let mut glyphs = head;
        for c in rest.chars() {
            let g = self.typed(fonts, c, &model, x)?;
            x = g.x[1] + step;
            glyphs.push(g);
        }
        let shift = tail.first().map_or(0., |g: &Glyph| x - g.x[0]);
        for mut g in tail {
            g.x = g.x.map(|v| v + shift);
            glyphs.push(g);
        }
        Ok(Unit {
            glyphs,
            glued: false,
            compound: false,
            source: None,
            place: None,
            ahead: 0.,
            lean: 0.,
        })
    }

    /// The unit parted after `k` characters, its head given a hyphen when the break needs one; `None` where it
    /// cannot be: inside a ligature, in a formula, or in a font that cannot draw a hyphen.
    fn part(&self, fonts: &Fonts, unit: &Unit, k: usize, hyphen: bool) -> Option<[Unit; 2]> {
        if unit.glyphs.iter().any(|g| g.rule.is_some() || g.opaque() || self.math_font(fonts, g)) {
            return None;
        }
        let mut before = 0;
        let at = unit.glyphs.iter().position(|g| {
            let here = before >= k;
            before += if here { 0 } else { g.text.chars().count() };
            here
        })?;
        if at == 0 || unit.glyphs[..at].iter().map(|g| g.text.chars().count()).sum::<usize>() != k {
            return None;
        }
        let (mut head, mut tail) = (unit.clone(), unit.clone());
        head.glyphs.truncate(at);
        tail.glyphs.drain(..at);
        if hyphen {
            let like = &unit.glyphs[at - 1];
            let drawn = ['-', '\u{2010}'].iter().find_map(|c| self.typed(fonts, *c, like, like.x[1]).ok())?;
            head.glyphs.push(drawn);
        }
        (tail.glued, tail.compound, tail.ahead) = (true, !hyphen, 0.);
        Some([head, tail])
    }
    /// The units with their words parted at the places `of` gives for each.
    fn cut(&self, fonts: &Fonts, units: &[Unit], of: impl Fn(usize, &str) -> Vec<(usize, bool)>) -> Vec<Unit> {
        let mut out = vec![];
        for (w, (word, range)) in words_of(units).into_iter().enumerate() {
            let places = of(w, &word);
            let mut before = 0;
            for i in range {
                let end = before + part_len(units, i);
                let (mut rest, mut from) = (units[i].clone(), before);
                for &(k, hyphen) in places.iter().filter(|p| p.0 > before && p.0 < end) {
                    if let Some([head, tail]) = self.part(fonts, &rest, k - from, hyphen) {
                        out.push(head);
                        (rest, from) = (tail, k);
                    }
                }
                out.push(rest);
                before = end;
            }
        }
        out
    }
    /// The first wording's breaks `b` as unit indices, parting words again where a row began inside one.
    fn restored(&self, fonts: &Fonts, units: &[Unit], b: &[usize], known: &BTreeSet<String>) -> Option<(Vec<Unit>, Vec<usize>)> {
        let units = self.cut(fonts, units, |w, word| {
            let inside = |k: usize| b.contains(&(w + k * INSIDE));
            if !b.iter().any(|n| *n >= INSIDE && n % INSIDE == w) {
                return vec![];
            }
            opportunities(word, known).into_iter().filter(|p| inside(p.0)).collect()
        });
        let words = words_of(&units);
        let at = b
            .iter()
            .map(|n| {
                let range = words.get(n % INSIDE)?.1.clone();
                let mut before = 0;
                range.into_iter().find(|i| {
                    let here = before == n / INSIDE;
                    before += part_len(&units, *i);
                    here
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some((units, at))
    }

    /// The paragraph format these rows are set in: the command's, over what the rows show or an earlier
    /// edit recorded. `None` for rows with no format at all, which keep the places their source rows have.
    fn layout(&self, document: &Document, page: &Page) -> Result<Option<Layout>, ErrorBody> {
        let t = &self.target;
        let cur = t.state();
        let Some(f) = &self.format else {
            return Ok(t.memo.as_ref().and_then(|m| m.fmt).map(|state| Layout {
                state,
                marker: None,
                marked: !t.marker.is_empty(),
                moves_marker: false,
                leading: t.leading,
                vertical: false,
                top: t.lines[0].y,
                after: 0.,
                changed: false,
            }));
        };
        let mut st = cur.with(f);
        let before = st.before - cur.before;
        let horizontal = f.align.is_some() || f.left.is_some() || f.first.is_some() || f.list.is_some();
        if t.marker_object && (horizontal || before.abs() > 0.001) {
            return Err(para_format::marker_object());
        }
        if t.marker_turned && (horizontal || before.abs() > 0.001) {
            return Err(para_format::marker_turned());
        }
        let after = st.after - cur.after;
        if after < -0.001 {
            return Err(para_format::after_shrinks());
        }
        // The marker in front of the first row: kept, typed in the paragraph's font, or taken away.
        let now = t.marker_text();
        let wanted = match &f.list {
            None => now.clone(),
            Some(spec) => para_format::marker_text(now.as_deref(), spec),
        };
        let mut marker = None;
        let mut width = 0.;
        if let Some(text) = &wanted {
            let units = if now.as_deref() == Some(text.as_str()) {
                let from = t.marker[0].start();
                t.marker.iter().map(|u| (u.clone(), u.start() - from)).collect::<Vec<_>>()
            } else {
                let like = t.units.iter().find(|u| u.glyphs.iter().all(|g| g.rule.is_none() && !g.opaque())).ok_or_else(unsupported)?;
                let unit = self
                    .word(&Fonts::new(document, page), &like.glyphs, text, false)
                    .map_err(|e| if e.reason == "missing_glyph" { para_format::marker_missing(text) } else { e })?;
                vec![(unit, 0.)]
            };
            width = units.iter().map(|(u, off)| off + u.width()).fold(0., f64::max);
            marker = Some((units, text.clone()));
        }
        let (had, has) = (now.is_some(), marker.is_some());
        let retyped = had && has && now != wanted;
        // A numbered marker in a symbol face (circled digits) cannot be renumbered by typing the number in the text face.
        if retyped
            && let (Some(was), Some(will)) = (&now, &wanted)
            && para_format::marker_kind(was) == ListKind::Number
            && t.marker.iter().flat_map(|u| &u.glyphs).any(|g| {
                std::str::from_utf8(&t.sheet.styles[g.style].font)
                    .ok()
                    .and_then(|n| metrics(document, page, n).ok())
                    .is_some_and(|m| crate::reflow::symbol_face(&m.base_font))
            })
        {
            return Err(para_format::marker_symbol_font(was, will));
        }
        let wide_enough = width + 0.4 * t.size;
        if !had && has {
            // A new list entry hangs its marker where the text began; the text moves right by the hang.
            let hang = f.first.map_or_else(|| para_format::LEVEL_STEP.max(wide_enough), |v| -v);
            if f.left.is_none() {
                st.left = cur.left + cur.first + hang;
            }
            if f.first.is_none() {
                st.first = -hang;
            }
        } else if had && !has {
            // Without its marker the text begins where the marker stood.
            if f.left.is_none() {
                st.left = cur.left + cur.first;
            }
            if f.first.is_none() {
                st.first = 0.;
            }
        } else if retyped && f.first.is_none() && -st.first < wide_enough {
            let more = wide_enough + st.first;
            st.first -= more;
            if f.left.is_none() {
                st.left += more;
            }
        }
        if let (Some(level), true, None) = (f.list.as_ref().and_then(|l| l.level), has, f.left) {
            st.left = f64::from(level) * para_format::LEVEL_STEP - st.first;
        }
        if has {
            if !matches!(st.align, Align::Left | Align::Justify) {
                return Err(para_format::list_alignment());
            }
            if st.marker_left() + width + t.size * 0.1 > st.text_left(0, true) {
                return Err(para_format::marker_overlap());
            }
        }
        if (0..2).any(|j| t.right - st.text_left(j, has) < t.size * 3.) {
            return Err(para_format::no_room());
        }
        let leading = f.leading.unwrap_or(t.leading);
        let vertical = (leading - t.leading).abs() > 0.01 || before.abs() > 0.001;
        Ok(Some(Layout {
            changed: st != cur || vertical || now != wanted,
            state: st,
            marker,
            marked: has,
            moves_marker: true,
            leading,
            vertical,
            top: t.lines[0].y - before,
            after,
        }))
    }

    fn draft(&self, document: &Document, page: &Page) -> Result<Vec<Unit>, ErrorBody> {
        let t = &self.target;
        let fonts = Fonts::new(document, page);
        let words = t.words();
        let old = words.iter().map(|w| w.0.as_str()).collect::<Vec<_>>();
        let new = self.source.split_whitespace().collect::<Vec<_>>();
        let pairs = kept(&old, &new);
        // A symbol glued to a word goes only with the word itself: a word that is deleted or retyped would drop it.
        for (i, word) in words.iter().enumerate() {
            if !pairs.contains(&Some(i)) && t.units[word.1.clone()].iter().any(|u| u.glyphs.iter().any(Glyph::opaque)) {
                return Err(refused(
                    "paragraph_opaque_symbol",
                    "A math symbol that has no readable text is attached to this word and moves with it. Keep the word, or edit the text around it.",
                )
                .detail("word", json!(word.0)));
            }
        }
        let symbol = |g: &Glyph| !g.text.chars().any(char::is_alphabetic)
            || crate::text_edit::MATH_FONTS.iter().any(|m| t.sheet.faces[g.style].starts_with(m));
        let mut out = vec![];
        // The next old word not yet passed: a typed word takes the style of the one it replaces.
        let mut at = 0;
        for (n, word) in new.iter().enumerate() {
            if let Some(i) = pairs[n] {
                out.extend(t.units[words[i].1.clone()].iter().cloned());
                at = i + 1;
                continue;
            }
            let until = pairs[n..].iter().flatten().next().copied().unwrap_or(old.len());
            let replaces = at < until;
            let i = if replaces { at } else { at.saturating_sub(1).min(old.len() - 1) };
            let like = joined(&t.units[words[i].1.clone()]);
            let mut typed = match self.word(&fonts, &like, word, replaces) {
                // A word put in after a symbol whose face has no letters takes the style of the word after it.
                Err(e) if !replaces && e.reason == "missing_glyph" && at < old.len() && like.iter().all(symbol) => {
                    self.word(&fonts, &joined(&t.units[words[at].1.clone()]), word, false).map_err(|_| e)?
                }
                typed => typed?,
            };
            typed.place = replaces.then_some(words[i].1.start);
            typed.ahead = if replaces { t.units[words[i].1.start].ahead } else { 0. };
            out.push(typed);
            at += usize::from(replaces);
        }
        if self.fit.is_some() {
            let k = self.enlarged();
            out.iter_mut().for_each(|unit| self.resized(unit, k));
        }
        Ok(out)
    }

    /// Whether `e` says that a font of these rows lacks a letter which a widened copy of the font could draw.
    /// shortcut: rows that go on another page keep to the letters their fonts have, as that page has fonts of its own;
    /// upgrade by widening each page's copy.
    fn lacks(&self, e: &ErrorBody) -> bool {
        self.split.is_none() && e.reason == "missing_glyph" && e.details.get("resource").is_some()
    }
    /// Give the page copies of its fonts with the letters the new text needs.
    fn widen(&self, document: &mut Document) -> Result<(), ErrorBody> {
        if let Some(found) = self.letters.get() {
            return found.iter().try_for_each(|x| x.install(document, &self.page(document)?));
        }
        let old = self.target.text();
        let new = self.source.chars().filter(|c| !c.is_whitespace() && !old.contains(*c)).collect::<String>();
        let mut found = vec![];
        for _ in 0..8 {
            let page = self.page(document)?;
            let error = match self.plan_own(document, &page) {
                Err(e) if self.lacks(&e) => e,
                _ => break,
            };
            let resource = error.details["resource"].as_str().unwrap_or_default().to_owned();
            let one = error.details["missing"].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<String>();
            // All the new letters at once; one of them may belong to another font of the paragraph.
            let all = crate::extend::Extension::plan(document, &page, &resource, &new).ok().flatten().filter(|x| one.chars().all(|c| x.chars().contains(&c)));
            let Some(x) = (match all {
                Some(x) => Some(x),
                None => match crate::extend::Extension::plan(document, &page, &resource, &one) {
                    Err(e) if self.offer && e.reason == "fallback_visibly_different" => {
                        let face = e.details["donor"].as_str().unwrap_or_default();
                        let near = crate::extend::Extension::near(document, &page, &resource, &one, face)?.ok_or_else(|| e.clone())?;
                        self.near.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(near.chars().into_iter().map(|c| (face.to_owned(), c)));
                        Some(near)
                    }
                    planned => planned?,
                },
            }) else {
                return Err(error);
            };
            x.install(document, &page)?;
            found.push(x);
        }
        let _ = self.letters.set(found);
        Ok(())
    }
    /// The offer of the faces `near` letters were drawn in, or null when there are none.
    fn offered(&self) -> Value {
        let near = self.near.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if near.is_empty() {
            return Value::Null;
        }
        let faces = near.iter().map(|n| n.0.as_str()).collect::<BTreeSet<_>>();
        let missing = near.iter().map(|n| n.1).collect::<BTreeSet<_>>();
        let fonts = faces.iter().map(|f| json!({"file": f, "name": f, "face": {"file": f, "name": f}})).collect::<Vec<_>>();
        json!({
            "id": crate::verify::digest(format!("letters {near:?}").as_bytes()), "needs_accept": true, "scope": "letters",
            "missing": missing, "fonts": fonts,
            "notes": ["Only the missing letters are drawn in this font, and they will look different from the text around them."],
        })
    }
    /// The rows to write, in widened fonts where the page's own lack a letter (`apply` installs them).
    fn plan(&self, document: &Document, page: &Page) -> Result<Option<Plan>, ErrorBody> {
        match self.plan_own(document, page) {
            Err(e) if self.lacks(&e) => {
                let mut wide = document.clone();
                self.widen(&mut wide)?;
                self.plan_own(&wide, &self.page(&wide)?)
            }
            planned => planned,
        }
    }
    /// The rows to write in the page's fonts as they are, cut after `split` rows when the rest goes on the next page.
    fn plan_own(&self, document: &Document, page: &Page) -> Result<Option<Plan>, ErrorBody> {
        let Some(mut plan) = self.whole(document, page)? else { return Ok(None) };
        let Some(keep) = self.split else { return Ok(Some(plan)) };
        let slots = self.slots(&plan)?;
        if keep == 0 || keep >= slots.len() || slots[keep..].iter().any(|s| s.1.is_none()) {
            return Err(refused("next_page_rows_unclear", "The rows to carry over cannot be told apart from those that stay; nothing was changed."));
        }
        plan.new.truncate(slots[..keep].iter().filter(|s| s.1.is_some()).count());
        plan.old.retain(|j| *j < keep);
        plan.old.extend(keep..self.target.lines.len());
        plan.rows = keep;
        plan.after = 0.;
        Ok(Some(plan))
    }
    /// Every row of the plan: its baseline and, for a row set again, its place in `plan.new`.
    fn slots(&self, plan: &Plan) -> Result<Vec<(f64, Option<usize>)>, ErrorBody> {
        let mut new = 0;
        (0..plan.rows)
            .map(|j| match self.target.lines.get(j).filter(|_| !plan.old.contains(&j)) {
                Some(l) => Ok((l.y, None)),
                None => {
                    new += 1;
                    plan.new.get(new - 1).map(|r| (r.y, Some(new - 1))).ok_or_else(unsupported)
                }
            })
            .collect()
    }

    /// The rows to write. The first wording typed back goes to its own breaks; where those cannot be set
    /// (a row too stretched, one that no longer fits), the text is set as any other edit would.
    fn whole(&self, document: &Document, page: &Page) -> Result<Option<Plan>, ErrorBody> {
        let unset = |e: &ErrorBody| {
            matches!(&*e.reason, "paragraph_justification_unsupported" | "paragraph_word_overrun" | "paragraph_layout_unsupported")
        };
        self.plan_in(document, page, true, false)
            .or_else(|e| if unset(&e) { self.plan_in(document, page, false, false) } else { Err(e) })
            // Only rows that cannot be set between words are broken inside them, so all others stay as they were.
            .or_else(|e| match unset(&e).then(|| self.plan_in(document, page, false, true)) {
                Some(found) if !found.as_ref().is_err_and(unset) => found,
                _ => Err(e),
            })
    }

    /// The free room at the right of a text of two ragged rows, or on both sides of two or three centred ones.
    fn beside(&self, document: &Document, page: &Page) -> Option<f64> {
        let t = &self.target;
        // A left-set text of three rows is a paragraph, whose column would get wider with every edit.
        let most = if t.anchor == Anchor::Left { 2 } else { 3 };
        if !(2..=most).contains(&t.lines.len()) || t.justified || t.tail || t.anchor == Anchor::Right || self.fit.is_some() {
            return None;
        }
        let all = crate::text_edit::source_lines(document, t.page).ok()?;
        let room = t.lines.iter().map(|l| {
            let own = own_line(&all, l.y, t.size, l.x)?;
            if t.anchor == Anchor::Left {
                return Some(crate::text_edit::line_limit_in(document, page, &all, own) - t.right);
            }
            let (anchor, span) = crate::text_edit::lone_anchor(&all, own, l.x, page.crop(document));
            (anchor == Anchor::Centre).then(|| (t.span[0] - span[0]).min(span[1] - t.span[1]))
        });
        room.collect::<Option<Vec<_>>>()?.into_iter().reduce(f64::min).filter(|r| *r > 0.)
    }

    fn plan_in(&self, document: &Document, page: &Page, memory: bool, inside: bool) -> Result<Option<Plan>, ErrorBody> {
        let t = &self.target;
        let mut units = self.draft(document, page)?;
        let fonts = Fonts::new(document, page);
        let known = t.hints.union(&self.hints).cloned().collect::<BTreeSet<_>>();
        let lay = self.layout(document, page)?;
        // A format edit sets every row again, from the first.
        let whole = self.format.is_some();
        let tight_fit = self.fit.is_some_and(|f| f.tight);
        // The type size and the word space the rows are set with.
        let k = self.enlarged();
        let size = t.size * k;
        let first_space = t.fit.map_or(t.gap, |f| f[2]);
        let space = self.fit.map_or(t.gap, |f| first_space * f.size);
        let last = t.lines.len() - 1;
        let same = units.len() == t.units.len()
            && units.iter().enumerate().all(|(i, u)| u.source == Some(i));
        if same && !self.preview && self.fit.is_none() && !lay.as_ref().is_some_and(|l| whole && l.changed) {
            return Ok(None);
        }
        // The first wording typed back goes to its first breaks, as long as each of its rows fits.
        let restore = t.memo.as_ref().filter(|_| memory && !whole && !tight_fit).and_then(|m| m.breaks.as_deref()).filter(|b| {
            let new = self.source.split_whitespace();
            words_of(&units).len() == new.clone().count()
                && t.memo.as_ref().is_some_and(|m| m.first == words_digest(new.clone()))
                && b.first() == Some(&0)
                && b.windows(2).all(|w| (w[0] % INSIDE, w[0] / INSIDE) < (w[1] % INSIDE, w[1] / INSIDE))
                && b.last().is_some_and(|n| n % INSIDE < new.clone().count())
        });
        // Rows above the change stay as they are.
        let changed = units
            .iter()
            .enumerate()
            .take_while(|(i, u)| u.source == Some(*i))
            .count()
            .min(t.units.len() - 1);
        let row = t.lines.iter().position(|l| l.units.contains(&changed));
        let memo_breaks = restore;
        let restored = restore.and_then(|b| self.restored(&fonts, &units, b, &known));
        let restore = restored.as_ref().map(|r| r.1.as_slice());
        if let Some((parted, _)) = &restored {
            units = parted.clone();
        }
        // Rows above the change that already stand where the first wording had them stay; only the rest is set again.
        let (first, mut at) = match (restore, row) {
            _ if whole || self.fit.is_some() => (0, 0),
            (Some(b), Some(row)) => {
                let now = t.breaks().unwrap_or_default();
                let held = memo_breaks.unwrap_or_default().iter().zip(&now).take_while(|(a, c)| a == c).count();
                let first = row.min(held.saturating_sub(1));
                (first, b[first])
            }
            (Some(_), None) => (0, 0),
            (None, row) => {
                let first = row.ok_or_else(unsupported)?;
                (first, t.lines[first].units.start)
            }
        };
        let mut plan = Plan {
            old: vec![],
            new: vec![],
            rows: 0,
            fmt: lay.as_ref().map(|l| (l.state, l.leading, l.marker.as_ref().map(|m| m.1.clone()).or_else(|| (!l.moves_marker).then(|| t.marker_text()).flatten()))),
            after: lay.as_ref().map_or(0., |l| l.after),
            // A row distance the person sets is the new original one.
            fit: t.fit.map(|f| if self.format.as_ref().is_some_and(|f| f.leading.is_some()) { [f[0], 1., f[2]] } else { f }),
        };
        if inside {
            let parted = self.cut(&fonts, &units[at..], |_, word| opportunities(word, &known));
            units.truncate(at);
            units.extend(parted);
        }
        // Words with a no-break space between them, which no row may end between.
        let mut held = vec![false; units.len()];
        for pair in words_of(&units).windows(2) {
            held[pair[1].1.start] = known.contains(&tie_key(&pair[0].0, &pair[1].0));
        }
        let (mut tied, bracketed): (Vec<_>, Vec<_>) = self.tied(&units).into_iter().unzip();
        tied.iter_mut().zip(&held).for_each(|(t, h)| *t |= *h);
        // What a break inside a word costs beside an uneven row: a new hyphen more than one the word has. One behind a
        // sign of a formula costs more than several rows stretched to their limit, and one inside its brackets more than
        // any: as in TeX, they are the last places to end a row.
        let extra = units
            .iter()
            .enumerate()
            .map(|(i, u)| match u.compound {
                _ if bracketed[i] => 100.,
                _ if i > 0 && behind_sign(&units[i - 1]) => 10.,
                _ if !inside || !u.glued => 0.,
                false => 0.5,
                true if units[i - 1].text().ends_with(cjk) => 0.,
                true => 0.25,
            })
            .collect::<Vec<_>>();
        let most = (t.widest_space() * k).max(if self.fit.is_some() { space * STRETCH } else { 0. });
        let mut j = first;
        while at < units.len() {
            // A row of the source that stands where the restored breaks put it stays: its spacing is the source's, which may be tighter than a new row may be set.
            if let Some(line) = t.lines.get(j).filter(|_| !same && !whole && self.fit.is_none()) {
                // Every unit of the row, with all the parts of one that was parted here.
                let mut end = at;
                let whole_row = line.units.clone().all(|o| {
                    let from = end;
                    while units.get(end).is_some_and(|u| u.source == Some(o)) {
                        end += 1;
                    }
                    end > from
                }) && (at == 0 || units[at - 1].source != units[at].source);
                if whole_row
                    && at_break(restore, j, end, units.len())
                    // A word typed behind it may still fit on it.
                    && (restore.is_some()
                        || units.get(end).is_none_or(|u| j < last && (u.source.is_some() || u.place.is_some()) || line.x[1] + space + u.width() > t.right))
                {
                    (at, j) = (end, j + 1);
                    continue;
                }
            }
            let origin = |j: usize| {
                let (x, y) = match t.lines.get(j) {
                    Some(line) => (line.x[0], line.y),
                    None => (
                        t.lines[last.min(1)..].iter().map(|l| l.x[0]).fold(f64::MAX, f64::min),
                        t.lines[last].y - (j - last) as f64 * t.leading,
                    ),
                };
                // Rows an earlier edit set closer go back to their own distance first.
                let y = match t.fit.filter(|_| self.fit.is_some()) {
                    Some(f) => t.lines[0].y + (y - t.lines[0].y) / f[1],
                    None => y,
                };
                // A formatted paragraph sets its rows where its format puts them.
                match &lay {
                    Some(l) => (l.state.text_left(j, l.marked), if l.vertical { l.top - j as f64 * l.leading } else { y }),
                    None => (x, y),
                }
            };
            let (x, y) = origin(j);
            let (anchor, span, justified) = match &lay {
                Some(l) => (l.state.align.anchor(), [x, t.right], l.state.align == Align::Justify),
                None => (t.anchor, t.span, t.justified),
            };
            // A centred or right-set row may grow on its left too: its room begins where the span does.
            let x = if anchor == Anchor::Left { x } else { span[0] };
            // What a row of `units[at..end]` needs: its words, and how many gaps part them.
            let set = |end: usize| {
                let mut row = vec![];
                for (n, unit) in units[at..end].iter().enumerate() {
                    let broken = at + n + 1 < end && units[at + n + 1].glued && !units[at + n + 1].compound;
                    row.push(if broken { unit.clone().joined() } else { unit.clone() });
                }
                row
            };
            let measure = |row: &[Unit]| {
                let wide = row.iter().map(Unit::width).sum::<f64>()
                    + row.iter().skip(1).map(|u| u.ahead).sum::<f64>()
                    + row.iter().rev().skip(1).map(|u| u.lean).sum::<f64>();
                let gaps = row.iter().skip(1).filter(|u| !u.glued).count();
                (wide, gaps)
            };
            let mut room = t.right - x;
            // Words closer than the page reader tells apart need the space of their font between them.
            let spaced = |u: &Unit| {
                let font = |g: &Glyph| &t.sheet.styles[g.style].font;
                u.glyphs.first().is_some_and(|g| t.sheet.glyphs.iter().any(|s| s.text == " " && font(s) == font(g)))
            };
            // The first wording stood on these very rows, so it fits them even where the source set its words closer,
            // and one set at the right had its room on the left.
            let tight = if restore.is_some() && units.iter().all(spaced) { size * 0.15 } else {
                // Where the page's own rows are closer still, the new ones may be too.
                let own = t.narrowest_space() * k;
                let least = if own < size * 0.205 && units.iter().all(spaced) { own.max(size * 0.15) } else { size * 0.205 };
                (space * 0.8).min(own).max(least)
            };
            if let Some(b) = restore.filter(|_| anchor == Anchor::Right) {
                let (wide, gaps) = measure(&set(b.get(j + 1).copied().unwrap_or(units.len())));
                room = room.max(wide + gaps as f64 * space);
            }
            let fits = |end: usize| {
                let (wide, gaps) = measure(&set(end));
                wide + gaps as f64 * tight <= room + 0.05
            };
            // The source's own break is kept when the row still looks right with it.
            let own = if let Some(b) = restore {
                Some(b.get(j + 1).copied().unwrap_or(units.len()))
            } else if tight_fit {
                None
            } else if j == last {
                Some(units.len())
            } else {
                t.lines.get(j + 1).and_then(|l| {
                    (at + 1..units.len()).find(|n| units[*n].source == Some(l.units.start))
                })
            };
            let loose = |end: usize| {
                let (wide, gaps) = measure(&set(end));
                gaps > 0 && (room - wide) / gaps as f64 <= space * 1.8
            };
            // A ragged row with room for the next word reads as the end of its paragraph; `find` measures the same.
            let short = |end: usize| {
                let (wide, gaps) = measure(&set(end));
                units.get(end).is_some_and(|next| room - wide - gaps as f64 * space > space + next.width() + 1.)
            };
            // A heading or another text of a few rows keeps its own breaks in the free room beside it: its column is only
            // as wide as its widest row, which a slightly wider word would pass.
            let side = own.filter(|end| restore.is_none() && lay.is_none() && !fits(*end)).and_then(|_| self.beside(document, page));
            let more = side.zip(own).map(|(side, end)| {
                let (wide, gaps) = measure(&set(end));
                (if anchor == Anchor::Centre { side * 2. } else { side }, wide + gaps as f64 * space - room, end)
            });
            let more = more.filter(|(side, need, end)| need <= side && *need <= (t.right - t.left()) * 0.15 && !held.get(*end).is_some_and(|h| *h)).map(|m| m.1);
            let end = match own {
                Some(end) if more.is_some() => end,
                Some(end) if fits(end) && !held.get(end).is_some_and(|h| *h) && (restore.is_some() || j == last || if justified { loose(end) } else { !short(end) }) => end,
                _ => {
                    let mut end = at + 1;
                    while end < units.len() && fits(end + 1) {
                        end += 1;
                    }
                    // No row ends inside an inline expression: the part that fits goes down with the rest.
                    while end > at + 1 && end < units.len() && tied[end] {
                        end -= 1;
                    }
                    // A ragged row ends before the formula rather than in it, unless that leaves it much too short.
                    if !justified && end < units.len() && extra[end] >= 10. {
                        let whole = (at + 1..end).rev().find(|n| !tied[*n] && extra[*n] < 10.);
                        end = whole.filter(|n| { let (wide, gaps) = measure(&set(*n)); wide + gaps as f64 * space > room * 0.6 }).unwrap_or(end);
                    }
                    // A justified paragraph breaks where the whole of it spreads best, not where the row happens to fill.
                    if justified && anchor == Anchor::Left {
                        let rooms = [room, t.right - origin(j + 1).0];
                        // One unit alone, where more fit, would leave the row short: the filled row stands instead.
                        end = fit_first(&units[at..], &tied[at..], &extra[at..], rooms, space, tight, most).filter(|n| *n > 1).map_or(end, |n| at + n);
                    }
                    end
                }
            };
            let room = room + more.unwrap_or(0.).max(0.);
            let row = set(end);
            let (wide, gaps) = measure(&row);
            if wide > room + 0.5 || held.get(end).is_some_and(|h| *h) {
                return Err(refused(
                    "paragraph_word_overrun",
                    "A word cannot fit the paragraph column without splitting or shrinking it.",
                ));
            }
            // The next word fits no row at all.
            if units.get(end).is_some_and(|u| u.width() > t.right - origin(j + 1).0 + 0.5) {
                return Err(refused(
                    "paragraph_word_overrun",
                    "A word cannot fit the paragraph column without splitting or shrinking it.",
                ));
            }
            // Words set so close that they read as one would move down together and leave a hole.
            let hole = room - wide - gaps as f64 * space;
            if units.get(end).is_some_and(|u| { let text = u.text(); text.chars().count() > 25 && !text.contains("://") && !text.contains("www.") }) && hole > room * 0.3 {
                return Err(refused(
                    "paragraph_layout_unsupported",
                    "The words here are set too close to tell apart, so the line is edited on its own.",
                ));
            }
            let even = if gaps == 0 { space } else { (room - wide) / gaps as f64 };
            let open = t.open && justified && lay.is_none() && end == units.len();
            // One word on a full row is nothing to spread: a longer word below may be parted first.
            let alone = justified && !inside && gaps == 0 && end < units.len() && room - wide > room * 0.35;
            let gap = if open && even <= most {
                even
            } else if justified && end < units.len() || open && self.fit.is_some() {
                if even > most || alone {
                    return Err(refused(
                        "paragraph_justification_unsupported",
                        "Justifying this text would need hyphenation or excessively wide word spaces; nothing was changed.",
                    ));
                }
                even
            } else {
                space.min(even)
            };
            let mut placed = vec![];
            let mut pen = x;
            let mut lean = 0.;
            for (n, unit) in row.into_iter().enumerate() {
                if n > 0 && !unit.glued {
                    pen += gap + unit.ahead + lean;
                }
                lean = unit.lean;
                let width = unit.width();
                placed.push((unit, pen));
                pen += width;
            }
            // Every row, whatever its length, keeps the centre or the right edge the source row had.
            let shift = match anchor {
                Anchor::Left => 0.,
                Anchor::Centre => (span[0] + span[1]) / 2. - (x + pen) / 2.,
                Anchor::Right => span[1] - pen,
            };
            placed.iter_mut().for_each(|p| p.1 += shift);
            // The list marker is set again with the first row, ahead of its text.
            let mut lead = 0;
            if let Some((l, marker)) = lay.as_ref().filter(|l| j == 0 && l.moves_marker).and_then(|l| Some((l, l.marker.as_ref()?))) {
                for (n, (unit, off)) in marker.0.iter().enumerate() {
                    placed.insert(n, (unit.clone(), l.state.marker_left() + off));
                }
                lead = marker.0.len();
            }
            if j <= last {
                plan.old.push(j);
            }
            plan.new.push(Placed { y, units: placed, lead });
            (at, j) = (end, j + 1);
        }
        plan.rows = j;
        plan.old.extend(j..=last);
        plan.old.dedup();
        if let Some(fit) = self.fit {
            let (top, end) = (t.lines[0].y, t.lines[last].y);
            let deep = plan.new.last().map_or(0., |r| top - r.y);
            // Only as close as it takes to end where the paragraph ended.
            let lead = if fit.tight && deep > top - end { ((top - end) / deep).max(CLOSEST) } else { 1. };
            plan.new.iter_mut().for_each(|r| r.y = top - (top - r.y) * lead);
            plan.fit = (fit.size < 1. || lead < 1.).then_some([fit.size, lead, first_space]);
        }
        if j > last + 1 && t.is_formula() || t.leaves_brace(&plan.new) {
            return Err(refused(
                "formula_not_editable",
                "This change would pull a formula apart; nothing was changed. Use fewer words, or edit the text beside the formula.",
            ));
        }
        if j > last + 1 && t.tail {
            return Err(refused(
                "paragraph_layout_unsupported",
                "This is the end of a longer line and has no room to wrap. Edit this line only, or use fewer words.",
            ));
        }
        if j > last + 1 && !self.grow {
            return Err(refused(
                "paragraph_growth_required",
                "The paragraph needs more height; explicitly allow it to grow taller.",
            ));
        }
        for stroke in self.struck(&plan) {
            for (bound, partial) in [stroke.units.start, stroke.units.end - 1].into_iter().zip(stroke.partial) {
                if partial && plan.new.iter().flat_map(|row| &row.units).any(|(u, _)| {
                    u.place == Some(bound) && u.source != Some(bound)
                }) {
                    return Err(refused("paragraph_underline_partial", "Edit around the partially underlined word, or remove its underline before changing that word."));
                }
            }
        }
        Ok(Some(plan))
    }

    /// Writes the column of the rows just set, and keeps the first wording's breaks from the entry that came before.
    fn remember(
        &self,
        document: &mut Document,
        page: &Page,
        plan: &Plan,
        wide: impl Fn(&Placed) -> [f64; 2],
    ) -> Result<(), ErrorBody> {
        let t = &self.target;
        let mut all = memos(document, page);
        let shape = t.lines.iter().map(|l| [l.x[0], l.y, l.x[1]]).collect::<Vec<_>>();
        all.retain(|m| !m.matches(&shape));
        // Rows the edit left alone stand where they stood; the others come from the plan.
        let mut new = plan.new.iter();
        let rows = (0..plan.rows)
            .filter_map(|j| match t.lines.get(j).filter(|_| !plan.old.contains(&j)) {
                Some(l) => Some([l.x[0], l.y, l.x[1]]),
                None => new.next().map(|r| { let w = wide(r); [w[0], r.y, w[1]] }),
            })
            .collect::<Vec<_>>();
        let fmt = plan.fmt.as_ref().map(|f| f.0);
        // A formatted paragraph is remembered from its first row on: its offsets must not drift.
        let mut hints = t.hints.union(&self.hints).cloned().collect::<BTreeSet<_>>();
        // The hyphens drawn at these rows' ends, for the next reading of the page.
        for pair in plan.new.windows(2) {
            let [a, b] = [&pair[0], &pair[1]].map(|r| &r.units[r.lead..]);
            if !b.first().is_some_and(|u| u.0.glued && !u.0.compound) {
                continue;
            }
            // The parts of the word on each of the two rows, already without the hyphens between them.
            let from = a.iter().rposition(|u| !u.0.glued).unwrap_or(0);
            let head = a[from..].iter().map(|u| u.0.text()).collect::<String>();
            let more = b.iter().skip(1).take_while(|u| u.0.glued).count();
            let tail = b[..=more].iter().map(|u| u.0.text()).collect::<String>();
            hints.insert(split_key(head.strip_suffix(HYPHENS).unwrap_or(&head), tail.strip_suffix(HYPHENS).unwrap_or(&tail)));
        }
        // A lone row is recorded only for what it can no longer show.
        // Its room is one: a shorter wording would leave the first one no place on its own row.
        let shorter = plan.fit.is_some() || rows.iter().all(|r| t.right - r[2] > 0.5);
        if (if fmt.is_some() || !hints.is_empty() || shorter { 1 } else { 2 }..=256).contains(&rows.len()) {
            // The first wording's breaks belong to the format they were set in, so a format edit starts them afresh.
            let first = match &t.memo {
                _ if self.format.is_some() => (words_digest(self.source.split_whitespace()), None),
                Some(m) => (m.first.clone(), m.breaks.clone()),
                None => (words_digest(t.words().iter().map(|w| w.0.as_str())), t.breaks()),
            };
            all.push(Memo {
                rows,
                right: t.right,
                justified: fmt.map_or(t.justified, |s| s.align == Align::Justify),
                first: first.0,
                breaks: first.1,
                fmt,
                hints: hints.into_iter().take(MAX_HINTS).collect(),
                link: None,
                fit: plan.fit,
            });
        }
        write_memos(document, page, &all)
    }

    /// Whether the new text needs a row more than it may take.
    pub fn needs_growth(&self, document: &Document) -> bool {
        self.page(document)
            .and_then(|page| self.plan(document, &page))
            .is_err_and(|e| e.reason == "paragraph_growth_required")
    }

    /// Where the paragraph stands, how many rows it has and how far apart they are.
    pub(crate) fn spot(&self) -> (crate::below::Band, usize, f64) {
        let (t, frame) = (&self.target, self.frame());
        (crate::below::Band { x: [frame[0], frame[2]], top: frame[3], bottom: frame[1], size: t.size }, t.lines.len(), t.leading)
    }

    /// How far the paragraph grows downward, and the column it grows in, for making room below it.
    pub(crate) fn below_need(&self, document: &Document) -> Result<Option<(crate::below::Band, f64)>, ErrorBody> {
        let Some(plan) = self.plan(document, &self.page(document)?)? else {
            return Ok(None);
        };
        let t = &self.target;
        let added = plan.rows.saturating_sub(t.lines.len());
        // A format moves the last row by its leading and spacing, and asks for room after it.
        let set_again = self.format.is_some() || self.fit.is_some();
        let height = if set_again {
            t.lines[t.lines.len() - 1].y - plan.new.last().map_or(t.lines[t.lines.len() - 1].y, |r| r.y) + plan.after
        } else {
            added as f64 * t.leading
        };
        let frame = self.frame();
        // Fractions and roots of the old rows hang below their baseline.
        let hung = t.units.iter().filter(|u| u.extends_row()).flat_map(|u| u.glyphs.iter().map(|g| g.rect()[1])).fold(frame[1], f64::min);
        let band = crate::below::Band { x: [frame[0], frame[2]], top: frame[3], bottom: hung, size: t.size };
        Ok((if set_again { height > 0.01 } else { added > 0 }).then_some((band, height)))
    }

    /// How the rewritten paragraph divides when the page ends above its last rows: those that stay (the rows
    /// whose baseline is at or above `floor`) and those that go on at the top of the next page.
    /// `None` when every row fits.
    /// shortcut: a format change and a list marker's own row are not carried.
    pub(crate) fn carry(&self, document: &Document, floor: f64) -> Result<Option<Carry>, ErrorBody> {
        let t = &self.target;
        let no = |reason: &'static str, what: &str| refused(reason, &format!("{what}; nothing was changed."));
        let page = self.page(document)?;
        let Some(plan) = self.plan_own(document, &page)? else { return Ok(None) };
        let slots = self.slots(&plan)?;
        let keep = slots.iter().take_while(|s| s.0 >= floor).count();
        if keep == slots.len() {
            return Ok(None);
        }
        if keep == 0 {
            return Err(no("next_page_no_room", "Not even the first row of the paragraph fits above the bottom margin"));
        }
        let Some(rows) = slots[keep..].iter().map(|s| s.1.and_then(|n| plan.new.get(n))).collect::<Option<Vec<_>>>() else {
            return Err(no("next_page_rows_unclear", "The rows to carry over cannot be told apart from those that stay"));
        };
        if self.format.is_some() {
            return Err(no("next_page_format_unsupported", "A change of alignment, indent or spacing cannot continue on the next page"));
        }
        if rows.iter().any(|r| r.lead > 0) {
            return Err(no("next_page_formula_unsupported", "A row with a list marker cannot continue on the next page"));
        }
        let first = slots[keep].0;
        let drops = slots[keep..].iter().map(|s| first - s.0).collect::<Vec<_>>();
        let height = drops.last().copied().unwrap_or(0.) + t.leading;
        Ok(Some(Carry { keep, moved: drops.len(), drops, height, old: t.lines.get(keep).map(|l| l.y) }))
    }

    /// The links that have words on the carried rows: which entry, whether some of its words stay, and the places on
    /// the carried rows where they would stand on this page.
    pub(crate) fn carried_links(&self, document: &Document, carry: &Carry) -> Result<Vec<(usize, bool, Vec<[f64; 4]>)>, ErrorBody> {
        let page = self.page(document)?;
        let plan = self.plan_own(document, &page)?.ok_or_else(unsupported)?;
        let first = self.slots(&plan)?.get(carry.keep).ok_or_else(unsupported)?.0;
        let below = first + 0.5 * self.target.leading;
        let found = self.links(document, &page, &plan)?.into_iter().map(|(n, places)| {
            let (go, stay): (Vec<_>, Vec<_>) = places.into_iter().partition(|r| (r[1] + r[3]) / 2. < below);
            (n, !stay.is_empty(), go)
        });
        Ok(found.filter(|l| !l.2.is_empty()).collect())
    }

    /// The carried rows drawn as they would stand on a page whose first text row has its top at `top`.
    pub(crate) fn tail(&self, document: &Document, carry: &Carry, top: f64) -> Result<Tail, ErrorBody> {
        let page = self.page(document)?;
        let plan = self.plan_own(document, &page)?.ok_or_else(unsupported)?;
        let slots = self.slots(&plan)?;
        let rows = slots
            .get(carry.keep..)
            .and_then(|s| s.iter().map(|s| s.1.and_then(|n| plan.new.get(n))).collect::<Option<Vec<_>>>())
            .filter(|r| r.len() == carry.drops.len())
            .ok_or_else(unsupported)?;
        let ink = |row: &Placed| self.glyphs(row).iter().filter(|g| !g.blank()).map(|g| g.rect()[3]).fold(f64::MIN, f64::max);
        let first = top - (ink(rows[0]) - rows[0].y);
        let from = slots[carry.keep].0;
        let moved = Plan {
            // The underlines of the rewritten rows are found by these.
            old: plan.old.clone(),
            new: rows.iter().zip(&carry.drops).map(|(r, d)| Placed { y: first - d, units: r.units.clone(), lead: 0 }).collect(),
            rows: rows.len(),
            fmt: None,
            after: 0.,
            fit: None,
        };
        self.drawn(document, &page, moved).map(|t| Tail { lift: first - from, ..t })
    }

    /// `moved`'s rows, all of them new, as content for `page` with what the read-back expects of them.
    fn drawn(&self, document: &Document, page: &Page, moved: Plan) -> Result<Tail, ErrorBody> {
        let t = &self.target;
        let mut out = Tail { ops: vec![], fonts: vec![], rows: vec![], ink: vec![], size: t.size, letters: String::new(), mixed: false, bars: 0, lift: 0. };
        for row in &moved.new {
            let glyphs = self.glyphs(row);
            for g in &glyphs {
                let style = &t.sheet.styles[g.style];
                if style.fill.iter().any(|op| op.operands.iter().any(|o| o.as_f64().is_none())) {
                    return Err(refused("next_page_formula_unsupported", "The text colour is set by a named colour space; nothing was changed."));
                }
                if !out.fonts.contains(&style.font) {
                    out.fonts.push(style.font.clone());
                }
            }
            out.ink.extend(glyphs.iter().filter(|g| !g.blank()).map(Glyph::rect));
            out.letters.extend(glyphs.iter().filter(|g| g.rule.is_none()).map(|g| g.text.as_str()));
            out.bars += glyphs.iter().filter(|g| g.rule.is_some()).count();
            out.mixed |= row.units.iter().any(|(u, _)| u.extends_row());
            let text = row.units.iter().map(|(u, _)| u.text()).collect::<String>();
            out.rows.push((row.units.first().map_or(0., |u| u.1), row.y, text.split_whitespace().collect()));
        }
        let lines = self.underlines(&moved);
        out.bars += lines.len();
        out.mixed |= !lines.is_empty();
        out.ink.extend(lines.iter().map(Glyph::rect));
        out.ops = self.draw(document, page, &moved)?;
        Ok(out)
    }

    /// The glyphs of a planned row at their new places.
    fn glyphs(&self, row: &Placed) -> Vec<Glyph> {
        let mut out = vec![];
        for (unit, x) in &row.units {
            let start = unit.start();
            // Raised and lowered marks keep their distance to the row they were read on.
            let base = unit
                .source
                .and_then(|i| self.target.lines.iter().find(|l| l.units.contains(&i)))
                .map(|l| l.y);
            for g in &unit.glyphs {
                let mut g = g.clone();
                g.x = g.x.map(|v| v - start + x);
                g.y = row.y
                    + base
                        .or_else(|| self.base(&g))
                        .map_or(0., |b| g.y - b);
                out.push(g);
            }
        }
        out
    }
    /// The baseline of the source row a reused or imitated glyph belongs to.
    fn base(&self, g: &Glyph) -> Option<f64> {
        self.target
            .lines
            .iter()
            .map(|l| l.y)
            .min_by(|a, b| (a - g.y).abs().total_cmp(&(b - g.y).abs()))
    }

    fn draw(&self, document: &Document, page: &Page, plan: &Plan) -> Result<Vec<Op>, ErrorBody> {
        let styles = &self.target.sheet.styles;
        let mut ops = vec![Op::new("q", vec![]), Op::new("BT", vec![])];
        let mut bars = vec![];
        for row in &plan.new {
            let starts = row.units.iter().skip(1).filter(|(u, _)| !u.glued).map(|u| u.1).collect::<Vec<_>>();
            // Rows put back as the source had them may have gaps the page reader takes for none without a space.
            let parted = |g: &Glyph, end: f64| g.x[0] - end > g.size * WORD_GAP * 0.99 || g.x[0] > end && starts.iter().any(|x| (x - g.x[0]).abs() < 1e-6);
            let (drawn, glyphs): (Vec<_>, Vec<_>) = self.glyphs(row).into_iter().partition(|g| g.rule.is_some());
            bars.extend(drawn);
            let mut i = 0;
            while i < glyphs.len() {
                let head = &glyphs[i];
                let style = &styles[head.style];
                let name = std::str::from_utf8(&style.font).map_err(|_| unsupported())?;
                let metrics = metrics(document, page, name)?;
                // The code this font draws a space with, so other programs copy the words apart.
                let space = self
                    .target
                    .sheet
                    .glyphs
                    .iter()
                    .find(|g| g.text == " " && styles[g.style].font == style.font)
                    .map(|g| g.bytes.clone());
                let (mut items, mut pen): (Vec<Object>, f64) = (vec![], head.x[0]);
                let unit = style.scale[0] * style.size / 1000.;
                let mut end: Option<f64> = None;
                while let Some(g) = glyphs.get(i)
                    && g.style == head.style
                    && (g.y - head.y).abs() < 1e-6
                {
                    if end.is_some_and(|e| parted(g, e))
                        && let Some(space) = &space
                    {
                        items.push(crate::partial::string(space.clone()));
                        pen += advance(&metrics, space, style);
                    }
                    let off = g.x[0] - pen;
                    if off.abs() > 1e-4 {
                        items.push(num(-off / unit));
                        pen = g.x[0];
                    }
                    match items.last_mut() {
                        Some(Object::String(s)) => s.bytes.extend(&g.bytes),
                        _ => items.push(crate::partial::string(g.bytes.clone())),
                    }
                    pen += advance(&metrics, &g.bytes, style);
                    end = Some(g.x[1]);
                    i += 1;
                }
                // A space before a change of font or spacing belongs to the word in front of it, as the
                // source has it; a bare gap there would not read back as the same words.
                if let (Some(next), Some(end), Some(space)) = (glyphs.get(i), end, &space)
                    && parted(next, end)
                    && let Some(Object::String(s)) = items.last_mut()
                {
                    s.bytes.extend(space);
                }
                ops.push(crate::partial::font_op(&style.font, style.size));
                ops.extend(if style.fill.is_empty() {
                    vec![Op::new("g", vec![num(0.)])]
                } else {
                    style.fill.clone()
                });
                ops.push(Op::new("Tc", vec![num(style.tc)]));
                ops.push(Op::new("Tz", vec![num(style.h_scale * 100.)]));
                ops.push(Op::new("Ts", vec![num(style.rise)]));
                ops.push(Op::new(
                    "Tm",
                    [style.scale[0] / style.h_scale, 0., 0., style.scale[1], head.x[0], head.y - head.rise]
                        .map(num)
                        .into(),
                ));
                ops.push(Op::new("TJ", vec![Object::Array(items)]));
            }
        }
        ops.extend([Op::new("ET", vec![]), Op::new("Q", vec![])]);
        bars.extend(self.underlines(plan));
        for bar in &bars {
            let rule = &self.target.sheet.rules[bar.rule.ok_or_else(unsupported)?];
            let nums = |name: &str, n: &[f64]| Op::new(name, n.iter().copied().map(num).collect());
            ops.push(Op::new("q", vec![]));
            ops.extend(if rule.paint.is_empty() {
                vec![nums(if rule.line { "G" } else { "g" }, &[0.])]
            } else {
                rule.paint.clone()
            });
            ops.extend(if rule.line {
                vec![
                    Op::new("d", vec![Object::Array(vec![]), num(0.)]),
                    nums("J", &[0.]),
                    nums("w", &[rule.thick]),
                    nums("m", &[bar.x[0], bar.y]),
                    nums("l", &[bar.x[1], bar.y]),
                    Op::new("S", vec![]),
                ]
            } else {
                vec![
                    nums("re", &[bar.x[0], bar.y - rule.thick / 2., bar.x[1] - bar.x[0], rule.thick]),
                    Op::new("f", vec![]),
                ]
            });
            ops.push(Op::new("Q", vec![]));
        }
        Ok(ops)
    }

    /// Where the units of `of` stand in the new rows: a row's baseline and its stretch of them.
    fn stretches(&self, plan: &Plan, of: &std::ops::Range<usize>) -> Vec<(f64, [f64; 2])> {
        let mut out = vec![];
        for row in &plan.new {
            let x = row
                .units
                .iter()
                .filter(|(u, _)| u.place.is_some_and(|p| of.contains(&p)))
                .fold([f64::MAX, f64::MIN], |x, (u, at)| [x[0].min(*at), x[1].max(at + u.width())]);
            if x[0] < x[1] {
                out.push((row.y, x));
            }
        }
        out
    }
    /// The underlines of the rewritten rows at their new places.
    fn underlines(&self, plan: &Plan) -> Vec<Glyph> {
        let t = &self.target;
        let mut out = vec![];
        for stroke in self.struck(plan) {
            let bar = t.sheet.glyphs.iter().find(|g| g.rule == Some(stroke.bars[0]));
            for (y, x) in self.stretches(plan, &stroke.units) {
                let mut offsets = stroke.out;
                if stroke.partial.iter().any(|p| *p) {
                    if let Some(row) = plan.new.iter().find(|r| r.y == y) {
                        for (i, bound) in [stroke.units.start, stroke.units.end - 1].into_iter().enumerate() {
                            if !row.units.iter().any(|(u, _)| u.place == Some(bound)) {
                                offsets[i] = 0.;
                            }
                        }
                    }
                }
                out.extend(bar.map(|bar| Glyph {
                    x: [x[0] - offsets[0], x[1] + offsets[1]],
                    y: y - stroke.drop,
                    ..bar.clone()
                }));
            }
        }
        out
    }
    fn struck<'a>(&'a self, plan: &'a Plan) -> impl Iterator<Item = &'a Stroke> {
        let t = &self.target;
        t.strokes.iter().filter(|s| {
            plan.old.iter().any(|j| t.lines[*j].units.contains(&s.units.start))
        })
    }
    /// The links of the page after the edit: which entry of the list goes to which areas.
    fn links(&self, document: &Document, page: &Page, plan: &Plan) -> Result<Vec<(usize, Vec<[f64; 4]>)>, ErrorBody> {
        let t = &self.target;
        let mut out = vec![];
        for (n, _, area) in links_of(document, page)? {
            // The words it lies on, by their middles. Links over several rows keep one area.
            let on = t
                .lines
                .iter()
                .filter(|l| (area[1]..area[3]).contains(&(l.y + t.size * 0.25)))
                .map(|l| {
                    let inside = l.units.clone().filter(|n| {
                        let u = &t.units[*n];
                        (area[0]..area[2]).contains(&(u.start() + u.width() / 2.))
                    });
                    (l, inside.collect::<Vec<_>>())
                })
                .filter(|(_, units)| !units.is_empty())
                .collect::<Vec<_>>();
            let [(line, units)] = on.as_slice() else {
                continue;
            };
            if !plan.old.iter().any(|j| std::ptr::eq(&t.lines[*j], *line)) {
                continue;
            }
            let (first, last) = (&t.units[units[0]], &t.units[units[units.len() - 1]]);
            let ends = [first.start() - area[0], area[2] - last.start() - last.width()];
            let places = self
                .stretches(plan, &(units[0]..units[units.len() - 1] + 1))
                .into_iter()
                .map(|(y, x)| [x[0] - ends[0], area[1] + y - line.y, x[1] + ends[1], area[3] + y - line.y])
                .collect::<Vec<_>>();
            if !places.is_empty() {
                out.push((n, places));
            }
        }
        Ok(out)
    }
    /// The page's annotations with the links at their new places: the changed entries, then the
    /// second areas of links that now run over two rows.
    fn relinked(
        &self,
        document: &Document,
        page: &Page,
        plan: &Plan,
    ) -> Result<(Vec<(usize, Dict)>, Vec<Dict>), ErrorBody> {
        let entries = crate::annotations::entries(document, page)?;
        let (mut moved, mut added) = (vec![], vec![]);
        for (n, places) in self.links(document, page, plan)? {
            let link = crate::annotations::dict_for(document, &entries[n])?;
            for (i, r) in places.iter().enumerate() {
                let mut link = placed_link(&link, *r);
                if i == 0 {
                    moved.push((n, link));
                } else {
                    // Names and structure numbers are unique to the first one.
                    for key in [b"NM".as_slice(), b"StructParent", b"AP"] {
                        link.remove(key);
                    }
                    added.push(link);
                }
            }
        }
        Ok((moved, added))
    }

    /// The shows that draw the source rows in `plan`, which nothing else may share.
    fn shows(&self, plan: &Plan) -> Result<std::collections::BTreeSet<usize>, ErrorBody> {
        let t = &self.target;
        // A list marker is written again with the first row when the format moves it.
        let marker: &[Unit] = if self.format.is_some() { &t.marker } else { &[] };
        let mine = |g: &Glyph| {
            marker.iter().any(|u| u.glyphs.iter().any(|o| o.show == g.show && o.x == g.x && o.y == g.y)) ||
            plan.old.iter().any(|j| {
                let l = &t.lines[*j];
                g.x[0] >= l.x[0] - 0.01
                    && g.x[1] <= l.x[1] + 0.01
                    && t.units[l.units.clone()].iter().any(|u| {
                        u.glyphs
                            .iter()
                            .any(|o| o.show == g.show && o.x == g.x && o.y == g.y)
                    })
            })
        };
        let mut set = plan
            .old
            .iter()
            .flat_map(|j| &t.units[t.lines[*j].units.clone()])
            .chain(marker)
            .flat_map(|u| u.glyphs.iter().map(|g| g.show))
            .collect::<std::collections::BTreeSet<_>>();
        // Spaces drawn on their own would stay behind, in the middle of a moved word.
        let mut spaces = std::collections::BTreeMap::<usize, bool>::new();
        for g in &t.sheet.glyphs {
            let here = g.blank()
                && plan.old.iter().map(|j| &t.lines[*j]).any(|l| {
                    (g.y - l.y).abs() < t.size * 0.1
                        && g.x[0] >= l.x[0] - 0.01
                        && g.x[0] <= l.x[1] + t.size
                });
            *spaces.entry(g.show).or_insert(true) &= here;
        }
        set.extend(spaces.into_iter().filter(|s| s.1 && !t.sheet.fixed[s.0]).map(|s| s.0));
        // Where one operator also draws text that stays, a wide gap inside a row is a cell boundary of a
        // table, and the paragraph read across it is not one.
        let operator = |n: usize| t.sheet.shows.get(n).map(|s| s.index);
        let stays = t.sheet.glyphs.iter()
            .filter(|g| g.rule.is_none() && !g.blank() && !set.contains(&g.show))
            .filter_map(|g| operator(g.show))
            .collect::<std::collections::BTreeSet<_>>();
        if plan.old.iter().map(|j| &t.lines[*j]).any(|l| {
            let mut own = std::collections::BTreeMap::new();
            t.units[l.units.clone()].iter().flat_map(|u| &u.glyphs).filter(|g| g.rule.is_none() && !g.blank()).any(|g| {
                operator(g.show).filter(|o| stays.contains(o)).is_some_and(|o| *own.entry(o).or_insert(g.show) != g.show)
            })
        }) {
            return Err(unsupported());
        }
        if t.sheet
            .glyphs
            .iter()
            .any(|g| set.contains(&g.show) && !g.blank() && !mine(g))
        {
            return Err(unsupported());
        }
        set.extend(self.struck(plan).flat_map(|s| s.bars.iter().map(|n| t.sheet.shows.len() + n)));
        if t.sheet.rules.iter().enumerate().any(|(i, r)| {
            !set.contains(&(t.sheet.shows.len() + i))
                // A formula's bar moves with its unit; reflow writes it in the same form as an underline.
                && !t.units.iter().flat_map(|u| &u.glyphs).any(|g| g.rule == Some(i))
                && sim_style::styled_bar(&t.sheet.ops, &r.ops).is_some()
                && plan.old.iter().map(|j| &t.lines[*j]).any(|l| {
                    r.x[0] < l.x[1] && r.x[1] > l.x[0] && (r.y - l.y).abs() < t.size * 0.6
                })
        }) {
            return Err(refused("paragraph_underline_unsupported", "The underline cannot be linked to the edited letters safely."));
        }
        Ok(set)
    }
}
fn joined(units: &[Unit]) -> Vec<Glyph> {
    let mut out: Vec<Glyph> = vec![];
    for (n, unit) in units.iter().enumerate() {
        let mut part = if units.get(n + 1).is_some_and(|u| !u.compound) { unit.clone().joined() } else { unit.clone() };
        // Typed words take their model from letters; a symbol that has no text is no model.
        part.glyphs.retain(|g| !g.opaque());
        let shift = out.last().map_or(0., |g| g.x[1] - part.start());
        let drop = out
            .first()
            .zip(part.glyphs.first())
            .map_or(0., |(a, b)| a.y - b.y);
        out.extend(part.glyphs.into_iter().map(|mut g| {
            g.x = g.x.map(|v| v + shift);
            g.y += drop;
            g
        }));
    }
    out
}
/// The fonts of one page while one text is set in them: each is read once, however many letters are typed.
/// It borrows the document, so it cannot outlive a change to a font.
struct Fonts<'a> {
    document: &'a Document,
    page: &'a Page,
    read: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<pdfcraft_fonts::pdf::Metrics>>>,
    /// The code of each letter proved to be drawn, by font.
    proved: std::cell::RefCell<std::collections::HashMap<(String, char), Vec<u8>>>,
}
impl<'a> Fonts<'a> {
    fn new(document: &'a Document, page: &'a Page) -> Self {
        Self { document, page, read: Default::default(), proved: Default::default() }
    }
    fn metrics(&self, name: &str) -> Result<std::rc::Rc<pdfcraft_fonts::pdf::Metrics>, ErrorBody> {
        if let Some(found) = self.read.borrow().get(name) {
            return Ok(found.clone());
        }
        let found = std::rc::Rc::new(metrics(self.document, self.page, name)?);
        self.read.borrow_mut().insert(name.to_owned(), found.clone());
        Ok(found)
    }
    /// The code of `c` in the font, once it is proved that the font draws it.
    fn code(&self, name: &str, c: char) -> Result<Vec<u8>, ErrorBody> {
        let key = (name.to_owned(), c);
        if let Some(found) = self.proved.borrow().get(&key) {
            return Ok(found.clone());
        }
        let mut buffer = [0; 4];
        let text: &str = c.encode_utf8(&mut buffer);
        let bytes = fallback::prove(self.document, self.page, name, text)?.encode(text).ok_or_else(unsupported)?;
        self.proved.borrow_mut().insert(key, bytes.clone());
        Ok(bytes)
    }
}
fn metrics(
    document: &Document,
    page: &Page,
    name: &str,
) -> Result<pdfcraft_fonts::pdf::Metrics, ErrorBody> {
    let font = fallback::font_dict(document, page, name)?;
    Ok(pdfcraft_fonts::pdf::Metrics::from_dict(document, &font))
}
/// How far `bytes` move the pen on the page, without word spacing.
fn advance(metrics: &pdfcraft_fonts::pdf::Metrics, bytes: &[u8], style: &Style) -> f64 {
    metrics
        .codes(bytes)
        .into_iter()
        .map(|(code, _)| metrics.width(code) * style.size + style.tc)
        .sum::<f64>()
        * style.scale[0]
}
/// The same without the letter spacing.
fn plain(metrics: &pdfcraft_fonts::pdf::Metrics, bytes: &[u8], style: &Style) -> f64 {
    let letters = metrics.codes(bytes).len() as f64;
    advance(metrics, bytes, style) - letters * style.tc * style.scale[0]
}
/// The baseline of the printed row each of `lines` belongs to: its own, unless the row reader attaches
/// it to another row (the limits and numerator of a displayed formula sit beside the line above).
pub(crate) fn home_rows(
    document: &Document,
    page: &Page,
    lines: &[pdfcraft_edit::text::TextLine],
    control: Option<&ExecutionControl>,
) -> Result<Vec<f64>, ErrorBody> {
    let own = || lines.iter().map(|l| l.baseline()[1]).collect::<Vec<_>>();
    let sheet = sheet(document, page, control)?;
    let rows = rows(&sheet);
    let mut home = own();
    for (l, y) in lines.iter().zip(home.iter_mut()) {
        let owner = rows.iter().find(|row| {
            row.glyphs.iter().any(|i| {
                let g = &sheet.glyphs[*i];
                (g.y - l.baseline()[1]).abs() < l.size * 0.1
                    && (g.x[0] + g.x[1]) / 2. > l.rect[0]
                    && (g.x[0] + g.x[1]) / 2. < l.rect[2]
            })
        });
        if let Some(row) = owner {
            *y = row.y;
        }
    }
    Ok(home)
}
/// The links of a page: their places in its list of annotations, and their click areas.
pub(crate) fn links_of(document: &Document, page: &Page) -> Result<Vec<(usize, Dict, [f64; 4])>, ErrorBody> {
    let mut out = vec![];
    for (n, entry) in crate::annotations::entries(document, page)?.iter().enumerate() {
        let link = crate::annotations::dict_for(document, entry)?;
        if link.name(b"Subtype") != Some(b"Link") {
            continue;
        }
        let Some(area) = link.get(b"Rect").map(|r| document.resolve(r)) else {
            continue;
        };
        let Object::Array(area) = &*area else {
            continue;
        };
        let v = area.iter().filter_map(|n| document.resolve(n).as_f64()).collect::<Vec<_>>();
        if let &[a, b, c, d] = v.as_slice() {
            out.push((n, link, [a.min(c), b.min(d), a.max(c), b.max(d)]));
        }
    }
    Ok(out)
}
/// The link with its click area at `r`.
pub(crate) fn placed_link(link: &Dict, r: [f64; 4]) -> Dict {
    let mut link = link.clone();
    link.set(b"Rect".to_vec(), Object::Array(r.map(num).into()));
    if link.get(b"QuadPoints").is_some() {
        let quad = [r[0], r[3], r[2], r[3], r[0], r[1], r[2], r[1]];
        link.set(b"QuadPoints".to_vec(), Object::Array(quad.map(num).into()));
    }
    link
}
/// Writes links back to the page's list; the numbers of the objects changed, the page's included.
pub(crate) fn relink(
    document: &mut Document,
    page: &Page,
    moved: Vec<(usize, Dict)>,
    added: Vec<Dict>,
) -> Result<std::collections::BTreeSet<u32>, ErrorBody> {
    let mut objects = std::collections::BTreeSet::from([page.obj.num]);
    if moved.is_empty() && added.is_empty() {
        return Ok(objects);
    }
    let mut entries = crate::annotations::entries(document, page)?;
    let mut listed = !added.is_empty();
    for (n, link) in moved {
        if let Some(reference) = entries[n].as_ref() {
            objects.insert(reference.num);
            document.update_dict(reference, |d| *d = link).map_err(|_| unsupported())?;
        } else {
            entries[n] = Object::Dict(link);
            listed = true;
        }
    }
    for link in added {
        entries.push(Object::Ref(document.add(Object::Dict(link))));
    }
    if listed {
        document
            .update_dict(page.obj, |d| d.set(b"Annots".to_vec(), Object::Array(entries)))
            .map_err(|_| unsupported())?;
    }
    Ok(objects)
}
/// Links went with their words; every other annotation is as it was.
pub(crate) fn links_kept(
    before: (&Document, &Page),
    after: (&Document, &Page),
    moved: Vec<(usize, Dict)>,
    added: Vec<Dict>,
) -> Result<(), ErrorBody> {
    let of = |(d, page): (&Document, &Page)| {
        let entries = crate::annotations::entries(d, page)?;
        entries.iter().map(|e| crate::annotations::dict_for(d, e)).collect::<Result<Vec<_>, _>>()
    };
    let (mut expected, now) = (of(before)?, of(after)?);
    for (n, link) in moved {
        expected[n] = link;
    }
    expected.extend(added);
    if expected.len() != now.len()
        || expected.into_iter().zip(now).any(|(e, n)| !crate::subset_extend::same_dict(e, n))
    {
        return Err(failure("text_links", "The links of the page did not read back exactly."));
    }
    Ok(())
}
fn hits(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && a[2] > b[0] && a[1] < b[3] && a[3] > b[1]
}
/// The page drawn from its staged content: width, height and pixels.
pub(crate) fn raster(document: &Document, page: usize) -> Result<(u32, u32, Vec<u8>), ErrorBody> {
    let written = pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default())
        .map_err(|_| unsupported())?;
    let document = Document::open(std::sync::Arc::new(written)).map_err(|_| unsupported())?;
    crate::text_edit::rgba(&document, page)
}
/// The page's content with the shows and bars `gone` names taken out, and `extra` edits made.
fn emptied(sheet: &Sheet, gone: &dyn Fn(usize) -> bool, extra: Vec<(std::ops::Range<usize>, Vec<u8>)>) -> Result<Vec<Vec<u8>>, ErrorBody> {
    let shown = sheet.shows.len();
    let mut edits = extra;
    // An empty advance in its place: whatever follows in the text object stays where it is.
    // What the operator draws for other shows keeps its codes and its place.
    let mut operators = std::collections::BTreeMap::<usize, Vec<usize>>::new();
    for (n, show) in sheet.shows.iter().enumerate() {
        operators.entry(show.index).or_default().push(n);
    }
    for of in operators.values().filter(|of| of.iter().any(|n| gone(*n))) {
        let show = &sheet.shows[of[0]];
        let (Some(parts), Some((_, size))) = (&show.parts, &show.font) else {
            continue;
        };
        let unit = 1000. / (size * show.spacing.2);
        let (mut items, mut pen): (Vec<Object>, f64) = (vec![], 0.);
        if of.iter().any(|n| !gone(*n)) {
            for (k, (code, _, x0, x1)) in parts.glyphs().into_iter().enumerate() {
                if of.iter().any(|n| gone(*n) && sheet.held[*n].contains(&k)) {
                    continue;
                }
                if (x0 - pen).abs() > 1e-6 {
                    items.push(num(-(x0 - pen) * unit));
                }
                match items.last_mut() {
                    Some(Object::String(s)) => s.bytes.extend(&code),
                    _ => items.push(crate::partial::string(code)),
                }
                pen = x1;
            }
        }
        items.push(num(-(parts.total_advance() - pen) * unit));
        let mut bytes = vec![b' '];
        bytes.extend(serialize_ops(&[Op::new("TJ", vec![Object::Array(items)])]));
        bytes.push(b' ');
        edits.push((sheet.ops[show.index].span.clone(), bytes));
    }
    for (_, rule) in sheet.rules.iter().enumerate().filter(|(n, _)| gone(shown + n)) {
        edits.extend(sheet.ops[rule.ops.clone()].iter().map(|op| (op.span.clone(), b" ".to_vec())));
    }
    edits.sort_by_key(|e: &(std::ops::Range<usize>, Vec<u8>)| e.0.start);
    Ok(sheet.pieces.splice(edits))
}

/// Whether the page shows one plain colour in `region` (displayed space).
pub(crate) fn one_colour((w, h, bytes): &(u32, u32, Vec<u8>), region: [f64; 4]) -> bool {
    let mut colour: Option<&[u8]> = None;
    (region[1].floor().max(0.) as usize..region[3].ceil().min(*h as f64) as usize).all(|y| {
        (region[0].floor().max(0.) as usize..region[2].ceil().min(*w as f64) as usize).all(|x| {
            let at = (y * *w as usize + x) * 4;
            let pixel = &bytes[at..at + 4];
            *colour.get_or_insert(pixel) == pixel
        })
    })
}

impl Mutation for FlowMutation {
    fn label(&self) -> &str {
        "text.reflow"
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let t = &self.target;
        let mut page = self.page(document)?;
        let plan = match self.plan_own(document, &page) {
            Err(e) if self.lacks(&e) => {
                self.widen(document)?;
                page = self.page(document)?;
                self.plan_own(document, &page)?
            }
            planned => planned?,
        };
        let Some(plan) = plan else {
            return Ok(None);
        };
        let set = self.shows(&plan)?;
        let shown = t.sheet.shows.len();
        if set.iter().any(|n| {
            let ext = match t.sheet.shows.get(*n) {
                Some(show) => &show.ext,
                None => &t.sheet.rules[*n - shown].ext,
            };
            blended(document, &page, ext)
        }) {
            return Err(unsupported());
        }
        let wide = |row: &Placed| {
            let end = row.units.iter().map(|(u, x)| x + u.width()).fold(f64::MIN, f64::max);
            [row.units.first().map_or(0., |u| u.1), end]
        };
        let rects = plan
            .new
            .iter()
            .map(|r| band(wide(r), r.y, t.size))
            .chain(self.tall(&plan))
            .collect::<Vec<_>>();
        let crop = page.crop(document);
        if rects
            .iter()
            .any(|r| r[0] < crop[0] || r[1] < crop[1] || r[2] > crop[2] || r[3] > crop[3])
        {
            return Err(refused(
                "paragraph_page_bounds",
                "The paragraph would extend beyond the page crop.",
            ));
        }
        // Whatever stands in the middle of a new row, or where one of its letters is drawn.
        // A row the paragraph did not have must not land against what is below it. Once that has moved down, the
        // row has the gap the old last row had.
        let end = t.lines[t.lines.len() - 1].y;
        let added = |y: f64| !self.room_made && y < end - if self.fit.is_some() { 0.5 } else { t.size * 0.5 };
        // Nor closer to the next text than the paragraph's own rows stand.
        let closest = (t.leading * 0.95).max(t.size * 0.9);
        // What an added row may not stand against is anything in its column, also beside a short row.
        let [left, right] = t.lines.iter().fold([f64::MAX, f64::MIN], |a, l| [a[0].min(l.x[0]), a[1].max(l.x[1])]);
        let drawn = plan
            .new
            .iter()
            .map(|r| {
                let mut row = band(wide(r), r.y, t.size);
                // A lone row that grows keeps a little room before whatever stands beside it.
                if t.lines.len() == 1 && row[2] > t.lines[0].x[1] + 0.5 {
                    row[2] += t.size * 0.15;
                }
                if t.lines.len() == 1 && row[0] < t.lines[0].x[0] - 0.5 {
                    row[0] -= t.size * 0.15;
                }
                if added(r.y) {
                    (row[0], row[2]) = (row[0].min(left), row[2].max(right));
                }
                (row, self.glyphs(r), added(r.y))
            })
            .collect::<Vec<_>>();
        // A bar that touches the old letters is drawn with them: rows set closer would only leave it behind.
        let left_behind = |ink: [f64; 4]| plan.old.iter()
            .flat_map(|j| t.lines[*j].units.clone().map(move |n| (&t.lines[*j], &t.units[n])))
            .flat_map(|(l, u)| u.glyphs.iter().map(move |o| (l, o)))
            .any(|(l, o)| {
                // The band `strokes` looks for underlines in, also under letters that do not reach down to the bar.
                // A bar longer than the row is a separator and stays where it is.
                let near = self.fit.is_some() && ink[0] > l.x[0] - t.size * 0.35 && ink[2] < l.x[1] + t.size * 0.35
                    && hits([o.x[0], l.y - t.size * 0.35, o.x[1], l.y + t.size * 0.42], ink);
                o.rule.is_none() && !o.blank() && (near || hits(o.rect(), ink))
            });
        if let Some(g) = t.sheet.glyphs.iter().find(|g| {
            let ink = g.rect();
            !g.blank()
                && !set.contains(&g.show)
                && (g.rule.is_some() && left_behind(ink) || drawn.iter().any(|(row, new, added)| {
                    let core = [row[0], row[1] + t.size * 0.2, row[2], row[1] + t.size * 0.7];
                    // Text of this size whose baseline is less than a row under an added one.
                    let base = row[1] + t.size * 0.25;
                    let near = *added && g.size > t.size * 0.8 && g.y < base && g.y > base - closest
                        && ink[0] < row[2] && ink[2] > row[0];
                    // A rule an added row would jump over or sit on: it would no longer part what it parted.
                    let crossed = *added && g.rule.is_some()
                        && hits([row[0], row[1] - t.size * 0.2, row[2], end - t.size * 0.25], ink);
                    crossed || near || hits(core, ink) || new.iter().any(|n| !n.blank() && hits(n.rect(), ink))
                }))
        }) {
            let what = if g.rule.is_some() {
                obstacle("graphics", "A line is drawn with this text and would not move with it; nothing was changed.")
            } else {
                obstacle("text", "The paragraph would overlap other text.")
            };
            return Err(what.detail("at", json!(t.displayed(document, g.rect())?)));
        }
        // The rows as drawn, not their column: a clip may be narrower than the room the column has on the page.
        let drawn = t.lines.iter().map(|l| [l.x[0], l.y - t.size * 0.25, l.x[1], l.y + t.size * 0.9]);
        let own = drawn.reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]).ok_or_else(unsupported)?;
        for rect in &rects {
            crate::text_edit::stays_in_clips(document, &page, own, *rect)?;
        }
        check(control)?;
        let without = |gone: &dyn Fn(usize) -> bool, extra: Vec<(std::ops::Range<usize>, Vec<u8>)>| {
            // A row that must go has to be rewritable.
            if set.iter().any(|n| gone(*n) && t.sheet.shows.get(*n).is_some_and(|s| s.parts.is_none() || s.font.is_none())) {
                return Err(unsupported());
            }
            emptied(&t.sheet, gone, extra)
        };
                let put = |document: &mut Document, streams: Vec<Vec<u8>>| {
            let contents = streams
                .iter()
                .map(|b| Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), b)))))
                .collect();
            document
                .update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(contents)))
                .map_err(|_| unsupported())
        };
        // Boxes, pictures and text that cannot be read do not move with the words, so there must be
        // none here. Readable text and thin bars nearby were measured above.
        let mut cleared = document.clone();
        put(&mut cleared, without(&|n| set.contains(&n) || !t.sheet.fixed[n], vec![])?)?;
        let blank = raster(&cleared, t.page)?;
        // Where a list marker stood is cleared with the row it leads.
        let marker_at = (self.format.is_some() && !t.marker.is_empty())
            .then(|| {
                let tall = t.marker.iter().flat_map(|u| &u.glyphs).map(|g| g.size).fold(t.size, f64::max);
                band([t.marker[0].start(), t.marker.iter().map(|u| u.start() + u.width()).fold(f64::MIN, f64::max)], t.lines[0].y, tall)
            });
        let source = plan.old.iter().map(|j| band(t.lines[*j].x, t.lines[*j].y, t.size)).chain(marker_at);
        let regions = rects.iter().copied().chain(source).collect::<Vec<_>>();
        // The first place that is not one plain colour in the page without this text, in displayed space.
        let uneven = |blank: &(u32, u32, Vec<u8>)| -> Result<Option<[f64; 4]>, ErrorBody> {
            for rect in &regions {
                check(control)?;
                let rect = t.displayed(document, [rect[0], rect[1] + t.size * 0.05, rect[2], rect[3] - t.size * 0.05])?;
                if !one_colour(blank, rect) {
                    return Ok(Some(rect));
                }
            }
            Ok(None)
        };
        let mut extra = vec![];
        let mut backed = None;
        if let Some(at) = uneven(&blank)? {
            let graphics = |what: &str| {
                obstacle("graphics", what).detail("at", json!(at))
            };
            let plain = "Graphics, an underline or a picture is drawn with this text and would not move with it; nothing was changed.";
            // A box, picture or shading that covers every place the rows stand or will stand is a background: the
            // rows are written over it (or under what was painted over them), and it is drawn as it was.
            let area = regions.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, r| {
                [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])]
            });
            // Every operator of the paragraph, not only the rows that are written again.
            let whole = t.units.iter().flat_map(|u| &u.glyphs).map(|g| g.show).chain(set.iter().copied());
            let own = whole
                .map(|n| match t.sheet.rules.get(n.wrapping_sub(shown)) {
                    Some(rule) => (rule.ops.start, rule.ops.end.saturating_sub(1).max(rule.ops.start)),
                    None => (t.sheet.shows[n].index, t.sheet.shows[n].index),
                })
                .fold((usize::MAX, 0), |a, b| (a.0.min(b.0), a.1.max(b.1)));
            let Some(back) = crate::below::backdrop(document, &page, &t.sheet.ops, own, area, t.size).filter(|b| !b.covers.is_empty() || b.edge.is_some()) else {
                return Err(graphics(plain));
            };
            if let Some(edge) = back.edge {
                // shortcut: a box that ends inside the rows is refused; moving it with the text would need its owner known.
                return Err(graphics("A box or picture behind this text ends inside the room the rows need and would not move with it; nothing was changed.")
                    .detail("background", json!("ends_inside"))
                    .detail("ends", json!(t.displayed(document, edge)?)));
            }
            if back.tangled {
                return Err(graphics("A box or picture is drawn between the lines of this paragraph, so the new rows could not keep their place in front of or behind it; nothing was changed.")
                    .detail("background", json!("between_rows")));
            }
            let erase = back
                .covers
                .iter()
                .flat_map(|(a, b)| &t.sheet.ops[*a..=*b])
                .filter(|op| matches!(op.op.as_slice(), b"m" | b"l" | b"c" | b"v" | b"y" | b"re" | b"h" | b"f" | b"F" | b"f*" | b"Do" | b"sh"))
                .map(|op| (op.span.clone(), b" ".to_vec()))
                .collect::<Vec<_>>();
            let mut bare = document.clone();
            put(&mut bare, without(&|n| set.contains(&n) || !t.sheet.fixed[n], erase)?)?;
            if let Some(at) = uneven(&raster(&bare, t.page)?)? {
                return Err(obstacle("graphics", plain).detail("at", json!(at)));
            }
            backed = Some(back.before);
        }
        let drawn = serialize_ops(&self.draw(document, &page, &plan)?);
        let mut streams = vec![b"q\n".to_vec()];
        match backed.flatten().and_then(|n| t.sheet.ops.get(n)) {
            // What was painted over the old rows stays over the new ones: they go in just before it, at the page's own
            // level, and the rows draw inside their own `q ... Q`.
            Some(over) => {
                extra.push((over.span.start..over.span.start, drawn));
                streams.extend(without(&|n| set.contains(&n), extra)?);
                streams.push(b"\nQ\n".to_vec());
            }
            None => {
                streams.extend(without(&|n| set.contains(&n), extra)?);
                streams.push([b"\nQ\n".as_slice(), &drawn].concat());
            }
        }
        *self.backed.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = backed;
        // The new places are worked out on the page as it was.
        let (moved, added) = self.relinked(document, &page, &plan)?;
        put(document, streams)?;
        // The record describes the rows' text, which begins after a list marker.
        self.remember(document, &page, &plan, |r| {
            let w = wide(r);
            if r.lead > 0 { [r.units[r.lead].1, w[1]] } else { w }
        })?;
        let objects = relink(document, &page, moved, added)?;
        check(control)?;
        let mut fields = Map::from_iter([
            ("fallback".into(), self.offered()),
            (
                "reason".into(),
                json!("Paragraph rewritten from the changed line; the other lines are as they were."),
            ),
            ("block_id".into(), Value::Null),
            ("lines".into(), json!(plan.rows)),
        ]);
        if let Some([size, rows, _]) = plan.fit.filter(|_| self.fit.is_some()) {
            fields.insert("fitted".into(), json!({"text": size, "rows": rows}));
        }
        if self.preview {
            let bottom = plan.new.iter().map(|r| r.y).fold(t.lines[t.lines.len() - 1].y, f64::min);
            let mut frame = self.frame();
            frame[1] = bottom - t.size * 0.25;
            if t.lines.len() == 1 || self.format.is_some() {
                let (lo, hi) = if t.lines.len() == 1 { (t.lines[0].x[0], t.lines[0].x[1]) } else { (frame[0], frame[2]) };
                frame[0] = plan.new.iter().map(|r| wide(r)[0]).fold(lo, f64::min);
                frame[2] = plan.new.iter().map(|r| wide(r)[1]).fold(hi, f64::max);
            }
            if self.format.is_some() {
                frame[3] = plan.new.iter().map(|r| r.y + t.size * 0.9).fold(frame[3], f64::max);
            }
            let width = t.right - t.left();
            let align = match &plan.fmt {
                Some((state, ..)) => state.align.name(),
                None if t.justified => "justify",
                None => t.anchor.name(),
            };
            fields.insert(
                "flow".into(),
                json!({"valid":true,"box":t.displayed(document, frame)?,"lines":plan.rows,"block":t.block,
                    "layout":{"width":width,"align":align,"size":t.size * self.enlarged(),"lines":plan.rows,"display_align":null},
                    "format":plan.fmt.as_ref().map(|(state, leading, marker)| t.format_json(state, *leading, marker.as_deref()))}),
            );
        }
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects,
                new_objects: true,
                pages: [t.page].into_iter().collect(),
                moves_text: true,
                ..Default::default()
            },
            fields,
        }))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let t = &self.target;
        let (mut a, b) = (self.page(before)?, self.page(after)?);
        let mut wide = None;
        if self.plan_own(before, &a).is_err_and(|e| self.lacks(&e)) {
            // The page with the same fonts installed is what everything else is compared with.
            let mut with = before.clone();
            self.widen(&mut with)?;
            let found = self.letters.get().map_or(&[][..], Vec::as_slice);
            let mut one = before.clone();
            for (n, x) in found.iter().enumerate() {
                let (was, page) = (one.clone(), self.page(&one)?);
                x.install(&mut one, &page)?;
                let now = if n + 1 == found.len() { after } else { &one };
                if !x.preserved(&was, &page, now, &self.page(now)?) {
                    return Err(failure("paragraph_page_attributes", "Adding letters to a font changed other font resources."));
                }
            }
            a = self.page(&with)?;
            wide = Some(with);
        }
        let before = wide.as_ref().unwrap_or(before);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for key in [b"Contents".as_slice(), b"Annots", MEMORY] {
            ad.remove(key);
            bd.remove(key);
        }
        if !crate::subset_extend::same_dict(ad, bd) {
            return Err(failure(
                "paragraph_page_attributes",
                "Paragraph editing changed unrelated page attributes.",
            ));
        }
        crate::text_edit::wrappers_kept(before, after, t.page)?;
        let Some(plan) = self.plan(before, &a)? else {
            return Err(unsupported());
        };
        let (moved, added) = self.relinked(before, &a, &plan)?;
        links_kept((before, &a), (after, &b), moved, added)?;
        let set = self.shows(&plan)?;
        // Everything else is drawn as it was, glyph for glyph.
        let new = sheet(after, &b, None)?;
        let added = plan.new.iter().flat_map(|r| self.glyphs(r)).chain(self.underlines(&plan)).collect::<Vec<_>>();
        // The installed letters can make runs readable that the page as it was does not give up: what is left alone is
        // read from the page with the same fonts, and must agree with the first reading wherever that had it.
        let widened = wide.is_some().then(|| sheet(before, &a, None)).transpose()?;
        let base = widened.as_ref().unwrap_or(&t.sheet);
        // The two readings may number shows and bars apart, so both go by the operator and the glyph a show begins at.
        let key = |of: &Sheet, n: usize| of.shows.get(n).map_or_else(|| (usize::MAX, n - of.shows.len()), |s| (s.index, of.held[n].start));
        let gone = set.iter().map(|n| key(&t.sheet, *n)).collect::<BTreeSet<_>>();
        let left = |of: &Sheet, g: &Glyph| !gone.contains(&key(of, g.show)) && !g.blank();
        if widened.is_some() {
            let read = t.sheet.shows.iter().filter(|s| s.at.is_some() && s.parts.is_some()).map(|s| s.index).collect::<BTreeSet<_>>();
            let first = t.sheet.glyphs.iter().filter(|g| left(&t.sheet, g));
            let again = base.glyphs.iter().filter(|g| left(base, g) && (g.rule.is_some() || read.contains(&key(base, g.show).0)));
            let seen = |of: &Sheet, g: &Glyph| (key(of, g.show), g.bytes.clone(), g.text.clone(), g.x, g.y);
            if !first.map(|g| seen(&t.sheet, g)).eq(again.map(|g| seen(base, g))) {
                return Err(failure("paragraph_readback", "Text beside the paragraph reads differently with the added letters."));
            }
        }
        let keep = base.glyphs.iter().filter(|g| left(base, g));
        // Rows written in front of what was painted over the old ones come before the glyphs drawn after that point.
        let backed = *self.backed.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let shown = base.shows.len();
        let at = |g: &Glyph| base.shows.get(g.show).map_or_else(|| base.rules[g.show - shown].ops.start, |s| s.index);
        let (early, late): (Vec<&Glyph>, Vec<&Glyph>) = keep.partition(|g| backed.flatten().is_none_or(|cut| at(g) < cut));
        let (bars, expected): (Vec<&Glyph>, Vec<&Glyph>) = early.into_iter().chain(&added).chain(late).partition(|g| g.rule.is_some());
        let (drawn, found): (Vec<&Glyph>, Vec<&Glyph>) =
            new.glyphs.iter().filter(|g| !g.blank()).partition(|g| g.rule.is_some());
        if bars.len() != drawn.len()
            || bars.iter().zip(&drawn).any(|(e, f)| {
                let of = |sheet: &Sheet, g: &Glyph| {
                    let rule = &sheet.rules[g.rule.unwrap_or_default()];
                    let paint = rule.paint.iter().map(|op| format!("{:?} {:?}", op.op, op.operands)).collect::<Vec<_>>();
                    (rule.line, paint)
                };
                let ((line, paint), (new_line, new_paint)) = (of(&t.sheet, e), of(&new, f));
                line != new_line
                    || paint != new_paint && !paint.is_empty()
                    || (e.size - f.size).abs() > 0.01
                    || (e.y - f.y).abs() > 0.05
                    || (0..2).any(|n| (e.x[n] - f.x[n]).abs() > 0.05)
            })
        {
            return Err(failure(
                "paragraph_readback",
                "The bars of the formulas did not read back exactly.",
            ));
        }
        // A glyph kept from the other reading names a style of that reading.
        let style = |g: &Glyph| if added.iter().any(|a| std::ptr::eq(a, g)) { &t.sheet.styles[g.style] } else { &base.styles[g.style] };
        if expected.len() != found.len()
            || expected.iter().zip(&found).any(|(e, f)| {
                let (p, q) = (style(e), &new.styles[f.style]);
                e.bytes != f.bytes
                    || e.text != f.text
                    || p.font != q.font
                    || (e.size - f.size).abs() > 0.01
                    || (e.rise - f.rise).abs() > 0.01
                    || (p.h_scale - q.h_scale).abs() > 0.0001
                    || !same_fill(&p.fill, &q.fill)
                    || (e.x[0] - f.x[0]).abs() > 0.05
                    || (e.y - f.y).abs() > 0.05
            })
        {
            return Err(failure(
                "paragraph_readback",
                "The rewritten paragraph did not read back exactly.",
            ));
        }
        // The page reader used everywhere else must find the same words on the new rows.
        let squash = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let formulas = t.formulas();
        // A reader line made only of glyphs this rewrite leaves alone (the limit of a display sum under a longer row)
        // is not part of the paragraph, however near its baseline.
        let leaned = std::cell::Cell::new(false);
        let untouched = |l: &pdfcraft_edit::text::TextLine| {
            let (y0, y1) = (l.rect[1].min(l.rect[3]) - 0.5, l.rect[1].max(l.rect[3]) + 0.5);
            let inside = t.sheet.glyphs.iter().filter(|g| {
                !g.blank() && g.rule.is_none() && !set.contains(&g.show) && l.rect[0] <= (g.x[0] + g.x[1]) / 2.
                    && (g.x[0] + g.x[1]) / 2. <= l.rect[2] && (y0..=y1).contains(&g.y)
            });
            !l.text.trim().is_empty() && squash(&inside.map(|g| g.text.as_str()).collect::<String>()) == squash(&l.text)
        };
        // What the glyphs of a row at `y` say, and what the reader finds there between `from` and `to`.
        // A large sign hangs from a point near the row above its own, where the reader may put it: `signs` of other rows are passed over.
        let read = |lines: &[pdfcraft_edit::text::TextLine], signs: &[(Glyph, f64)], glyphs: Vec<Glyph>, y: f64, from: f64, to: f64| {
            // Parts of fractions and roots have no one reading order and reach into the rows around
            // them, so there only the letters on the row itself are looked for. Where each glyph
            // is drawn was compared above.
            let want = glyphs.iter().filter(|g| !formulas || (g.y - y).abs() < t.size * 0.1);
            let want = squash(&want.map(|g| g.text.as_str()).collect::<String>());
            let mut parts = lines
                .iter()
                .filter(|l| {
                    let near = (l.baseline()[1] - y).abs() < t.size * 0.6 && l.rect[0] >= from && l.rect[0] <= to;
                    let foreign = near && untouched(l);
                    leaned.set(leaned.get() || foreign);
                    let hangs = signs.iter().any(|(g, own)| {
                        (own - y).abs() > 0.1 && squash(&l.text) == g.text && l.rect[0] <= (g.x[0] + g.x[1]) / 2. && (g.x[0] + g.x[1]) / 2. <= l.rect[2]
                    });
                    near && !foreign && !hangs
                })
                .collect::<Vec<_>>();
            parts.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
            let got = squash(&parts.iter().map(|l| l.text.as_str()).collect::<String>());
            (want, got)
        };
        // The reader's surplus (positive) or shortfall (negative) against the glyphs, letter by letter.
        let tally = |tally: &mut std::collections::BTreeMap<char, i64>, (want, got): &(String, String)| {
            for (text, sign) in [(got, 1), (want, -1)] {
                text.chars().for_each(|c| *tally.entry(c).or_default() += sign);
            }
        };
        let lines = crate::text_edit::source_lines(after, t.page)?;
        let large = |glyphs: Vec<Glyph>, y: f64| glyphs.into_iter().filter(|g| g.hung && !g.text.is_empty()).map(move |g| (g, y)).collect::<Vec<_>>();
        let signs = plan.new.iter().flat_map(|row| large(self.glyphs(row), row.y)).collect::<Vec<_>>();
        let mut unread = None;
        let mut drift = std::collections::BTreeMap::<char, i64>::new();
        for row in &plan.new {
            let from = row.units.first().map_or(0., |u| u.1) - 0.5;
            let to = row.units.last().map_or(0., |(u, x)| x + u.width());
            let seen = read(&lines, &signs, self.glyphs(row), row.y, from, to);
            tally(&mut drift, &seen);
            let (want, got) = seen;
            let found = if formulas {
                let mut rest = got.chars().collect::<Vec<_>>();
                want.chars().all(|c| {
                    rest.iter().position(|r| *r == c).map(|n| rest.swap_remove(n)).is_some()
                })
            } else {
                got == want
            };
            if !found && unread.is_none() {
                unread = Some(json!([want, got]));
            }
        }
        if unread.is_some() || leaned.get() {
            // Both allowances above trust glyphs and bars the rewrite leaves in place. A bar left where the
            // rows were or are, such as the one over a root whose sign moved, would be stranded.
            let spans = plan.old.iter().filter_map(|i| t.lines.get(*i)).map(|l| (l.y, l.x[0], l.x[1])).chain(
                plan.new.iter().map(|r| {
                    (r.y, r.units.first().map_or(0., |u| u.1), r.units.last().map_or(0., |(u, x)| x + u.width()))
                }),
            );
            let stranded = spans.into_iter().any(|(y, from, to)| {
                t.sheet.glyphs.iter().any(|g| {
                    g.rule.is_some()
                        && !set.contains(&g.show)
                        && g.x[1] > from
                        && g.x[0] < to
                        && g.y > y - t.size * 0.2
                        && g.y < y + t.size
                })
            });
            if stranded {
                return Err(failure(
                    "paragraph_readback",
                    "A bar beside the rewritten rows was not moved with them.",
                ));
            }
        }
        if let Some(read_as) = unread {
            // The reader may disagree with the glyphs the same way on the old page: it joins a page number to
            // a title, or drops the limits of a sum. Then the rewrite is right when the reader's disagreement
            // over the rewritten rows is exactly what it was over the rows they replace.
            let before_lines = crate::text_edit::source_lines(before, t.page)?;
            let mut was = std::collections::BTreeMap::<char, i64>::new();
            let signs = t.lines.iter().flat_map(|l| large(t.units[l.units.clone()].iter().flat_map(|u| u.glyphs.clone()).collect(), l.y)).collect::<Vec<_>>();
            for (n, line) in plan.old.iter().filter_map(|i| t.lines.get(*i).map(|l| (*i, l))) {
                // A list marker that is set again belongs to the first row.
                let marker: &[Unit] = if n == 0 && self.format.is_some() { &t.marker } else { &[] };
                let glyphs = marker.iter().chain(&t.units[line.units.clone()]).flat_map(|u| u.glyphs.clone()).collect();
                let from = marker.first().map_or(line.x[0], Unit::start);
                tally(&mut was, &read(&before_lines, &signs, glyphs, line.y, from - 0.5, line.x[1]));
            }
            drift.retain(|_, n| *n != 0);
            was.retain(|_, n| *n != 0);
            if drift != was {
                return Err(failure(
                    "paragraph_readback",
                    "Another reading of the page did not find the new text on its line.",
                )
                .detail("read", read_as));
            }
        }
        let mut frame = self.around(&plan);
        for row in &plan.new {
            frame[1] = frame[1].min(row.y - t.size * 0.3);
        }
        let region = t.displayed(before, frame)?;
        crate::text_edit::pixel_guard(before, after, t.page, region)?;
        if backed.is_some() {
            // The background is part of the expected page: within the paragraph's area only the old and the new glyphs
            // (and bars) may differ, so the box, picture or shading itself reads back exactly as it was.
            let pad = t.size * 0.2;
            let ink = t.sheet.glyphs.iter().filter(|g| set.contains(&g.show)).chain(&added).map(|g| {
                let r = g.rect();
                t.displayed(before, [r[0] - pad, r[1] - pad, r[2] + pad, r[3] + pad])
            });
            crate::text_edit::pixel_guard_inside(before, after, t.page, region, &ink.collect::<Result<Vec<_>, _>>()?)?;
        }
        Ok(())
    }
}
impl FlowMutation {
    /// What the new rows' fractions and roots cover.
    fn tall(&self, plan: &Plan) -> Vec<[f64; 4]> {
        let units = plan.new.iter().flat_map(|row| {
            row.units.iter().filter(|u| u.0.extends_row()).map(|u| Placed {
                y: row.y,
                units: vec![u.clone()],
                lead: 0,
            })
        });
        units
            .map(|unit| {
                self.glyphs(&unit).iter().map(Glyph::rect).fold(
                    [f64::MAX, f64::MAX, f64::MIN, f64::MIN],
                    |a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])],
                )
            })
            .collect()
    }
    /// The paragraph's frame with the fractions and roots that reach out of it, old and new.
    fn around(&self, plan: &Plan) -> [f64; 4] {
        let t = &self.target;
        let mut frame = self.frame();
        let old = plan
            .old
            .iter()
            .flat_map(|j| &t.units[t.lines[*j].units.clone()])
            .filter(|u| u.extends_row())
            .flat_map(|u| u.glyphs.iter().map(Glyph::rect));
        for rect in old.chain(self.tall(plan)) {
            frame[1] = frame[1].min(rect[1]);
            frame[3] = frame[3].max(rect[3]);
        }
        for row in &plan.new {
            frame[2] = frame[2].max(row.units.last().map_or(frame[2], |(u, x)| x + u.width()));
        }
        // A row that grows on its left reaches out of the old frame there, and a formatted one anywhere.
        if t.anchor != Anchor::Left || self.format.is_some() {
            for row in &plan.new {
                frame[0] = frame[0].min(row.units.first().map_or(frame[0], |u| u.1));
                if self.format.is_some() {
                    frame[3] = frame[3].max(row.y + t.size * 0.9);
                }
            }
            if let (Some(m), true) = (t.marker.first(), self.format.is_some()) {
                frame[0] = frame[0].min(m.start());
            }
        }
        frame
    }
    fn frame(&self) -> [f64; 4] {
        let t = &self.target;
        [
            t.left(),
            t.lines[t.lines.len() - 1].y - t.size * 0.3,
            t.reach(),
            t.lines[0].y + t.size * 0.9,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows of plain words of the given widths, a word space of 3 and at least 2.4 of it, in a room of `room`.
    fn rows(words: &[f64], tied: &[bool], room: f64) -> Option<Vec<usize>> {
        let measure = |a: usize, e: usize| (words[a..e].iter().sum::<f64>(), e - a - 1);
        total_fit(words.len(), [room, room], 3., 2.4, 3. * STRETCH, tied, &[], measure)
    }

    #[test]
    fn total_fit_pays_for_a_break_inside_a_word() {
        let words = [10.; 7];
        let measure = |a: usize, e: usize| (words[a..e].iter().sum::<f64>(), e - a - 1);
        let fit = |extra: &[f64]| total_fit(7, [50., 50.], 3., 2.4, 3. * STRETCH, &[false; 7], extra, measure).unwrap();
        let free = fit(&[]);
        let mut extra = [0.; 7];
        extra[free[0]] = 100.;
        assert_ne!(fit(&extra)[0], free[0]);
    }

    /// A word too wide for its column parts at its soft hyphen; the hyphen is no text of the paragraph, and the
    /// same words typed again after a shorter wording give the same rows.
    #[test]
    fn a_soft_hyphen_parts_a_long_word_and_leaves_no_trace_in_the_text() {
        use crate::below_tests::{PARAGRAPH, open, pdf_with_image, reopen};
        let edit = |before: &Document, text: &str| {
            let target = find(before, 0, 22., 48., None).unwrap();
            let command = json!({"new_text": text, "allow_growth": true});
            let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
            let mut staged = before.clone();
            edit.apply(&mut staged, None).unwrap().unwrap();
            let after = reopen(&staged);
            edit.check(before, &after).unwrap();
            after
        };
        let rows = |d: &Document| {
            let s = sheet(d, &pdfcraft_model::pages(d)[0], None).unwrap();
            s.glyphs.iter().filter(|g| !g.blank()).map(|g| (g.text.clone(), g.x[0].round() as i64, g.y.round() as i64)).collect::<Vec<_>>()
        };
        let before = open(&pdf_with_image(PARAGRAPH, 2, &[0xff, 0x00]));
        let (head, tail) = ("k".repeat(20), "m".repeat(20));
        let words = find(&before, 0, 22., 48., None).unwrap().text();
        let long = format!("{words} {head}\u{ad}{tail} end");
        let logical = format!("{words} {head}{tail} end");
        let first = edit(&before, &long);
        assert_eq!(find(&first, 0, 22., 48., None).unwrap().text(), logical);
        assert!(rows(&first).iter().any(|g| g.0 == "-"), "the break is drawn with a hyphen");
        let short = edit(&first, &format!("{words} end"));
        // The editor sends back the logical text, without the soft hyphen.
        let again = edit(&short, &logical);
        assert_eq!(find(&again, 0, 22., 48., None).unwrap().text(), logical);
        assert_eq!(rows(&again), rows(&first));
    }
    /// The greedy fill's ends, as the row writer sets rows with nothing tied.
    fn greedy(words: &[f64], room: f64) -> Vec<usize> {
        let (mut ends, mut a) = (vec![], 0);
        while a < words.len() {
            let mut e = a + 1;
            while e < words.len() && words[a..=e].iter().sum::<f64>() + (e - a) as f64 * 2.4 <= room + 0.05 {
                e += 1;
            }
            ends.push(e);
            a = e;
        }
        ends
    }
    /// The total badness of rows ending at `ends`, as `total_fit` weighs it (`None` past the stretch limit).
    fn badness(words: &[f64], ends: &[usize], room: f64) -> Option<f64> {
        let mut a = 0;
        let mut total = 0.;
        for &e in ends.iter().filter(|e| **e < words.len()) {
            if e - a == 1 {
                total += LONE;
            } else {
                let even = (room - words[a..e].iter().sum::<f64>()) / (e - a - 1) as f64;
                if even > 3. * STRETCH {
                    return None;
                }
                let r = if even >= 3. { (even - 3.) / (3. * (STRETCH - 1.)) } else { (3. - even) / 0.6 };
                total += r * r;
            }
            a = e;
        }
        Some(total)
    }

    #[test]
    fn total_fit_keeps_the_row_count_and_never_does_worse_than_the_greedy_fill() {
        // A long word among short ones leaves the greedy fill with one row stretched far beyond its neighbours.
        let mut seed = 7_u32;
        for _ in 0..200 {
            let words = (0..24)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    [5., 6., 7., 8., 9., 10., 11., 12., 20., 26.][(seed >> 16) as usize % 10]
                })
                .collect::<Vec<_>>();
            let (fit, fill) = (rows(&words, &[false; 24], 60.), greedy(&words, 60.));
            let Some(fit) = fit else { continue };
            // The greedy fill has the fewest rows there are; when it is within the limits, the fit has as many, and less badness.
            if let (Some(a), Some(b)) = (badness(&words, &fit, 60.), badness(&words, &fill, 60.)) {
                assert!(fit.len() == fill.len() && a <= b + 1e-9, "{words:?}: {a} against {b}");
            }
        }
    }

    #[test]
    fn a_long_word_spreads_the_stretch_over_the_paragraph() {
        // Greedy leaves a row of two tens with one space of 20, beyond the limit; the fit finds rows within it.
        let words = [10., 10., 10., 10., 10., 10., 10., 10., 24., 10., 10.];
        let fit = rows(&words, &[false; 11], 40.).unwrap();
        let fill = greedy(&words, 40.);
        assert!(fit.len() <= fill.len());
        let (a, b) = (badness(&words, &fit, 40.).unwrap(), badness(&words, &fill, 40.).unwrap_or(f64::MAX));
        assert!(a <= b && badness(&words, &fill, 40.).is_none());
    }

    #[test]
    fn tied_words_are_never_split_by_total_fit() {
        let words = [9.; 12];
        let mut tied = [false; 12];
        let free = rows(&words, &tied, 40.).unwrap();
        // Tie every boundary the free breaking uses: the rows must move.
        free.iter().filter(|e| **e < 12).for_each(|e| tied[*e] = true);
        let held = rows(&words, &tied, 40.).unwrap();
        assert!(held.iter().all(|e| *e == 12 || !tied[*e]));
        assert_ne!(free, held);
    }

    #[test]
    fn total_fit_gives_up_where_the_rows_cannot_be_set_within_the_limits() {
        // A word wider than the room; and breaks all tied, so the first row would be over-full.
        assert!(rows(&[9., 50., 9.], &[false; 3], 40.).is_none());
        assert!(rows(&[20., 20., 20.], &[false, true, true], 45.).is_none());
    }

    #[test]
    fn the_halves_of_a_parted_word_are_no_evidence_for_themselves() {
        let row = |text: &str| text.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let words = whole_words([row("a backstop and Backstop-"), row("20"), row("ping the market"), row("ping-pong")].into_iter());
        assert!(words.contains("backstop") && words.contains("market") && !words.contains("ping"));
        assert!(splits(&words, "Backstop-", "ping"));
    }

    #[test]
    fn only_a_hyphen_that_splits_a_word_goes_when_its_parts_meet() {
        let words = ["credit", "default", "swap", "liquidity", "co-operate", "operate", "co"];
        let words = words.iter().map(|w| (*w).to_owned()).collect();
        for (head, tail, split) in [
            ("col-", "lateral", true),
            ("liquid-", "ity,", true),
            ("credit-", "default", false),
            ("(co-", "operate)", false),
            ("pre-", "2008", false),
            ("euro-", "Dollar", false),
            ("off-balance-", "sheet", false),
            ("col\u{ad}", "lateral", true),
            ("1873-", "and", false),
            ("word", "next", false),
        ] {
            assert_eq!(splits(&words, head, tail), split, "{head}{tail}");
        }
    }

    #[test]
    fn a_row_that_ends_inside_a_compound_goes_on_without_a_space() {
        for (head, tail, one) in [
            ("credit-", "default", true),
            ("2007-", "2008", true),
            ("euro-", "Dollar,", true),
            ("pre-", "and", false),
            ("Vor-", "und", false),
            ("-", "item", false),
            ("word", "next", false),
        ] {
            assert_eq!(compound(head, tail), one, "{head} {tail}");
        }
    }

    #[test]
    fn a_strip_that_four_rows_leave_open_parts_columns_however_narrow() {
        // Rows of stretches of text, 10 pt type, 12 pt apart.
        let read = |rows: &[&[[f64; 2]]]| {
            let glyphs = rows.iter().enumerate().flat_map(|(n, row)| {
                row.iter().map(move |x| Glyph {
                    show: 0, style: 0, bytes: vec![], text: "x".into(), x: *x, y: 500. - 12. * n as f64, rise: 0., size: 10., rule: None, hung: false,
                })
            }).collect::<Vec<_>>();
            let lines = baselines(&glyphs);
            gutters(&glyphs, &lines).iter().map(|o| (o.x, o.y)).collect::<Vec<_>>()
        };
        let (two, left) = ([[0., 150.], [162., 300.]], [[0., 150.]]);
        assert_eq!(read(&[&two, &two, &left, &two, &two]), [([150., 162.], [452., 500.])]);
        // Columns whose rows stop standing at one height after the first two.
        let right = [[162., 300.]];
        assert_eq!(read(&[&two, &two, &left, &right, &left, &right]), [([150., 162.], [440., 500.])]);
        // A heading between them that begins a hair further left.
        assert_eq!(read(&[&two, &two, &[[161.9, 260.]], &left, &right, &left, &right]).len(), 1);
        assert!(read(&[&two, &two]).is_empty(), "two rows may be chance");
        assert!(read(&[&two, &two, &[[0., 300.]], &two, &two]).is_empty(), "a row runs across");
        // A row that runs across ends the strip and leaves it as it was.
        assert_eq!(read(&[&two, &two, &two, &two, &[[0., 300.]]]), [([150., 162.], [464., 500.])]);
        // Short cells that line up, under a row that runs across.
        let cells = |end: f64| [[0., end], [80., 120.]];
        assert_eq!(read(&[&[[0., 300.]], &cells(60.), &cells(55.), &cells(64.)]).len(), 1, "a table");
        let gap = |x: f64| [[0., x], [x + 12., 300.]];
        assert!(read(&[&gap(80.), &gap(120.), &gap(160.), &gap(200.)]).is_empty(), "wide spaces of stretched lines");
        let item = [[0., 10.], [22., 300.]];
        assert!(read(&[&item, &item, &item, &item, &item]).is_empty(), "list markers");
    }

    #[test]
    fn a_row_that_sticks_out_does_not_widen_a_justified_column() {
        assert_eq!(edge(&[457.4, 457.1, 460.8, 457.5, 457.5, 166.9]), (457.5, true));
        assert_eq!(edge(&[410., 432., 401., 425.]), (432., false));
        assert_eq!(edge(&[300., 300.2]), (300.2, false));
    }

    #[test]
    fn rows_that_end_together_but_start_apart_are_set_right_not_justified() {
        assert_eq!(measure(&[[480., 585.], [505., 585.], [430., 585.2], [470., 585.]]), (585.2, false));
        assert_eq!(measure(&[[72., 540.], [60., 540.1], [60., 539.9], [60., 400.]]), (540.1, true), "first-row indent");
    }

    #[test]
    fn the_bars_of_fractions_and_roots_move_with_them_and_an_underline_stays() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../dfv-pdf/tests/fixtures/pdftex_fractions.pdf");
        let before = Document::open(std::sync::Arc::new(std::fs::read(file).unwrap())).unwrap();
        let read = |d: &Document| sheet(d, &pdfcraft_model::pages(d)[0], None).unwrap();
        let old = read(&before);
        let at = |sheet: &Sheet, c: &str| {
            let g = sheet.glyphs.iter().find(|g| g.text == c).unwrap();
            [g.x[0], g.y]
        };
        let [x, y] = at(&old, "T");
        let target = find(&before, 0, x + 1., 500. - y - 2., None).unwrap();
        let text = target.text().replacen("steady", "steadily falling", 1);
        let command = json!({"new_text": text});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut after = before.clone();
        edit.apply(&mut after, None).unwrap().unwrap();
        let after = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(after)).unwrap();
        edit.check(&before, &after).unwrap();
        let new = read(&after);
        assert_eq!((old.rules.len(), new.rules.len()), (5, 5));
        // Two letters whose formulas have a bar: it keeps its distance to them, length and weight.
        for c in ["2", "√"] {
            let (a, b) = (at(&old, c), at(&new, c));
            assert!((a[0] - b[0]).abs() > 1., "{c} moves");
            let from = |r: &sim_style::Rule, o: [f64; 2]| [r.x[0] - o[0], r.y - o[1], r.x[1] - r.x[0], r.thick];
            let near = |r: &&sim_style::Rule, o: [f64; 2]| from(r, o)[0].abs() < 12. && from(r, o)[1].abs() < 12.;
            let was = from(old.rules.iter().find(|r| near(r, a)).unwrap(), a);
            let is = from(new.rules.iter().find(|r| near(r, b)).unwrap(), b);
            assert!(was.iter().zip(is).all(|(p, q)| (p - q).abs() < 0.02), "{c}: {was:?} {is:?}");
        }
        let lowest = |s: &Sheet| s.rules.iter().map(|r| r.y).fold(f64::MAX, f64::min);
        assert!((lowest(&old) - lowest(&new)).abs() < 1e-9, "the underline stays");
    }

    #[test]
    fn an_underlined_link_goes_with_its_words_and_parts_when_they_do() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../dfv-pdf/tests/fixtures/pdftex_fractions.pdf");
        let before = Document::open(std::sync::Arc::new(std::fs::read(file).unwrap())).unwrap();
        let page = |d: &Document| pdfcraft_model::pages(d).remove(0);
        let areas = |d: &Document| {
            let entries = crate::annotations::entries(d, &page(d)).unwrap();
            let links = entries.iter().map(|e| crate::annotations::dict_for(d, e).unwrap());
            links
                .map(|l| match l.get(b"Rect") {
                    Some(Object::Array(r)) => [0, 1, 2, 3].map(|i| r[i].as_f64().unwrap()),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
        let lines = |d: &Document| {
            let s = sheet(d, &page(d), None).unwrap();
            let low = s.rules.iter().filter(|r| r.y < 350.).map(|r| [r.x[0], r.y, r.x[1]]).collect::<Vec<_>>();
            low
        };
        let (area, line) = (areas(&before)[0], lines(&before)[0]);
        for (new, parts) in [("holds holds", 1), ("holds holds paragraph paragraph paragraph", 2)] {
            let target = find(&before, 0, 100., 180., None).unwrap();
            let command = json!({"new_text": target.text().replacen("holds", new, 1), "allow_growth": true});
            let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
            let mut after = before.clone();
            edit.apply(&mut after, None).unwrap().unwrap();
            let after = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
            let after = Document::open(std::sync::Arc::new(after)).unwrap();
            edit.check(&before, &after).unwrap();
            let (now, under) = (areas(&after), lines(&after));
            assert_eq!((now.len(), under.len()), (parts, parts), "{new}");
            for (a, l) in now.iter().zip(&under) {
                // Each area keeps its margins around its own piece of the underline.
                let off = [a[0] - l[0], a[1] - l[1], a[2] - l[2]];
                let was = [area[0] - line[0], area[1] - line[1], area[2] - line[2]];
                assert!(off.iter().zip(was).all(|(p, q)| (p - q).abs() < 0.05), "{off:?} {was:?}");
            }
            assert!(now[0][0] > area[0] + 10.);
            if parts == 2 {
                assert!(now[1][1] < now[0][1] - 10. && now[1][0] < 60., "{now:?}");
            }
        }
    }

    #[test]
    fn a_word_after_a_bold_one_is_bold_although_its_font_lacks_the_letter() {
        let file = concat!(env!("CARGO_MANIFEST_DIR"), "/../dfv-pdf/tests/fixtures/pdftex_marks.pdf");
        let before = Document::open(std::sync::Arc::new(std::fs::read(file).unwrap())).unwrap();
        let bold = |d: &Document, first: &str| {
            let s = sheet(d, &pdfcraft_model::pages(d).remove(0), None).unwrap();
            s.glyphs.iter().filter(|g| bold_face(&s.faces[g.style]) && !g.blank()).filter(|g| g.text == first).count()
        };
        let target = find(&before, 0, 65., 68., None).unwrap();
        let text = target.text();
        assert_eq!(bold(&before, "T"), 0);
        let command = json!({"new_text": text.replacen("page.", "page. Total", 1), "allow_growth": true});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut after = before.clone();
        edit.apply(&mut after, None).unwrap().unwrap();
        assert_eq!(bold(&after, "T"), 1, "{text}");
    }

    #[test]
    fn a_tex_font_has_no_space_to_type_and_a_word_font_has() {
        for (name, has) in [("pdftex_fractions.pdf", false), ("word_runs.pdf", true)] {
            let file = format!("{}/../dfv-pdf/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
            let d = Document::open(std::sync::Arc::new(std::fs::read(file).unwrap())).unwrap();
            let page = pdfcraft_model::pages(&d).remove(0);
            let style = &sheet(&d, &page, None).unwrap().styles[0];
            let font = std::str::from_utf8(&style.font).unwrap();
            assert_eq!(fallback::draws_space(&d, &page, font).unwrap(), has, "{name}");
        }
    }

    #[test]
    fn a_slanted_letter_keeps_its_room_and_a_formula_breaks_only_behind_an_operator() {
        assert_eq!(slant("CMMI12", "V", false), 0.222);
        assert_eq!(slant("CMSSI10", "f", true), 0.217);
        assert_eq!(slant("CMSSI10", "f", false), 0., "the end of an italic word");
        assert_eq!(slant("CMR10", "V", true), 0.);
        let unit = |text: &str, hung: bool| Unit {
            glyphs: text.chars().map(|c| Glyph { show: 0, style: 0, bytes: vec![b'x'], text: c.into(), x: [0., 5.], y: 0., rise: 0., size: 10., rule: None, hung }).collect(),
            glued: false, compound: false, source: Some(0), place: Some(0), ahead: 0., lean: 0.,
        };
        let x = unit("x", false);
        assert!(unbroken(&x, &unit("=", false), false) && unbroken(&x, &unit("−m)", false), true));
        assert!(!unbroken(&unit("=", false), &unit("V(p,m)", false), false), "a row may end behind a relation");
        assert!(unbroken(&unit("∑", true), &x, false) && !unbroken(&unit(")", true), &x, false));
        assert!(behind_sign(&unit("≤", false)) && behind_sign(&unit("−", false)), "a dearer place to end a row");
        let mut times = unit("industry×", false);
        times.glyphs.last_mut().unwrap().text.clear();
        assert!(behind_sign(&times), "a sign without readable text, at the end of its unit");
        assert!(!behind_sign(&x) && !behind_sign(&unit("−m)", false)) && !behind_sign(&unit("-", false)));
        assert!(unbroken(&unit("(1,", false), &x, true) && !unbroken(&unit("1,", false), &x, false));
    }

    #[test]
    fn no_row_ends_between_the_parts_of_an_inline_expression() {
        // `u ∈ ℝⁿ` of a slide: a letter, a relation sign, a blackboard letter with its exponent.
        assert!(tied_pair("u", false, "\u{2208}", true));
        assert!(tied_pair("\u{2208}", true, "Rn", true));
        assert!(!tied_pair("ever", false, "u", false), "words may part");
        assert!(!tied_pair("Rn", true, "has", false), "a word after the expression may start a row");
        assert!(!tied_pair("a", false, "b", false), "no math font, no expression");
        // `(ξ − η)′W(ξ − η)`: the minus stays with the long term before it; after it a row may end.
        assert!(tied_pair("η)′W(ξ", false, "\u{2212}", true));
        assert!(!tied_pair("\u{2212}", true, "η),", false));
        assert!(!tied_pair("where", false, "{", true), "a brace opens what follows");
    }

    #[test]
    fn rows_that_stand_where_the_restored_breaks_put_them_are_kept() {
        let breaks = [0, 5, 9];
        assert!(at_break(None, 1, 3, 12), "nothing restored: every row may stay");
        assert!(at_break(Some(&breaks), 0, 5, 12));
        assert!(at_break(Some(&breaks), 1, 9, 12));
        assert!(at_break(Some(&breaks), 2, 12, 12), "the last row ends with the text");
        assert!(!at_break(Some(&breaks), 1, 8, 12));
    }

    fn page_of(content: &str) -> Document {
        crate::below_tests::open(&crate::below_tests::pdf_with_image(content, 2, &[0xff, 0x00]))
    }

    #[test]
    fn rows_that_end_apart_with_equal_spaces_are_not_justified() {
        assert!(ragged(&[300., 285., 299.], &[3., 3., 3.1], 300., 10.));
        assert!(!ragged(&[300., 300., 300.], &[3., 4.5, 3.8], 300., 10.), "justified rows end together");
        assert!(!ragged(&[300., 285., 299.], &[3., 4.5, 3.8], 300., 10.), "uneven spaces are stretched ones");
        assert!(!ragged(&[324., 300., 300.], &[3., 3., 3.], 300., 10.), "a row sticks out, none falls short");
        assert!(!ragged(&[300., 285.], &[3., 3.], 300., 10.), "two rows say too little");
    }

    #[test]
    fn rows_centred_on_one_line_keep_their_centre() {
        let title = "BT /F1 12 Tf 30 250 Td (Aaaa bbbb cccc dddd eeee ffff gggg) Tj 45 -14 Td (hhhh iiii jjjj kkkk) Tj ET\n";
        let target = find(&page_of(title), 0, 40., 48., None).unwrap();
        assert!(matches!(target.anchor, Anchor::Centre) && target.rows() == 2);
    }

    /// Rows `[x, y, text]` whose words are spread to end at x = 300.
    fn spread_rows(rows: &[(f64, f64, &str)]) -> String {
        rows.iter().map(|(x, y, text)| {
            let space = (300. - x - 6. * text.len() as f64) / text.matches(' ').count() as f64;
            format!("BT /F1 12 Tf {space:.4} Tw {x} {y} Td ({text}) Tj ET\n")
        }).collect()
    }
    const FULL: [&str; 4] = ["aaaa bbbb cccc dddd eeee ffff gggg hhhh iii", "jjjj kkkk llll mmmm nnnn oooo pppp qqq", "rrrr ssss tttt uuuu vvvv wwww xxxx yyyy", "zzzz abab acac adad aeae afaf agag ahah"];

    #[test]
    fn a_full_last_row_that_stops_in_a_sentence_stays_full() {
        let rows = |step: f64| spread_rows(&[(20., 250., FULL[0]), (20., 236., FULL[1]), (20., 222., FULL[2]), (20., 208. - step, FULL[3])]);
        let before = page_of(&rows(0.));
        let target = find(&before, 0, 22., 88., None).unwrap();
        assert!(target.justified && target.open && target.rows() == 4);
        let command = json!({"new_text": target.text().replace("ahah", "ah"), "allow_growth": false});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let plan = edit.plan(&before, &edit.page(&before).unwrap()).unwrap().unwrap();
        let (last, x) = plan.new.last().unwrap().units.last().unwrap();
        assert!((x + last.width() - 300.).abs() < 0.1, "ends at {}", x + last.width());
        // A formula in a row, or a program that rounds, sets it a little lower: it is still the same paragraph.
        assert_eq!(find(&page_of(&rows(2.)), 0, 22., 48., None).unwrap().rows(), 4);
        assert_eq!(find(&page_of(&rows(8.)), 0, 22., 48., None).unwrap().rows(), 3);
    }

    #[test]
    fn a_hanging_item_is_justified_by_its_own_rows_and_a_list_above_a_longer_row_is_none() {
        let other = "BT /F1 12 Tf 60 160 Td (Next item) Tj ET\n";
        let item = spread_rows(&[(20., 250., FULL[0]), (32., 236., FULL[1]), (32., 222., "rrrr ssss tttt uuuu vvvv wwww xxxx yy")]);
        let content = format!("{item}BT /F1 12 Tf 32 208 Td (zzzz.) Tj ET\n{other}");
        assert!(find(&page_of(&content), 0, 22., 48., None).unwrap().justified);
        let list = ["All men want a.", "All men want b.", "All men want c.", "All men want d."].iter().enumerate();
        let list = list.map(|(n, t)| format!("BT /F1 12 Tf 20 {} Td ({t}) Tj ET\n", 250 - 14 * n)).collect::<String>();
        let content = format!("{list}BT /F1 12 Tf 20 194 Td (Six men want one of these and four men want) Tj 0 -14 Td (another.) Tj ET\n");
        assert_eq!(find(&page_of(&content), 0, 22., 48., None).unwrap().rows(), 1);
    }

    #[test]
    fn the_closest_row_of_a_paragraph_tells_how_close_its_words_may_stand() {
        let rows = "BT /F1 12 Tf 14 TL 20 250 Td (aaaa bbbb cccc dddd eeee) Tj -1.2 Tw T* (aaaa bbbb cccc dddd ee ff) Tj ET\n";
        let target = find(&page_of(rows), 0, 22., 48., None).unwrap();
        assert!((target.narrowest_space() - 4.8).abs() < 0.01);
    }

    #[test]
    fn an_entry_set_off_from_the_next_entry_is_not_joined_to_it() {
        let entries = "BT /F1 12 Tf 20 250 Td (Aaaa bbbb cccc dddd eeee ffff) Tj 0 -28 Td (Gggg hhhh iiii jjjj kkkk llll mmmm) Tj 0 -14 Td (oooo pppp) Tj ET\n";
        assert_eq!(find(&page_of(entries), 0, 22., 48., None).unwrap().rows(), 1);
    }

    #[test]
    fn a_cell_drawn_with_its_neighbour_by_one_operator_is_rewritten_alone() {
        let before = page_of("BT /F1 12 Tf 20 250 Td [(Aaaa bbbb cccc) -2000 (Dddd eeee ffff)] TJ ET\n");
        let target = find(&before, 0, 22., 48., None).unwrap();
        assert_eq!(target.text(), "Aaaa bbbb cccc");
        let command = json!({"new_text": "Aaaa bbbb", "allow_growth": false});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut staged = before.clone();
        edit.apply(&mut staged, None).unwrap().unwrap();
        // The check compares every other glyph, the neighbour's among them.
        edit.check(&before, &crate::below_tests::reopen(&staged)).unwrap();
    }

    #[test]
    fn a_tightly_set_row_still_parts_its_words() {
        let tight = page_of("BT /F1 12 Tf 20 250 Td [(aaaaaaaaaa) -150 (bbbbbbbbbb) -150 (cccccccccc)] TJ ET\n");
        assert_eq!(find(&tight, 0, 22., 48., None).unwrap().text(), "aaaaaaaaaa bbbbbbbbbb cccccccccc");
    }

    #[test]
    fn the_second_row_of_a_list_item_stays_with_it() {
        let list = "BT /F1 12 Tf 20 250 Td (1. Aaaa bbbb cccc dddd) Tj 13.34 -14 Td (eeee ffff) Tj -13.34 -14 Td (2. Gggg hhhh iiii) Tj ET\n";
        assert_eq!(find(&page_of(list), 0, 40., 48., None).unwrap().rows(), 2);
    }

    #[test]
    fn words_left_alone_are_paired_with_themselves() {
        let pair = |a: &str, b: &str| {
            kept(
                &a.split(' ').collect::<Vec<_>>(),
                &b.split(' ').collect::<Vec<_>>(),
            )
        };
        assert_eq!(pair("a b c d", "a x c d"), [Some(0), None, Some(2), Some(3)]);
        assert_eq!(pair("a b c d", "a c y d"), [Some(0), Some(2), None, Some(3)]);
        assert_eq!(pair("a a", "a a a"), [Some(0), Some(1), None]);
        assert_eq!(pair("a", "b"), [None]);
    }

    fn marks(name: &str) -> Document {
        let file = format!("{}/../dfv-pdf/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        Document::open(std::sync::Arc::new(std::fs::read(file).unwrap())).unwrap()
    }
    fn first_glyph(sheet: &Sheet, c: &str) -> [f64; 2] {
        let g = sheet.glyphs.iter().find(|g| g.text == c).unwrap();
        [g.x[0], g.y]
    }
    /// Where `mark` stands from the nearest glyph that `base` accepts.
    fn offset(sheet: &Sheet, mark: &Glyph, base: impl Fn(&Glyph) -> bool) -> [f64; 2] {
        let near = sheet
            .glyphs
            .iter()
            .filter(|g| g.rule.is_none() && base(g))
            .min_by(|a, b| (a.x[0] - mark.x[0]).abs().total_cmp(&(b.x[0] - mark.x[0]).abs()) )
            .unwrap();
        [mark.x[0] - near.x[0], mark.y - near.y]
    }

    #[test]
    fn a_bar_beside_no_letters_is_still_an_obstacle() {
        let before = marks("pdftex_inline_marks.pdf");
        let old = sheet(&before, &pdfcraft_model::pages(&before)[0], None).unwrap();
        let [x, y] = first_glyph(&old, "A");
        let target = find(&before, 0, x + 1., 500. - y - 2., None).unwrap();
        let command = json!({"new_text": target.text().replacen("second", "second long", 1), "allow_growth": true});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let error = edit.apply(&mut before.clone(), None).err().unwrap();
        assert_eq!(error.reason, "paragraph_obstacle");
        assert_eq!(error.details.get("reason"), Some(&json!("graphics")));
    }

    /// The synthetic paragraph of the page tests, with `behind` painted before it and `over` after it, given two more
    /// rows: the page as it was, and the page as it reads back once written, with the edit that wrote it.
    fn lengthened(behind: &str, over: &str) -> Result<(Document, Document), ErrorBody> {
        use crate::below_tests::{PARAGRAPH, open, pdf_with_image, reopen};
        // Two columns of pixels, white then black: a background that is not one plain colour.
        let before = open(&pdf_with_image(&format!("{behind}{PARAGRAPH}{over}"), 2, &[0xff, 0x00]));
        let target = find(&before, 0, 22., 48., None)?;
        let text = format!("{} and some more words that run on over two further rows of the same width", target.text());
        let command = json!({"new_text": text, "allow_growth": true});
        let edit = FlowMutation::parse(target, command.as_object().unwrap())?;
        let mut staged = before.clone();
        edit.apply(&mut staged, None)?.unwrap();
        let after = reopen(&staged);
        edit.check(&before, &after)?;
        Ok((before, after))
    }
    /// Where the page's picture is drawn, and where each of its shows is, among the operators.
    fn order(document: &Document) -> (usize, Vec<usize>) {
        let s = sheet(document, &pdfcraft_model::pages(document)[0], None).unwrap();
        (s.ops.iter().position(|o| o.is("Do")).unwrap(), s.shows.iter().map(|s| s.index).collect())
    }

    #[test]
    fn a_picture_behind_the_paragraph_that_covers_old_and_new_rows_is_a_background() {
        let (_, after) = lengthened("q 220 0 0 190 10 100 cm /Im Do Q\n", "").unwrap();
        let (picture, shows) = order(&after);
        assert!(shows.iter().all(|s| *s > picture), "the rows are drawn over the picture, as before");
    }

    #[test]
    fn a_stamp_painted_over_the_paragraph_stays_over_the_new_rows() {
        let (_, after) = lengthened("", "q 220 0 0 190 10 100 cm /Im Do Q\n").unwrap();
        let (stamp, shows) = order(&after);
        assert!(shows.iter().all(|s| *s < stamp), "the new rows are written in front of the stamp: {shows:?} {stamp}");
        // Opaque, so the page shows none of the rows: no pixel but the stamp's own.
        let (w, h, bytes) = raster(&after, 0).unwrap();
        let painted = |x: u32, y: u32| bytes[((y * w + x) * 4) as usize];
        assert!((0..h).flat_map(|y| (30..90).map(move |x| (x, y))).all(|(x, y)| painted(x, y) == painted(30, y)), "{w}x{h}");
    }

    #[test]
    fn a_picture_that_ends_inside_the_new_rows_is_still_an_obstacle() {
        let error = lengthened("q 100 0 0 190 10 100 cm /Im Do Q\n", "").err().unwrap();
        assert_eq!(error.reason, "paragraph_obstacle");
        assert_eq!(error.details.get("reason"), Some(&json!("graphics")));
        assert_eq!(error.details.get("background"), Some(&json!("ends_inside")));
    }

    #[test]
    fn inline_bars_accents_and_signs_with_limits_move_with_their_letters() {
        let before = marks("pdftex_inline_marks.pdf");
        let read = |d: &Document| sheet(d, &pdfcraft_model::pages(d)[0], None).unwrap();
        let old = read(&before);
        let [x, y] = first_glyph(&old, "T");
        let target = find(&before, 0, x + 1., 500. - y - 2., None).unwrap();
        let command = json!({"new_text": target.text().replacen("steady", "steady and sure", 1), "allow_growth": true});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut after = before.clone();
        edit.apply(&mut after, None).unwrap().unwrap();
        let after = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(after)).unwrap();
        edit.check(&before, &after).unwrap();
        let new = read(&after);
        // The underline of the letter, the hat over the Greek letter, and the limits of the sum and the integral.
        let bar = |s: &Sheet| {
            let r = s.rules.iter().find(|r| r.y > 400.).unwrap();
            Glyph { show: 0, style: 0, bytes: vec![], text: String::new(), x: r.x, y: r.y, rise: 0., size: r.thick, rule: Some(0), hung: false }
        };
        let mark = |s: &Sheet, c: char| s.glyphs.iter().find(|g| g.text.starts_with(c)).unwrap().clone();
        let at = |s: &Sheet, c: &str| s.glyphs.iter().find(|g| g.text == c).unwrap().x[0];
        assert!((at(&old, "F") - at(&new, "F")).abs() > 1., "the word before them is longer");
        let pairs: [(&str, Box<dyn Fn(&Sheet) -> Glyph>, Box<dyn Fn(&Glyph) -> bool>); 5] = [
            ("underline inside a word", Box::new(bar), Box::new(|g| g.text == "x" && g.size > 8.)),
            ("hat", Box::new(|s| mark(s, '\u{2c6}')), Box::new(|g| g.text == "\u{3b8}")),
            ("tilde", Box::new(|s| mark(s, '\u{2dc}')), Box::new(|g| g.text == "\u{3b8}")),
            ("sum limit", Box::new(|s| mark(s, '\u{2211}')), Box::new(|g| g.text == "n" && g.size < 8.)),
            ("integral limit", Box::new(|s| mark(s, '\u{222b}')), Box::new(|g| g.text == "x" && g.size < 8.)),
        ];
        for (what, find, base) in pairs {
            let (a, b) = (find(&old), find(&new));
            let (was, is) = (offset(&old, &a, &base), offset(&new, &b, &base));
            assert!(was.iter().zip(is).all(|(p, q)| (p - q).abs() < 0.02), "{what}: {was:?} {is:?}");
        }
    }

    #[test]
    fn a_bar_across_whole_letters_of_a_word_belongs_to_them_only_when_its_ends_meet_theirs() {
        let letter = |x: [f64; 2]| Glyph { show: 0, style: 0, bytes: vec![], text: "x".into(), x, y: 0., rise: 0., size: 10., rule: None, hung: false };
        let unit = Unit {
            glyphs: vec![letter([0., 6.]), letter([6., 12.]), letter([12., 18.])],
            glued: false, compound: false, source: Some(0), place: Some(0), ahead: 0., lean: 0.,
        };
        let bar = |x: [f64; 2]| sim_style::Rule { ops: 0..1, x, y: -1.5, thick: 0.4, line: true, paint: vec![], ext: vec![] };
        assert!(span(&unit, &bar([6., 12.]), 10.).is_some(), "the middle letter");
        assert!(span(&unit, &bar([0., 18.]), 10.).is_some(), "all of them");
        assert!(span(&unit, &bar([2., 12.]), 10.).is_none(), "ends inside a letter");
        assert!(span(&unit, &bar([6., 30.]), 10.).is_none(), "runs past the word");
    }

    /// Where each opaque symbol of the sheet stands from the nearest readable glyph before it on its line, by symbol.
    fn symbols(sheet: &Sheet) -> Vec<(Vec<u8>, [f64; 2])> {
        let mut out = vec![];
        for g in sheet.glyphs.iter().filter(|g| g.opaque()) {
            let near = sheet
                .glyphs
                .iter()
                .filter(|n| !n.opaque() && !n.blank() && n.x[0] < g.x[0] && g.x[0] - n.x[0] < 20. && (n.y - g.y).abs() < 8.)
                .min_by(|a, b| (g.x[0] - a.x[0]).total_cmp(&(g.x[0] - b.x[0])))
                .unwrap();
            out.push((g.bytes.clone(), [g.x[0] - near.x[0], g.y - near.y]));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1[0].total_cmp(&b.1[0])));
        out
    }

    #[test]
    fn math_symbols_without_text_move_with_their_word_and_stay_out_of_its_text() {
        let before = marks("pdftex_opaque_symbols.pdf");
        let read = |d: &Document| sheet(d, &pdfcraft_model::pages(d)[0], None).unwrap();
        let old = read(&before);
        assert!(old.glyphs.iter().filter(|g| g.opaque()).count() >= 3, "the symbols are read");
        let [x, y] = first_glyph(&old, "T");
        let target = find(&before, 0, x + 1., 500. - y - 2., None).unwrap();
        let text = target.text();
        assert!(text.contains("so a b stays near x y for") && !text.contains('\u{ffff}'), "{text}");
        let command = json!({"new_text": text.replacen("steady", "steady and sure", 1), "allow_growth": true});
        let edit = FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut after = before.clone();
        edit.apply(&mut after, None).unwrap().unwrap();
        let after = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(after)).unwrap();
        edit.check(&before, &after).unwrap();
        let new = read(&after);
        let (was, is) = (symbols(&old), symbols(&new));
        assert_eq!(was.len(), is.len());
        assert!(was.iter().zip(&is).all(|(p, q)| p.0 == q.0 && (p.1[0] - q.1[0]).abs() < 0.02 && (p.1[1] - q.1[1]).abs() < 0.02), "{was:?} {is:?}");
        let places = |s: &Sheet| s.glyphs.iter().filter(|g| g.opaque()).map(|g| (g.x[0] * 100.).round() as i64).collect::<std::collections::BTreeSet<_>>();
        assert!(places(&old) != places(&new), "the symbols moved with their words");
        let again = find(&after, 0, x + 1., 500. - y - 2., None).unwrap();
        assert_eq!(again.text(), text.replacen("steady", "steady and sure", 1));
    }

    #[test]
    fn a_word_with_a_symbol_glued_to_it_cannot_be_deleted_or_retyped_but_its_neighbours_can() {
        let before = marks("pdftex_opaque_symbols.pdf");
        let old = sheet(&before, &pdfcraft_model::pages(&before)[0], None).unwrap();
        let [x, y] = first_glyph(&old, "T");
        let try_edit = |new: String| {
            let target = find(&before, 0, x + 1., 500. - y - 2., None).unwrap();
            let command = json!({"new_text": new, "allow_growth": true});
            FlowMutation::parse(target, command.as_object().unwrap()).unwrap().apply(&mut before.clone(), None)
        };
        let text = find(&before, 0, x + 1., 500. - y - 2., None).unwrap().text();
        for new in [text.replacen(" a b", " b", 1), text.replacen(" a b", " c b", 1), text.replacen(" x y", " y", 1)] {
            let error = try_edit(new.clone()).err().unwrap_or_else(|| panic!("accepted {new}"));
            assert_eq!(error.reason, "paragraph_opaque_symbol", "{new}");
        }
        assert!(try_edit(text.replacen("estimate", "estimate rate", 1)).is_ok());
    }
}
