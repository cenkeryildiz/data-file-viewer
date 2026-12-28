//! What stands below an edited paragraph and no longer fits above the bottom margin goes to the top of the next
//! page: the lowest whole paragraphs, rows, pictures and rules, with their links, destinations and tags. The next
//! page's own text moves down first, and a full one passes its lowest content on by the same rules.
//!
//! Nothing is set again: the carried things are the page's own operators, repeated at the start of the next page's
//! content with everything else they draw left out, and blanked where they were. A text extractor meets them first
//! there, so the reading order holds.
//!
//! shortcut: one column, pages of one shape that stand upright and are no slides, no full-page background on the
//! next page, and the paragraph itself fits on its page; upgrade each when the corpus shows it matters.
use super::chain::{PAGES, Work, page_at};
use super::next;
use super::*;
use crate::text_edit::source_lines;
use pdfcraft_edit::text::TextLine;
use std::collections::BTreeMap;

fn whole(message: &str, what: &str) -> ErrorBody {
    refused("next_page_cut_unsupported", message).detail("object", json!(what))
}
fn flaw(message: &str) -> ErrorBody {
    failure("next_page_readback", message)
}

/// One horizontal strip of the things below the paragraph: what overlaps in height stands or goes together.
struct Strip {
    top: f64,
    low: f64,
    items: Vec<usize>,
    row: Option<Row>,
    /// A thin horizontal rule: (left, right).
    rules: Vec<[f64; 2]>,
}
/// The text of a strip.
#[derive(Clone)]
struct Row {
    base: f64,
    x: [f64; 2],
    size: f64,
    bold: bool,
    /// Runs set far apart, as cells of a table are.
    parts: usize,
    text: String,
}

fn strips(s: &Scanned, below: &[usize], lines: &[TextLine], size: f64) -> Vec<Strip> {
    let mut order = below.to_vec();
    order.sort_by(|a, b| s.items[*b].bbox[3].total_cmp(&s.items[*a].bbox[3]));
    let mut strips: Vec<Strip> = vec![];
    for n in order {
        let b = s.items[n].bbox;
        match strips.last_mut() {
            Some(strip) if b[3] > strip.low + 0.05 * size => {
                strip.low = strip.low.min(b[1]);
                strip.items.push(n);
            }
            _ => strips.push(Strip { top: b[3], low: b[1], items: vec![n], row: None, rules: vec![] }),
        }
    }
    for strip in &mut strips {
        for n in &strip.items {
            let i = &s.items[*n];
            if i.kind == Kind::Shape && i.bbox[3] - i.bbox[1] <= 2. && i.bbox[2] - i.bbox[0] >= 10. {
                strip.rules.push([i.bbox[0], i.bbox[2]]);
            }
        }
        let mut own = lines
            .iter()
            .filter(|l| !l.text.trim().is_empty() && l.baseline()[1] >= strip.low - 0.1 * size && l.baseline()[1] <= strip.top)
            .collect::<Vec<_>>();
        own.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
        let Some(main) = own.iter().max_by_key(|l| l.text.len()) else { continue };
        // How many runs stand apart is read from the runs themselves: a line reader joins cells into one.
        let mut runs = strip.items.iter().map(|n| &s.items[*n]).filter(|i| i.seg.is_some() && !i.neutral).map(|i| (i.bbox, i.size)).collect::<Vec<_>>();
        runs.sort_by(|a, b| a.0[0].total_cmp(&b.0[0]));
        let mut reach = runs.first().map_or(0., |r| r.0[2]);
        let parts = 1 + runs.iter().filter(|(b, size)| {
            let apart = b[0] > reach + 1.5 * size;
            reach = reach.max(b[2]);
            apart
        }).count();
        let x = runs.iter().fold([f64::MAX, f64::MIN], |a, r| [a[0].min(r.0[0]), a[1].max(r.0[2])]);
        let text = own.iter().map(|l| l.text.as_str()).collect::<String>();
        strip.row = Some(Row { base: main.baseline()[1], x, size: main.size, bold: own.iter().all(|l| l.bold), parts, text });
    }
    strips
}

/// Where a page may break between strips: not inside a paragraph's first or last two rows, a table, a formula,
/// under a heading or between a picture and its caption.
struct Breaks<'a> {
    strips: &'a [Strip],
    column: [f64; 2],
    body: f64,
    lead: f64,
}
impl Breaks<'_> {
    fn bullet(text: &str) -> bool {
        let t = text.trim_start();
        let digits = t.trim_start_matches(|c: char| c.is_ascii_digit());
        t.starts_with(['•', '◦', '▪', '►', '■', '–', '*', '(']) || (digits.len() < t.len() && digits.starts_with(['.', ')']))
    }
    /// Row `b` continues the paragraph of the row `a` above it.
    fn flows(&self, a: &Row, b: &Row) -> bool {
        (a.size - b.size).abs() < 0.05 * a.size
            && a.parts == 1
            && b.parts == 1
            && a.base - b.base <= 1.15 * self.lead
            && b.x[0] <= a.x[0] + 0.6 * a.size
            && a.x[1] >= self.column[1] - 4. * a.size
            && !Self::bullet(&b.text)
    }
    fn flows_at(&self, upper: usize) -> bool {
        match (self.strips.get(upper).and_then(|s| s.row.as_ref()), self.strips.get(upper + 1).and_then(|s| s.row.as_ref())) {
            (Some(a), Some(b)) => self.flows(a, b),
            _ => false,
        }
    }
    /// A short row on its own that names or introduces what follows.
    fn leads(&self, at: usize) -> bool {
        let Some(a) = &self.strips[at].row else { return false };
        let text = a.text.trim_end();
        let alone = at == 0 || !self.flows_at(at - 1);
        text.ends_with(':')
            || (alone && (a.size > 1.08 * self.body || a.bold || (a.x[1] - a.x[0] < 0.6 * (self.column[1] - self.column[0]) && !text.ends_with(['.', '?', '!', ';', ',']))))
    }
    /// The page may end after strip `k - 1`.
    fn allowed(&self, k: usize) -> bool {
        let Some(b) = self.strips.get(k) else { return false };
        if k == 0 {
            return true;
        }
        let a = &self.strips[k - 1];
        let ruled = a.row.is_none() && !a.rules.is_empty() || b.row.is_none() && !b.rules.is_empty();
        if ruled {
            return false;
        }
        // Rules of one width above and below the break with cells between them: a table.
        let table = self.strips[..k].iter().flat_map(|s| &s.rules).any(|r| {
            self.strips[k..].iter().flat_map(|s| &s.rules).any(|q| (r[0] - q[0]).abs() < 2. && (r[1] - q[1]).abs() < 2.)
        }) && self.strips.iter().any(|s| s.row.as_ref().is_some_and(|r| r.parts > 1));
        if table || self.leads(k - 1) {
            return false;
        }
        match (&a.row, &b.row) {
            (Some(x), Some(y)) => {
                if x.parts > 1 && y.parts > 1 {
                    false
                } else if self.flows(x, y) {
                    k >= 2 && self.flows_at(k - 2) && self.flows_at(k)
                } else {
                    let set_in = |r: &Row| r.x[0] > self.column[0] + 4. * r.size;
                    !(set_in(x) && set_in(y)) && (x.base - y.base > 1.2 * self.lead || Self::bullet(&y.text) || !set_in(y) && x.x[1] < self.column[1] - 4. * x.size)
                }
            }
            // A picture keeps its caption.
            (Some(r), None) | (None, Some(r)) => r.x[1] - r.x[0] >= 0.75 * (self.column[1] - self.column[0]),
            (None, None) => true,
        }
    }
}

/// Long runs side by side on many rows: the page has columns, and its lowest content is not the last to be read.
fn two_columns(s: &Scanned, column: [f64; 2]) -> bool {
    let wide = 0.25 * (column[1] - column[0]);
    let long = s.items.iter().filter(|i| i.kind == Kind::Text && !i.neutral && !i.furniture && i.bbox[2] - i.bbox[0] >= wide).collect::<Vec<_>>();
    // Where the right-hand one of such a pair begins: a column keeps that edge from row to row.
    let edges = long
        .iter()
        .filter_map(|a| long.iter().find(|b| b.bbox[0] > a.bbox[2] + a.size && (a.bbox[1] - b.bbox[1]).abs() < 0.5 * a.size))
        .map(|b| (b.bbox[0], b.size))
        .collect::<Vec<_>>();
    edges.iter().any(|(x, size)| edges.iter().filter(|(y, _)| (x - y).abs() < *size).count() >= 4)
}

/// The left and right edge of the text of the two pages, labels and numbers in the margins of the column included.
fn text_width(work: &Work, index: usize, x: [f64; 2]) -> Result<[f64; 2], ErrorBody> {
    let mut out = x;
    for at in [index, index + 1] {
        if at < pdfcraft_model::pages(&work.doc).len() {
            for line in source_lines(&work.doc, at)?.iter().filter(|l| !l.text.trim().is_empty() && !page_number(&l.text)) {
                out = [out[0].min(line.rect[0]), out[1].max(line.rect[2])];
            }
        }
    }
    Ok(out)
}

/// The distance between baselines of the page's running text.
fn leading(lines: &[TextLine], body: f64) -> f64 {
    let mut base = lines.iter().filter(|l| (l.size - body).abs() < 0.05 * body && !l.text.trim().is_empty()).map(|l| l.baseline()[1]).collect::<Vec<_>>();
    base.sort_by(|a, b| b.total_cmp(a));
    let mut gaps = base.windows(2).map(|w| w[0] - w[1]).filter(|g| *g > 0.7 * body && *g < 2.5 * body).collect::<Vec<_>>();
    gaps.sort_by(f64::total_cmp);
    // The lower quartile: paragraph gaps are the larger ones.
    gaps.get(gaps.len() / 4).copied().unwrap_or(1.2 * body)
}

/// The type size most of the page's letters have.
fn body_size(lines: &[TextLine], fallback: f64) -> f64 {
    let mut by = BTreeMap::<i64, usize>::new();
    for line in lines {
        *by.entry((line.size * 10.).round() as i64).or_default() += line.text.trim().len();
    }
    by.into_iter().max_by_key(|e| e.1).map_or(fallback, |e| e.0 as f64 / 10.)
}

fn page_number(text: &str) -> bool {
    let t = text.trim();
    !t.is_empty() && t.len() <= 12 && t.chars().all(|c| c.is_ascii_digit() || " -–—/|.ivxlIVXL".contains(c))
}
fn undigit(text: &str) -> String {
    text.chars().filter(|c| !c.is_ascii_digit() && !c.is_whitespace()).collect()
}

fn paints(op: &[u8]) -> bool {
    matches!(op, b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*")
}
fn draws(op: &[u8]) -> bool {
    paints(op) || matches!(op, b"Tj" | b"TJ" | b"Do" | b"sh" | b"BI")
}

/// The operator that draws item `n`.
fn drawn_at(s: &Scanned, shows: &[usize], n: usize) -> Option<usize> {
    let item = &s.items[n];
    match item.wrap {
        Some((_, last, _)) => Some(last),
        // Text items stand in the order of the show operators.
        None => shows.get(s.items[..n].iter().filter(|i| i.seg.is_some()).count()).copied(),
    }
}

/// The content with the drawing operators `gone` picks taken out; a painted path stays as a path that paints nothing.
fn without(ops: &[Op], gone: &dyn Fn(usize) -> bool) -> Vec<(std::ops::Range<usize>, Vec<u8>)> {
    ops.iter()
        .enumerate()
        .filter(|(n, op)| draws(&op.op) && gone(*n))
        .map(|(_, op)| (op.span.clone(), if paints(&op.op) { b"n".to_vec() } else { Vec::new() }))
        .collect()
}

/// The resources the operators name, added to `target`'s under their own name or, where that is taken by something
/// else, a new one. `ops` are renamed to match.
fn adopt(document: &mut Document, source: &Page, target: usize, ops: &mut [Op]) -> Result<(), ErrorBody> {
    let unclear = || refused("next_page_font_unsupported", "The next page's resources cannot take what would be carried to it; nothing was changed.");
    let page = page_at(document, target)?;
    let from = source.dict.get(b"Resources").and_then(|v| document.dict(v)).ok_or_else(unclear)?;
    // A page whose resources are inherited or unreadable is not rewritten.
    let mut to = page.dict.get(b"Resources").and_then(|v| document.dict(v)).ok_or_else(unclear)?;
    let mut done = BTreeMap::<(&'static [u8], Vec<u8>), Vec<u8>>::new();
    for op in ops {
        let (set, at): (&'static [u8], usize) = match op.op.as_slice() {
            b"Tf" => (b"Font", 0),
            b"Do" => (b"XObject", 0),
            b"gs" => (b"ExtGState", 0),
            b"cs" | b"CS" => (b"ColorSpace", 0),
            b"sh" => (b"Shading", 0),
            b"scn" | b"SCN" => (b"Pattern", op.operands.len().saturating_sub(1)),
            _ => continue,
        };
        let Some(name) = op.name(at).map(<[u8]>::to_vec) else { continue };
        if set == b"ColorSpace" && matches!(name.as_slice(), b"DeviceGray" | b"DeviceRGB" | b"DeviceCMYK" | b"Pattern") {
            continue;
        }
        let new = match done.get(&(set, name.clone())) {
            Some(new) => new.clone(),
            None => {
                let want = from.get(set).and_then(|v| document.dict(v)).and_then(|d| d.get(&name).cloned()).ok_or_else(unclear)?;
                let mut have = match to.get(set) {
                    Some(v) => document.dict(v).ok_or_else(unclear)?,
                    None => Dict::new(),
                };
                let mut new = name.clone();
                let mut tries = 0;
                while have.get(&new).is_some_and(|h| *h != want && *document.resolve(h) != *document.resolve(&want)) {
                    tries += 1;
                    if tries > 64 {
                        return Err(unclear());
                    }
                    new = [name.as_slice(), format!("_{tries}").as_bytes()].concat();
                }
                if !have.contains(&new) {
                    have.set(new.clone(), want);
                    to.set(set.to_vec(), Object::Dict(have));
                }
                done.insert((set, name.clone()), new.clone());
                new
            }
        };
        if new != name {
            op.operands[at] = Object::Name(new);
        }
    }
    document.update_dict(page.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(to))).map_err(|_| unclear())
}

/// The carried operators go first on the page, so that they are read first; a page painted over a full background
/// takes them right after it, where nothing has changed the graphics state yet.
fn place(document: &mut Document, page: &Page, copy: Vec<u8>, control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    let s = scan(document, page, control)?;
    let behind = s.items.iter().filter(|i| i.background).filter_map(|i| i.wrap.map(|w| w.1)).max();
    let Some(last) = behind else {
        let stream = document.add(Object::Stream(Stream::flate(Dict::new(), &copy)));
        let mut list = crate::insert_text::contents(document, page).ok_or_else(bad)?;
        list.insert(0, Object::Ref(stream));
        return document.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list))).map_err(|_| bad());
    };
    let hidden = || refused("next_page_background", "The next page is painted over a full-page background, which would hide what is carried there; nothing was changed.");
    let ops = s.pieces.parse().ops;
    let (mut depth, mut text, mut marked) = (0i64, false, 0i64);
    for (n, op) in ops.iter().enumerate() {
        match op.op.as_slice() {
            b"q" => depth += 1,
            b"Q" => depth -= 1,
            b"BT" => text = true,
            b"ET" => text = false,
            b"BMC" | b"BDC" => marked += 1,
            b"EMC" => marked -= 1,
            // Outside any group these stay in force for what follows.
            b"cm" | b"W" | b"W*" | b"gs" | b"g" | b"rg" | b"k" | b"G" | b"RG" | b"K" | b"cs" | b"CS" | b"sc" | b"scn" | b"SC" | b"SCN" | b"w" | b"Tc" | b"Tw" | b"Tz" | b"Ts" | b"Tr" if depth == 0 => return Err(hidden()),
            _ => {}
        }
        if n >= last && depth == 0 && !text && marked == 0 {
            let at = op.span.end;
            let bytes = [b"\n".as_slice(), &copy, b"\n"].concat();
            let streams = s.pieces.splice([(at..at, bytes)]);
            return put(document, page, streams);
        }
    }
    Err(hidden())
}

/// What goes on to the next page.
struct Plan {
    layout: Layout,
    /// The items that go, ascending.
    items: Vec<usize>,
    /// Their hull, and the line the page breaks at.
    ink: [f64; 4],
    cut: f64,
    /// How far up they are drawn on the next page, and how far its own text goes down.
    dy: f64,
    room: f64,
    top: f64,
}

fn plan(work: &Work, index: usize, band: &Band, height: f64) -> Result<Plan, ErrorBody> {
    let document = &work.doc;
    let page = page_at(document, index)?;
    let crop = page.crop(document);
    if crop[2] - crop[0] > crop[3] - crop[1] {
        return Err(refused("next_page_slides", "This page is wider than tall, as a slide is, and what stands on it belongs to it; nothing was changed."));
    }
    let shown = |b: [f64; 4]| crate::overlay::displayed_box(&page, document, b).unwrap_or(b);
    let s = scan(document, &page, work.control)?;
    let mut l = layout(&s, band, &[], None)?;
    let size = band.size;
    let lines = source_lines(document, index)?;
    // A page number standing close under the text is footer all the same: nothing moves it or goes below it.
    let foot = crop[1] + 0.15 * (crop[3] - crop[1]);
    for line in lines.iter().filter(|l| l.baseline()[1] < foot && page_number(&l.text) && running(l, &lines, &[], size)) {
        l.zone = l.zone.max(line.rect[3]);
    }
    // What stays at the foot must read as belonging there: body text left behind would fall out of its order.
    let body = body_size(&lines, size);
    let mut around = vec![];
    for other in [index.checked_sub(2), index.checked_sub(1), Some(index + 1), Some(index + 2)].into_iter().flatten() {
        if other < pdfcraft_model::pages(document).len() {
            around.push(source_lines(document, other)?);
        }
    }
    if lines.iter().any(|t| !t.text.trim().is_empty() && t.rect[3] <= l.zone + 0.5 && t.size >= 0.92 * body && !running(t, &lines, &around, size)) {
        return Err(refused("next_page_footer_unclear", "The lines at the foot of this page cannot be told from its text and would be left out of order; nothing was changed."));
    }
    let mut below = vec![];
    for (n, i) in s.items.iter().enumerate() {
        if i.background || i.neutral || i.furniture {
            continue;
        }
        let mut class = classify(i.bbox, &l, band, "");
        if i.kind == Kind::Text && matches!(class, Class::Straddle(_)) && i.bbox[1] + 0.2 * i.size >= band.bottom - 0.5 {
            class = Class::Above;
        }
        match class {
            Class::Move if i.pattern => return Err(named("below_object_unclear", "An object below is painted with a pattern anchored to the page and would not move cleanly; nothing was changed.", i.kind.name(), shown(i.bbox))),
            Class::Move => below.push(n),
            Class::Straddle(why) => return Err(named("below_object_unclear", &format!("Moving the text below would split an object ({why}); nothing was changed."), i.kind.name(), shown(i.bbox))),
            Class::Other if i.bbox[1] < band.bottom - 0.5 && i.bbox[3] > l.zone + 0.5 => {
                return Err(named("next_page_columns", "Something stands beside the column below the paragraph; nothing was changed.", i.kind.name(), shown(i.bbox)));
            }
            _ => {}
        }
    }
    let floor = l.zone + size.max(l.clear);
    let all = work.all && index == work.origin;
    if !all && band.bottom - height < floor {
        return Err(refused("next_page_paragraph_unsupported", "The paragraph itself would have to continue on the next page along with what stands below it, which is not supported; nothing was changed."));
    }
    let lead = leading(&lines, body);
    if two_columns(&s, l.column) {
        return Err(refused("next_page_columns", "The page is set in columns; nothing was changed."));
    }
    let strips = strips(&s, &below, &lines, size);
    let breaks = Breaks { strips: &strips, column: l.column, body, lead };
    // The most that stays: every strip above the break still fits after moving down.
    // What stays must be able to move down where it is; what cannot (clipped, or of unknown width) has to go on.
    let movable = |t: &Strip| {
        t.items.iter().all(|n| {
            let i = &s.items[*n];
            !matches!(i.kind, Kind::Tilted | Kind::Unread) && !i.shaped && reach(i.clip, i.bbox, height)
        })
    };
    let fit = strips.iter().take_while(|t| t.low - height >= floor && movable(t)).count();
    let k = (0..=if all { 0 } else { fit.min(strips.len().saturating_sub(1)) })
        .rev()
        .find(|k| breaks.allowed(*k))
        .ok_or_else(|| whole("What stands below cannot be broken between two pages here (a paragraph, table, formula or heading would be split); nothing was changed.", "text"))?;
    let carried = strips.get(k..).filter(|c| !c.is_empty()).ok_or_else(|| whole("Nothing below the paragraph can continue on the next page.", "bottom margin"))?;
    let kept_body = strips[..k].iter().any(|t| t.row.as_ref().is_some_and(|r| r.size >= 0.92 * body)) || size >= 0.92 * body;
    let set_apart = |t: &Strip| t.row.as_ref().is_some_and(|r| r.size < 0.92 * body);
    let above = k.checked_sub(1).map_or(band.bottom, |k| strips[k].low);
    if kept_body && above - carried[0].top > 0.8 * lead && carried.iter().all(|t| t.row.is_some()) && carried.iter().all(set_apart) {
        return Err(refused("next_page_footnote", "The smaller text at the foot of this page reads as a footnote and stays with it; nothing was changed."));
    }
    let furniture = || refused("next_page_furniture", "What is at the foot of this page reads as a page number or running footer; nothing was changed.");
    let items = {
        let mut items = carried.iter().flat_map(|t| t.items.iter().copied()).collect::<Vec<_>>();
        items.sort_unstable();
        items
    };
    let ink = items.iter().fold(EMPTY, |mut b, n| {
        let r = s.items[*n].bbox;
        hull(&mut b, r[0], r[1]);
        hull(&mut b, r[2], r[3]);
        b
    });
    let top1 = arrive(work, index, &lines, &l, band, body)?;
    let there = source_lines(document, index + 1)?;
    for line in lines.iter().filter(|l| l.baseline()[1] >= ink[1] && l.baseline()[1] <= ink[3]) {
        if line.baseline()[1] < foot && repeats(line, &there) {
            return Err(furniture());
        }
    }
    let gap = (above - carried[0].top).clamp(0.3 * size, 2. * size);
    // Whole points: the carried pixels can then be compared one for one.
    let dy = (top1 - ink[3]).round();
    Ok(Plan { layout: l, items, ink, cut: (above + carried[0].top) / 2., dy, room: (ink[3] - ink[1] + gap).ceil(), top: top1 })
}

/// The same words, numbers aside, at the same height on another page: a running header or footer.
fn repeats(line: &TextLine, other: &[TextLine]) -> bool {
    let text = undigit(&line.text);
    text.len() > 3 && other.iter().any(|t| (t.baseline()[1] - line.baseline()[1]).abs() < 2. && undigit(&t.text) == text)
}

/// Whether `line`'s whole row is page numbers or stands in the same words on one of the `others`: a row of text with a
/// number in it is neither.
fn running(line: &TextLine, lines: &[TextLine], others: &[Vec<TextLine>], size: f64) -> bool {
    let on_row = |t: &&TextLine| !t.text.trim().is_empty() && (t.baseline()[1] - line.baseline()[1]).abs() < 0.6 * size;
    let words = |lines: &[TextLine]| {
        let mut row = lines.iter().filter(on_row).collect::<Vec<_>>();
        row.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
        row.iter().map(|t| undigit(&t.text)).collect::<String>()
    };
    let text = words(lines);
    lines.iter().filter(on_row).all(|t| page_number(&t.text)) || text.len() > 3 && others.iter().any(|o| words(o) == text)
}

/// Whether the page after `index` can take what is carried: the same shape, one column that begins at the same left
/// edge, and nothing that marks a new part of the document. Answers where its own content begins.
fn arrive(work: &Work, index: usize, lines: &[TextLine], l: &Layout, band: &Band, body: f64) -> Result<f64, ErrorBody> {
    let document = &work.doc;
    let pages = pdfcraft_model::pages(document);
    let here = pages.get(index).ok_or_else(bad)?;
    let next = pages.get(index + 1).ok_or_else(|| refused("next_page_missing", "There is no next page to continue on; nothing was changed."))?;
    next::same_shape(document, here, next)?;
    // An added page begins where this page's text does.
    if work.fresh == Some(index + 1) {
        return next::body_top(&scan(document, here, work.control)?, l, &Band { x: band.x, top: here.crop(document)[3], bottom: band.bottom, size: band.size }).ok_or_else(bad);
    }
    let size = band.size;
    let crop = next.crop(document);
    let there = source_lines(document, index + 1)?;
    let s = scan(document, next, work.control)?;
    // Running headers stay above what arrives: they repeat from page to page.
    // Headers may differ between left and right pages, so the pages two away count too.
    let mut others = vec![lines.to_vec()];
    for other in [index.checked_sub(1), Some(index + 2), Some(index + 3)].into_iter().flatten().filter(|n| *n < pages.len()) {
        others.push(source_lines(document, other)?);
    }
    let high = |y: f64| y > crop[3] - 0.25 * (crop[3] - crop[1]);
    let mut down = there.iter().filter(|t| !t.text.trim().is_empty()).collect::<Vec<_>>();
    down.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]));
    // Only from the top down: below the first row of the page's own text nothing is a header.
    let count = down.iter().take_while(|t| high(t.baseline()[1]) && running(t, &there, &others, size)).count();
    let headers = down[..count].iter().map(|t| t.rect).collect::<Vec<_>>();
    if headers.last().zip(down.get(count)).is_some_and(|(h, t)| h[1] - t.rect[3] < 0.5 * size) {
        return Err(refused("next_page_top_unclear", "The next page's top rows cannot be told from a header; nothing was changed."));
    }
    let header = |i: &Item| {
        // A drawing wholly above a running header, such as a crop mark, is header ground too.
        i.furniture
            || i.kind == Kind::Shape && headers.iter().any(|h| i.bbox[1] >= h[1] - size)
            || headers.iter().any(|h| {
                let near = i.bbox[1] < h[3] + 1.5 * size && i.bbox[3] > h[1] - 1.5 * size;
                i.bbox[1] >= h[1] - 0.5 * size && i.bbox[3] <= h[3] + 0.5 * size || i.kind == Kind::Shape && i.bbox[3] - i.bbox[1] <= 2. && near
            })
    };
    let content = s.items.iter().filter(|i| !i.background && !i.neutral && !header(i) && i.bbox[3] > l.zone + 0.5).collect::<Vec<_>>();
    let top1 = content.iter().filter(|i| i.kind == Kind::Text).map(|i| i.bbox[3]).max_by(f64::total_cmp).ok_or_else(|| refused("next_page_empty", "The next page shows no text to continue above; nothing was changed."))?;
    let top1 = content.iter().map(|i| i.bbox[3]).fold(top1, f64::max);
    // A numbered row set apart at the very top that no other page words the same may still be a header: nothing goes
    // above that.
    let rows = there.iter().filter(|t| !t.text.trim().is_empty() && t.rect[1] < top1 + 0.1 && !headers.iter().any(|h| t.rect[1] >= h[1] - 0.5 * size && t.rect[3] <= h[3] + 0.5 * size));
    if let Some(first) = rows.clone().max_by(|a, b| a.baseline()[1].total_cmp(&b.baseline()[1])) {
        let y = first.baseline()[1];
        let numbered = rows.clone().any(|t| (t.baseline()[1] - y).abs() < 0.6 * size && page_number(&t.text));
        let next = rows.map(|t| t.rect[3]).filter(|top| *top < first.rect[1]).max_by(f64::total_cmp);
        if numbered && high(y) && next.is_some_and(|top| first.rect[1] - top >= 1.5 * size) {
            return Err(refused("next_page_top_unclear", "Something stands apart at the top of the next page, as a header does; nothing was changed."));
        }
    }
    // A page whose content begins far down, or with a title, starts something new.
    let usual = next::body_top(&scan(document, here, work.control)?, l, &Band { x: band.x, top: here.crop(document)[3], bottom: band.bottom, size }).ok_or_else(bad)?;
    if top1 < usual.min(crop[3] - 0.15 * (crop[3] - crop[1])) - 2. * size || content.iter().any(|i| i.kind == Kind::Text && i.size > 1.3 * body && i.bbox[3] > top1 - 2. * size) {
        return Err(refused("next_page_top_unclear", "The next page begins with a title or far below the top, as a new part does; nothing was changed."));
    }
    // The left edge of the text, which lists set in a little, and no second column.
    let left = |v: &[TextLine]| v.iter().filter(|t| !t.text.trim().is_empty() && t.baseline()[1] > l.zone && !high(t.baseline()[1])).map(|t| t.rect[0]).min_by(f64::total_cmp);
    if left(lines).zip(left(&there)).is_some_and(|(a, b)| (a - b).abs() > 4. * size) {
        return Err(refused("next_page_columns", "The next page's text column differs from this one's; nothing was changed."));
    }
    let shown = |b: [f64; 4]| crate::overlay::displayed_box(next, document, b).unwrap_or(b);
    let wide = Layout { column: [l.column[0], l.column[1]], zone: l.zone, clear: l.clear, wide: l.wide };
    next::one_column(&s, &wide, band, top1, &shown)?;
    Ok(top1)
}

/// The annotations that stand on the carried part, moved to the next page; returns the objects changed.
fn annotations(document: &mut Document, index: usize, plan: &Plan, size: f64) -> Result<Vec<pdfcraft_cos::ObjRef>, ErrorBody> {
    let (page, other) = (page_at(document, index)?, page_at(document, index + 1)?);
    let entries = crate::annotations::entries(document, &page)?;
    let unclear = |m: &str| refused("next_page_annotation_unsupported", m);
    let mut go = BTreeSet::new();
    for (n, entry) in entries.iter().enumerate() {
        let dict = crate::annotations::dict_for(document, entry)?;
        if dict.name(b"Subtype") == Some(b"Popup") {
            continue;
        }
        let r = rect_of(document, dict.get(b"Rect")).ok_or_else(|| unclear("An annotation has no readable bounds; nothing was changed."))?;
        if r[3] <= plan.layout.zone || (r[1] + r[3]) / 2. >= plan.cut || r[2] <= plan.layout.column[0] || r[0] >= plan.layout.column[1] {
            continue;
        }
        if r[3] > plan.cut + 0.4 * size || entry.as_ref().is_none() {
            return Err(unclear("A link or note lies across the place where the page would break; nothing was changed."));
        }
        if !matches!(dict.name(b"Subtype"), Some(b"Link" | b"Text" | b"FreeText" | b"Highlight" | b"Underline" | b"StrikeOut" | b"Squiggly" | b"Square" | b"Circle" | b"Line" | b"Ink" | b"Polygon" | b"PolyLine" | b"Stamp" | b"Caret")) {
            return Err(unclear("A form field or other object on the carried part cannot go to another page; nothing was changed."));
        }
        go.insert(n);
        if let Some(popup) = dict.reference(b"Popup") {
            go.extend(entries.iter().position(|e| e.as_ref() == Some(popup)));
        }
    }
    if go.is_empty() {
        return Ok(vec![]);
    }
    let mut moved = vec![];
    for n in &go {
        let r = entries[*n].as_ref().ok_or_else(bad)?;
        let mut dict = crate::annotations::dict_for(document, &entries[*n])?;
        for key in [b"Rect".as_slice(), b"QuadPoints", b"Vertices", b"L", b"CL"] {
            if let Some(value) = dict.get(key).cloned() {
                dict.set(key.to_vec(), offset(document, &value, [0., plan.dy]));
            }
        }
        if let Some(Object::Array(lists)) = dict.get(b"InkList").cloned() {
            dict.set(b"InkList".to_vec(), Object::Array(lists.iter().map(|v| offset(document, v, [0., plan.dy])).collect()));
        }
        if dict.contains(b"P") {
            dict.set(b"P".to_vec(), Object::Ref(other.obj));
        }
        document.set(r, Object::Dict(dict));
        moved.push(r);
    }
    let stay = entries.iter().enumerate().filter(|(n, _)| !go.contains(n)).map(|e| e.1.clone()).collect::<Vec<_>>();
    let mut there = crate::annotations::entries(document, &other)?;
    there.extend(moved.iter().map(|r| Object::Ref(*r)));
    for (at, list) in [(page.obj, stay), (other.obj, there)] {
        document.update_dict(at, |d| d.set(b"Annots".to_vec(), Object::Array(list))).map_err(|_| bad())?;
    }
    Ok(moved)
}

/// What a page draws, one entry an operator: its kind, its place and, for text, the bytes it shows.
fn drawing(document: &Document, index: usize, control: Option<&ExecutionControl>) -> Result<Vec<(Kind, [f64; 4], Vec<u8>)>, ErrorBody> {
    let s = scan(document, &page_at(document, index)?, control)?;
    let ops = s.pieces.parse().ops;
    let mut shown = ops.iter().filter(|op| matches!(op.op.as_slice(), b"Tj" | b"TJ")).map(|op| {
        let strings = op.operands.iter().flat_map(|o| match o {
            Object::Array(a) => a.clone(),
            o => vec![o.clone()],
        });
        strings.filter_map(|o| o.as_string().map(|s| s.bytes.clone())).flatten().collect::<Vec<_>>()
    });
    Ok(s.items.iter().map(|i| (i.kind, i.bbox, i.seg.map(|_| shown.next().unwrap_or_default()).unwrap_or_default())).collect())
}

/// Every letter, picture and rule of the two pages is where the plan puts it, once, and the carried part looks as it
/// did.
fn verify(before: &Document, after: &Document, index: usize, plan: &Plan, gone: &[bool], control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    let (old, old1) = (drawing(before, index, control)?, drawing(before, index + 1, control)?);
    let (new, new1) = (drawing(after, index, control)?, drawing(after, index + 1, control)?);
    let carried = old.iter().zip(gone).filter(|(_, g)| **g).map(|(i, _)| {
        let mut i = i.clone();
        (i.1[1], i.1[3]) = (i.1[1] + plan.dy, i.1[3] + plan.dy);
        i
    });
    let want = old.iter().zip(gone).filter(|(_, g)| !**g).map(|(i, _)| i.clone()).collect::<Vec<_>>();
    let want1 = carried.chain(old1).collect::<Vec<_>>();
    // The carried part is read first; what is painted behind the next page stays in front of it.
    for (want, mut have) in [(want, new), (want1, new1)] {
        let mut missing = want.len() != have.len();
        for item in &want {
            match have.iter().position(|h| h.0 == item.0 && h.2 == item.2 && h.1.iter().zip(item.1).all(|(a, b)| (a - b).abs() < 0.05)) {
                Some(at) => {
                    have.swap_remove(at);
                }
                None => missing = true,
            }
        }
        if missing {
            return Err(flaw("The carried part did not read back once, on the page it was carried to."));
        }
    }
    // The carried part, pixel for pixel; a point is a pixel here.
    let (page, other) = (page_at(before, index)?, page_at(after, index + 1)?);
    let ink = [plan.ink[0], plan.ink[1], plan.ink[2], plan.ink[3]];
    let a = crate::overlay::displayed_box(&page, before, ink)?;
    let b = crate::overlay::displayed_box(&other, after, [ink[0], ink[1] + plan.dy, ink[2], ink[3] + plan.dy])?;
    let ((w, h, was), (w1, h1, now)) = (crate::text_edit::rgba(before, index)?, crate::text_edit::rgba(after, index + 1)?);
    let (columns, rows) = (a[0].max(0.) as usize..(a[2].ceil() as usize).min(w as usize), a[1].max(0.) as usize..(a[3].ceil() as usize).min(h as usize));
    let shift = (b[1] - a[1]).round() as i64;
    let mut differ = 0usize;
    for y in rows {
        let to = usize::try_from(y as i64 + shift).ok().filter(|y| *y < h1 as usize).ok_or_else(|| flaw("The carried part would leave the next page."))?;
        for x in columns.clone() {
            let (p, q) = ((y * w as usize + x) * 4, (to * w1 as usize + x) * 4);
            if was.get(p..p + 4).zip(now.get(q..q + 4)).is_none_or(|(p, q)| p.iter().zip(q).any(|(p, q)| p.abs_diff(*q) > 8)) {
                differ += 1;
            }
        }
    }
    if w != w1 || differ > 0 {
        return Err(flaw("The carried part does not look on the next page as it did.").detail("changed_pixels", json!(differ)));
    }
    Ok(())
}

impl Work<'_> {
    /// Page `index` is too full for what stands below `band.bottom` to move down by `height`: its lowest part goes
    /// on to the next page and the rest moves down.
    pub(super) fn carry(&mut self, index: usize, band: &Band, height: f64) -> Result<(), ErrorBody> {
        if index + 1 - self.origin >= PAGES {
            return Err(refused("next_page_limit", "The change would run over more than four pages; nothing was changed."));
        }
        if let Some(control) = self.control {
            control.check()?;
        }
        let band = &Band { x: text_width(self, index, band.x)?, ..band.clone() };
        let plan = plan(self, index, band, height)?;
        self.room(index + 1, band.x, band.size, plan.top + 0.5, plan.room)?;
        let before = super::saved(&self.doc)?;
        let page = page_at(&before, index)?;
        let other = page_at(&before, index + 1)?;
        let shown = |b: [f64; 4]| crate::overlay::displayed_box(&other, &before, b).unwrap_or(b);
        // Where the carried part lands, nothing else may stand.
        let standing = drawn_boxes(&before, &other, self.control)?;
        let s = scan(&before, &page, self.control)?;
        for n in &plan.items {
            let r = s.items[*n].bbox;
            let r = [r[0] + 0.6, r[1] + plan.dy + 0.6, r[2] - 0.6, r[3] + plan.dy - 0.6];
            if standing.iter().any(|b| r[0] < b[2] && b[0] < r[2] && r[1] < b[3] && b[1] < r[3]) {
                return Err(named("next_page_obstacle", "The carried part would overlap what stands on the next page; nothing was changed.", s.items[*n].kind.name(), shown(r)));
            }
        }
        let ops = s.pieces.parse().ops;
        let shows = ops.iter().enumerate().filter(|(_, op)| matches!(op.op.as_slice(), b"Tj" | b"TJ")).map(|(n, _)| n).collect::<Vec<_>>();
        let unreadable = || refused("next_page_content_unsupported", "This page's content cannot be split between two pages safely; nothing was changed.");
        if shows.len() != s.items.iter().filter(|i| i.seg.is_some()).count() {
            return Err(unreadable());
        }
        let (mut depth, mut text) = (0i64, 0i64);
        for op in &ops {
            match op.op.as_slice() {
                b"q" => depth += 1,
                b"Q" => depth -= 1,
                b"BT" => text += 1,
                b"ET" => text -= 1,
                // Text used as a clip.
                b"Tr" if op.num(0).is_some_and(|m| m >= 4.) => return Err(unreadable()),
                _ => {}
            }
            if depth < 0 {
                return Err(unreadable());
            }
        }
        if depth != 0 || text != 0 {
            return Err(unreadable());
        }
        // A run of text goes or stays as a whole.
        let mut runs = vec![None::<bool>; s.segs.len()];
        for (n, item) in s.items.iter().enumerate() {
            let (Some(seg), false) = (item.seg, item.neutral) else { continue };
            let goes = plan.items.binary_search(&n).is_ok();
            if runs[seg].replace(goes).is_some_and(|was| was != goes) {
                return Err(whole("One run of text stands on both sides of the place where the page would break; nothing was changed.", "text"));
            }
        }
        let mut gone = BTreeSet::new();
        for (n, item) in s.items.iter().enumerate() {
            if plan.items.binary_search(&n).is_ok() || item.seg.is_some_and(|seg| runs[seg] == Some(true)) {
                gone.insert(drawn_at(&s, &shows, n).ok_or_else(unreadable)?);
            }
        }
        let mut result = before.clone();
        let moved = annotations(&mut result, index, &plan, band.size)?;
        let follow = tagging::carry_over(&mut result, index, index + 1, &ops, &gone, &moved, &mut self.objects)?;
        // The page without the carried part, and without the tags that went with it.
        let mut edits = without(&ops, &|n| gone.contains(&n));
        edits.extend(follow.emptied.iter().map(|n| (ops[*n].span.clone(), Vec::new())));
        edits.sort_by_key(|e| e.0.start);
        put(&mut result, &page, s.pieces.splice(edits))?;
        // The carried part, as the page's own operators with all else they draw left out.
        let mut copy = vec![Op::new("q", vec![]), Op::new("cm", [1., 0., 0., 1., 0., plan.dy].map(num).to_vec())];
        copy.extend(follow.copy);
        copy.push(Op::new("Q", vec![]));
        adopt(&mut result, &page, index + 1, &mut copy)?;
        let target = page_at(&result, index + 1)?;
        place(&mut result, &target, serialize_ops(&copy), self.control)?;
        self.objects.extend(destinations(&mut result, &page, target.obj, &|y| (y <= plan.cut && y > plan.layout.zone).then_some(y + plan.dy), None, band.size)?);
        let result = super::saved(&result)?;
        // Nothing but the carried part left the page: a glyph reaching out of its measured box would show here.
        crate::text_edit::pixel_guard(&before, &result, index, crate::overlay::displayed_box(&page, &before, plan.ink)?)?;
        let taken = (0..s.items.len()).map(|n| drawn_at(&s, &shows, n).is_some_and(|at| gone.contains(&at))).collect::<Vec<_>>();
        verify(&before, &result, index, &plan, &taken, self.control)?;
        self.doc = result;
        self.objects.extend([page.obj.num, target.obj.num]);
        self.objects.extend(moved.iter().map(|r| r.num));
        self.touched.extend([index, index + 1]);
        // What stays moves down as any text below does, by the layout the page had with all of it.
        match super::lowered_page(&self.doc, index, band, height, self.control, None, None, Some(&plan.layout)) {
            Ok((shifted, done)) => {
                self.doc = shifted;
                self.objects.extend(done.objects);
                self.mark(index, 0, 0., done.area);
            }
            Err(e) if e.reason == "below_nothing" => {}
            Err(e) => return Err(e),
        }
        let ink = [plan.ink[0], plan.ink[1] + plan.dy, plan.ink[2], plan.ink[3] + plan.dy];
        let rows = source_lines(&before, index)?
            .iter()
            .filter(|l| !l.text.trim().is_empty() && l.baseline()[1] >= plan.ink[1] && l.baseline()[1] <= plan.ink[3])
            .count();
        self.mark(index, 0, 0., plan.ink);
        self.mark(index + 1, rows, plan.room, ink);
        self.carried.0 += rows;
        self.carried.1 += plan.room;
        Ok(())
    }
}

