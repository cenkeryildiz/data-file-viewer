//! Tables and columns. The cell a paragraph stands in is read from the rules and boxes drawn around it, and only
//! from paths that stand alone (one rectangle or one upright segment, no clip, no pattern): text is wrapped at the
//! cell, and a row that needs more height grows as a whole. Its lower rule(s) and what is below go down by the
//! added height with the motion planner of `below.rs`; the rules that run through the row (sides, cell boxes) are
//! lengthened at their lower end. Cells beside it keep their text and places. A cell may span columns or rows
//! when all of its sides are drawn and nothing enters it; a cell that spans down past the growing row keeps its
//! contents. Table tags must agree with that grid, and their /BBox follows it. A grid whose rules are not owned
//! one by one is refused by name, and so is a table without consent.
use super::{Band, Class, Item, Kind, Scanned, scan};
use crate::fallback::refused;
use crate::text_edit::{Anchor, visible_end};
use crate::verify::failure;
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Op, num};
use pdfcraft_cos::{Dict, Document, ObjRef, Object};
use pdfcraft_edit::text::TextLine;
use pdfcraft_model::Page;
use serde_json::{Value, json};
use std::collections::HashMap;

pub(crate) const MERGED: &str = "table_merged_unsupported";
pub(crate) const GROWTH: &str = "table_growth_unsupported";
pub(crate) const TAGS: &str = "table_tags_disagree";
pub(crate) const ALIGNMENT: &str = "table_alignment_unsupported";
/// A link whose sides are this close (points) to a cell's sides covers that cell.
const FILLS: f64 = 4.;
/// Rules this close (points) touch, and a text box this close to a rule is on its side.
const TOL: f64 = 1.5;
/// A filled rectangle at most this thick, and three times longer, is a rule.
const THIN: f64 = 2.5;
// shortcut: pages with more rule/box sides than this are not read as tables (pairwise contact test), when a sweep over sorted sides is worth it.
const MAX_EDGES: usize = 2500;

/// One side of a rule or box, as the line it lies on and the stretch it covers.
#[derive(Clone, Copy, Debug)]
struct Edge {
    horizontal: bool,
    at: f64,
    span: [f64; 2],
    item: usize,
}
impl Edge {
    fn bbox(&self) -> [f64; 4] {
        if self.horizontal { [self.span[0], self.at, self.span[1], self.at] } else { [self.at, self.span[0], self.at, self.span[1]] }
    }
}
/// A path of its own: one rectangle or one segment, in page space.
enum Path {
    Rect([f64; 4]),
    Line([f64; 4]),
}
/// The path an item draws when it is one upright rectangle or segment with nothing around it, and whether it is stroked.
fn owned(item: &Item, ops: &[Op]) -> Option<(Path, bool)> {
    let (first, last, [a, b, c, d, e, f]) = item.wrap?;
    if item.kind != Kind::Shape || item.background || item.pattern || item.shaped || item.clip.is_some() || b.abs() > 1e-9 || c.abs() > 1e-9 || a <= 0. || d <= 0. {
        return None;
    }
    let stroked = matches!(ops.get(last)?.op.as_slice(), b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
    let head = ops.get(first)?;
    let path = match last.checked_sub(first)? {
        1 if head.is("re") => {
            let [x, y, w, h] = head.nums::<4>()?;
            let (x0, x1, y0, y1) = (x * a + e, (x + w) * a + e, y * d + f, (y + h) * d + f);
            Path::Rect([x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)])
        }
        2 if head.is("m") && ops.get(first + 1)?.is("l") => {
            let [x0, y0] = head.nums::<2>()?;
            let [x1, y1] = ops[first + 1].nums::<2>()?;
            Path::Line([x0 * a + e, y0 * d + f, x1 * a + e, y1 * d + f])
        }
        _ => return None,
    };
    Some((path, stroked))
}
/// The vertical stretch a path covers; a thin filled rectangle lying flat is a line.
fn extent(path: &Path, stroked: bool) -> [f64; 2] {
    match *path {
        Path::Line([_, y0, _, y1]) => [y0.min(y1), y0.max(y1)],
        Path::Rect([x0, y0, x1, y1]) => {
            if !stroked && y1 - y0 <= THIN && x1 - x0 >= 3. * (y1 - y0) { [(y0 + y1) / 2.; 2] } else { [y0, y1] }
        }
    }
}
fn sides(item: usize, path: &Path, stroked: bool, out: &mut Vec<Edge>) {
    let mut put = |horizontal: bool, at: f64, a: f64, b: f64| out.push(Edge { horizontal, at, span: [a, b], item });
    match *path {
        Path::Line([x0, y0, x1, y1]) => {
            if (y0 - y1).abs() <= 0.01 && (x0 - x1).abs() > 0.01 {
                put(true, y0, x0.min(x1), x0.max(x1));
            } else if (x0 - x1).abs() <= 0.01 && (y0 - y1).abs() > 0.01 {
                put(false, x0, y0.min(y1), y0.max(y1));
            }
        }
        Path::Rect([x0, y0, x1, y1]) => {
            let (w, h) = (x1 - x0, y1 - y0);
            if stroked {
                put(true, y0, x0, x1);
                put(true, y1, x0, x1);
                put(false, x0, y0, y1);
                put(false, x1, y0, y1);
            } else if h <= THIN && w >= 3. * h {
                put(true, (y0 + y1) / 2., x0, x1);
            } else if w <= THIN && h >= 3. * w {
                put(false, (x0 + x1) / 2., y0, y1);
            }
        }
    }
}
fn edges(s: &Scanned, ops: &[Op]) -> Vec<Edge> {
    let mut out = vec![];
    for (n, item) in s.items.iter().enumerate() {
        if let Some((path, stroked)) = owned(item, ops) {
            sides(n, &path, stroked, &mut out);
        }
    }
    out
}

/// The cell around a frame, as the sides of the group of touching rules it stands in.
struct Found {
    /// Left, bottom, right, top, on the rules' own lines.
    cell: [f64; 4],
    /// The horizontal reach of the whole group, and the vertical one.
    x: [f64; 2],
    y: [f64; 2],
    members: Vec<usize>,
    /// The sides of the group.
    lines: Vec<Edge>,
    /// Rules continue past the cell: it is one of several, not a box of its own.
    table: bool,
    /// The cell is not proven: a side is not drawn all the way, or a line of the grid ends inside it.
    unclear: bool,
    area: f64,
}
/// The nearest sides of `lines` around `p`, as a cell.
fn cell_in(lines: &[Edge], p: [f64; 4]) -> Option<[f64; 4]> {
    let tall = |e: &&Edge| !e.horizontal && e.span[0] <= p[1] + TOL && e.span[1] >= p[3] - TOL;
    let wide = |e: &&Edge| e.horizontal && e.span[0] <= p[0] + TOL && e.span[1] >= p[2] - TOL;
    let left = lines.iter().filter(tall).filter(|e| e.at <= p[0] + TOL).map(|e| e.at).max_by(f64::total_cmp)?;
    let right = lines.iter().filter(tall).filter(|e| e.at >= p[2] - TOL).map(|e| e.at).min_by(f64::total_cmp)?;
    let bottom = lines.iter().filter(wide).filter(|e| e.at <= p[1] + TOL).map(|e| e.at).max_by(f64::total_cmp)?;
    let top = lines.iter().filter(wide).filter(|e| e.at >= p[3] - TOL).map(|e| e.at).min_by(f64::total_cmp)?;
    (right - left > 2. * TOL && top - bottom > 2. * TOL).then_some([left, bottom, right, top])
}
/// Whether the cell is proven: its four sides are drawn over their whole length and no line of the grid enters it.
fn proven(lines: &[Edge], c: [f64; 4]) -> bool {
    let side = |horizontal: bool, at: f64, from: f64, to: f64| {
        let mut spans = lines.iter().filter(|e| e.horizontal == horizontal && (e.at - at).abs() <= TOL).map(|e| e.span).collect::<Vec<_>>();
        spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
        spans.iter().fold(from, |reached, s| if s[0] <= reached + TOL { reached.max(s[1]) } else { reached }) >= to - TOL
    };
    let enters = |e: &Edge| {
        let (across, along) = if e.horizontal { ([c[1], c[3]], [c[0], c[2]]) } else { ([c[0], c[2]], [c[1], c[3]]) };
        e.at > across[0] + TOL && e.at < across[1] - TOL && e.span[1].min(along[1]) - e.span[0].max(along[0]) > TOL
    };
    side(true, c[1], c[0], c[2]) && side(true, c[3], c[0], c[2]) && side(false, c[0], c[1], c[3]) && side(false, c[2], c[1], c[3])
        && !lines.iter().any(enters)
}
/// The cells that stand on the rule at `rule` or span down past it, across the table. `None` when one is not proven.
fn row_cells(lines: &[Edge], x: [f64; 2], rule: f64) -> Option<Vec<[f64; 4]>> {
    let mut at = lines.iter().filter(|e| !e.horizontal && e.span[0] <= rule + TOL && e.span[1] > rule + TOL).map(|e| e.at).chain(x).collect::<Vec<_>>();
    at.sort_by(f64::total_cmp);
    at.dedup_by(|b, a| *b - *a <= TOL);
    let mut cells = vec![];
    for w in at.windows(2) {
        // A sliver just above the rule: the cell around it ends on the rule, or lower when it spans rows.
        let probe = [w[0] + TOL, rule + 0.1, w[1] - TOL, rule + 2. * TOL + 0.2];
        if w[1] - w[0] <= 2. * TOL {
            continue;
        }
        let Some(cell) = cell_in(lines, probe) else { continue };
        if !proven(lines, cell) {
            return None;
        }
        cells.push(cell);
    }
    Some(cells)
}
fn inside(c: [f64; 4], b: [f64; 4]) -> bool {
    b[0] >= c[0] - TOL && b[2] <= c[2] + TOL && b[1] >= c[1] - TOL && b[3] <= c[3] + TOL
}
fn locate(all: &[Edge], p: [f64; 4]) -> Option<Found> {
    let n = all.len();
    if n == 0 || n > MAX_EDGES {
        return None;
    }
    fn root(parent: &mut [usize], mut i: usize) -> usize {
        while parent[i] != i {
            parent[i] = parent[parent[i]];
            i = parent[i];
        }
        i
    }
    let mut parent = (0..n).collect::<Vec<_>>();
    let boxes = all.iter().map(Edge::bbox).collect::<Vec<_>>();
    for a in 0..n {
        for b in a + 1..n {
            let (x, y) = (&boxes[a], &boxes[b]);
            if x[0] <= y[2] + TOL && x[2] >= y[0] - TOL && x[1] <= y[3] + TOL && x[3] >= y[1] - TOL {
                let (ra, rb) = (root(&mut parent, a), root(&mut parent, b));
                parent[ra] = rb;
            }
        }
    }
    let roots = (0..n).map(|i| root(&mut parent, i)).collect::<Vec<_>>();
    let mut best: Option<Found> = None;
    let mut done: Vec<usize> = vec![];
    for &r in &roots {
        if done.contains(&r) {
            continue;
        }
        done.push(r);
        let mine = all.iter().zip(&roots).filter(|(_, g)| **g == r).map(|(e, _)| *e).collect::<Vec<_>>();
        let Some(cell) = cell_in(&mine, p) else { continue };
        let area = (cell[2] - cell[0]) * (cell[3] - cell[1]);
        if best.as_ref().is_some_and(|b| b.area <= area) {
            continue;
        }
        let table = mine.iter().any(|e| {
            if e.horizontal { e.span[0] < cell[0] - TOL || e.span[1] > cell[2] + TOL } else { e.span[0] < cell[1] - TOL || e.span[1] > cell[3] + TOL }
        });
        let unclear = !proven(&mine, cell);
        let reach = mine.iter().map(Edge::bbox).fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |a, b| {
            [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
        });
        let mut members = mine.iter().map(|e| e.item).collect::<Vec<_>>();
        members.sort_unstable();
        members.dedup();
        best = Some(Found { cell, x: [reach[0], reach[2]], y: [reach[1], reach[3]], members, lines: mine, table, unclear, area });
    }
    best
}

/// The table cell around the paragraph frame `[left, bottom, right, top]`, with the row it stands in.
pub(super) struct Cell {
    pub(super) frame: [f64; 4],
    /// The horizontal reach of the table.
    x: [f64; 2],
    /// The line of the rule under the row.
    rule: f64,
    members: Vec<usize>,
    /// The cells that end on that rule or span down past it: all of them get taller with the row.
    row: Vec<[f64; 4]>,
}
/// The cell the frame stands in when the page draws a table there. A cell whose extent the grid does not prove, a
/// table whose rules or boxes are not all owned one by one, and tags that say otherwise are refused.
pub(super) fn find(document: &Document, index: usize, frame: [f64; 4], control: Option<&ExecutionControl>) -> Result<Option<Cell>, ErrorBody> {
    let Some(page) = pdfcraft_model::pages(document).into_iter().nth(index) else { return Ok(None) };
    // A page the mover cannot read has no table to grow; its own refusals stand.
    let Ok(s) = scan(document, &page, control) else { return Ok(None) };
    let ops = s.pieces.parse().ops;
    let Some(found) = locate(&edges(&s, &ops), frame) else { return Ok(None) };
    if !found.table {
        return Ok(None);
    }
    let unclear = || refused(MERGED, "The table's rules do not show clearly where this cell or one beside it begins and ends; nothing was changed.");
    if found.unclear {
        return Err(unclear());
    }
    let [left, bottom, right, top] = found.cell;
    let row = row_cells(&found.lines, found.x, bottom).ok_or_else(unclear)?;
    for (n, item) in s.items.iter().enumerate() {
        if item.kind != Kind::Shape || item.background || found.members.binary_search(&n).is_ok() || owned(item, &ops).is_some() {
            continue;
        }
        let b = item.bbox;
        let on_rule = b[0] <= found.x[1] + TOL && b[2] >= found.x[0] - TOL && b[1] <= bottom + TOL && b[3] >= bottom - TOL;
        let in_cell = b[0] < right && b[2] > left && b[1] < top && b[3] > bottom;
        if on_rule || in_cell {
            return Err(refused(GROWTH, "A drawing here shares, clips or joins the table's rules, so they cannot be moved one by one; nothing was changed.")
                .detail("object", json!("graphics"))
                .detail("at", json!(b)));
        }
    }
    tagged(document, index, &page, &s, &ops, &found)?;
    Ok(Some(Cell { frame: found.cell, x: found.x, rule: bottom, members: found.members, row }))
}

/// The marked-content id each show operator of the page stands in, in order.
fn show_ids(document: &Document, page: &Page, ops: &[Op]) -> Vec<Option<i64>> {
    let named = page.dict.get(b"Resources").and_then(|r| document.dict(r)).and_then(|r| document.dict(r.get(b"Properties")?));
    let (mut stack, mut out) = (Vec::<Option<i64>>::new(), vec![]);
    for op in ops {
        match op.op.as_slice() {
            b"BDC" => stack.push(
                match op.operands.get(1) {
                    Some(Object::Dict(d)) => Some(d.clone()),
                    Some(Object::Name(name)) => named.as_ref().and_then(|p| document.dict(p.get(name)?)),
                    _ => None,
                }
                .and_then(|d| d.int(b"MCID")),
            ),
            b"BMC" => stack.push(None),
            b"EMC" => {
                stack.pop();
            }
            b"Tj" | b"TJ" => out.push(stack.iter().rev().find_map(|m| *m)),
            _ => {}
        }
    }
    out
}
/// The number of grid columns (`horizontal == false`) or rows a cell covers.
fn spanned(lines: &[Edge], c: [f64; 4], horizontal: bool) -> i64 {
    let (from, to) = if horizontal { (c[1], c[3]) } else { (c[0], c[2]) };
    let mut at = lines.iter().filter(|e| e.horizontal == horizontal && e.at > from + TOL && e.at < to - TOL).map(|e| e.at).collect::<Vec<_>>();
    at.sort_by(f64::total_cmp);
    at.dedup_by(|b, a| *b - *a <= TOL);
    at.len() as i64 + 1
}
/// An entry of an element's /A attribute objects.
// shortcut: class map attributes (/C) are not read, when a producer puts spans or bounds there.
fn attribute(document: &Document, element: &Dict, key: &[u8]) -> Option<Object> {
    let a = document.resolve(element.get(b"A")?);
    let all = match a.as_ref() {
        Object::Array(v) => v.clone(),
        o => vec![o.clone()],
    };
    all.iter().find_map(|o| document.dict(o)?.get(key).cloned())
}
/// Where the page's table has TH/TD elements, they must stand on the grid: one cell each, its spans as declared,
/// the cells of a TR starting on one rule, and the whole table on this page.
fn tagged(document: &Document, index: usize, page: &Page, s: &Scanned, ops: &[Op], found: &Found) -> Result<(), ErrorBody> {
    let tags = pdfcraft_a11y::tags(document);
    if tags.is_empty() {
        return Ok(());
    }
    let no = || refused(TAGS, "The table's tags do not agree with its drawn grid; nothing was changed.");
    let map = crate::structure::role_map(document);
    let by = tags.iter().map(|t| (t.object, t)).collect::<HashMap<_, _>>();
    // The element itself or its nearest ancestor with one of the roles.
    let up = |from: ObjRef, roles: &[&[u8]]| {
        let mut at = Some(from);
        for _ in 0..64 {
            let t = by.get(&at?)?;
            if roles.contains(&crate::structure::standard(document, &map, t.kind.as_bytes()).as_slice()) {
                return Some(t.object);
            }
            at = t.parent;
        }
        None
    };
    let pages = pdfcraft_model::pages(document).iter().enumerate().map(|(i, p)| (p.obj, i)).collect::<HashMap<_, _>>();
    let mut owner = HashMap::new();
    for t in &tags {
        let Some(cell) = up(t.object, &[b"TD", b"TH"]) else { continue };
        let (kids, more) = crate::structure::children(document, &document.dict(&Object::Ref(t.object)).ok_or_else(no)?, t.page, &pages);
        if more {
            return Err(no());
        }
        for k in kids {
            if k["page"].as_u64() == Some(index as u64)
                && let Some(id) = k["mcid"].as_i64()
            {
                owner.insert(id, cell);
            }
        }
    }
    let ids = show_ids(document, page, ops);
    let mut placed: Vec<(ObjRef, [f64; 4])> = vec![];
    let mut untagged = false;
    for (item, id) in s.items.iter().filter(|i| i.seg.is_some()).zip(&ids) {
        let b = item.bbox;
        let (cx, cy) = ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.);
        if item.neutral || cx < found.x[0] || cx > found.x[1] || cy < found.y[0] || cy > found.y[1] {
            continue;
        }
        let Some(element) = id.and_then(|id| owner.get(&id).copied()) else {
            untagged |= inside(found.cell, [cx, cy, cx, cy]);
            continue;
        };
        let at = cell_in(&found.lines, b).ok_or_else(no)?;
        let same = |c: &[f64; 4]| c.iter().zip(at).all(|(a, b)| (a - b).abs() <= TOL);
        match placed.iter().find(|p| p.0 == element) {
            Some(p) if same(&p.1) => {}
            Some(_) => return Err(no()),
            None if placed.iter().any(|p| same(&p.1)) => return Err(no()),
            None => placed.push((element, at)),
        }
    }
    if placed.is_empty() {
        return Ok(());
    }
    if untagged {
        return Err(no());
    }
    let mut tops: HashMap<ObjRef, f64> = HashMap::new();
    let mut tables = vec![];
    for (element, c) in &placed {
        let d = document.dict(&Object::Ref(*element)).ok_or_else(no)?;
        for (key, horizontal) in [(b"ColSpan".as_slice(), false), (b"RowSpan", true)] {
            if attribute(document, &d, key).and_then(|o| document.resolve(&o).as_f64()).unwrap_or(1.) != spanned(&found.lines, *c, horizontal) as f64 {
                return Err(no());
            }
        }
        if let Some(tr) = up(*element, &[b"TR"])
            && (*tops.entry(tr).or_insert(c[3]) - c[3]).abs() > TOL
        {
            return Err(no());
        }
        tables.extend(up(*element, &[b"Table"]));
    }
    if tags.iter().any(|t| t.page.is_some_and(|p| p != index) && up(t.object, &[b"Table"]).is_some_and(|table| tables.contains(&table))) {
        return Err(refused(GROWTH, "This table goes on over other pages, so its rows cannot grow on one of them; nothing was changed."));
    }
    Ok(())
}

/// The structure elements' /BBox attributes after the row under `cell` grew by `height`: what stands below the
/// row's rule goes down, what reaches it from above (cells, rows, the table) gets taller. The changed objects are
/// returned with what each must read back as.
pub(super) fn rebound(document: &mut Document, index: usize, cell: &Cell, zone: f64, height: f64) -> Result<Vec<(ObjRef, Dict)>, ErrorBody> {
    let shared = || refused(GROWTH, "The table's tag bounds are stored in a way that cannot be updated one by one; nothing was changed.");
    let tags = pdfcraft_a11y::tags(document);
    let mut uses: HashMap<ObjRef, usize> = HashMap::new();
    for t in &tags {
        let a = document.dict(&Object::Ref(t.object)).and_then(|d| d.get(b"A").cloned());
        let all = match a {
            Some(Object::Array(v)) => v,
            other => other.into_iter().collect(),
        };
        all.iter().filter_map(Object::as_ref).for_each(|r| *uses.entry(r).or_default() += 1);
    }
    let lower = |attributes: &Dict| -> Option<Dict> {
        let b = super::rect_of(document, attributes.get(b"BBox"))?;
        let r = cell.rule;
        if b[2] <= cell.x[0] + TOL || b[0] >= cell.x[1] - TOL || b[1] < zone {
            return None;
        }
        // What a spanning cell holds stays with it.
        if b[3] <= r + TOL && cell.row.iter().any(|c| c[1] < r - TOL && inside(*c, b)) {
            return None;
        }
        let top = if b[3] <= r + TOL { b[3] - height } else if b[1] <= r + TOL { b[3] } else { return None };
        let mut new = attributes.clone();
        new.set(b"BBox".to_vec(), Object::Array([b[0], b[1] - height, b[2], top].map(num).to_vec()));
        Some(new)
    };
    // Whether all of an element stands on this page: a table element often has no /Pg of its own.
    let mut here: HashMap<ObjRef, bool> = HashMap::new();
    for t in tags.iter().rev() {
        if let Some(p) = t.page {
            *here.entry(t.object).or_insert(true) &= p == index;
        }
        if let (Some(parent), Some(all)) = (t.parent, here.get(&t.object).copied()) {
            *here.entry(parent).or_insert(true) &= all;
        }
    }
    let mut planned: Vec<(ObjRef, Dict)> = vec![];
    for t in tags.iter().filter(|t| here.get(&t.object) == Some(&true)) {
        let Some(mut element) = document.dict(&Object::Ref(t.object)) else { continue };
        let Some(a) = element.get(b"A").cloned() else { continue };
        // One attribute object: changed where it is kept, or in the element's own dictionary.
        let mut one = |o: &Object| -> Result<Option<Object>, ErrorBody> {
            let Some(new) = document.dict(o).and_then(|d| lower(&d)) else { return Ok(None) };
            match o.as_ref() {
                Some(r) if uses.get(&r) == Some(&1) => {
                    planned.push((r, new));
                    Ok(None)
                }
                Some(_) => Err(shared()),
                None => Ok(Some(Object::Dict(new))),
            }
        };
        let changed = match &a {
            Object::Array(v) => {
                let mut v = v.clone();
                let mut any = false;
                for o in &mut v {
                    if let Some(new) = one(o)? {
                        *o = new;
                        any = true;
                    }
                }
                any.then_some(Object::Array(v))
            }
            Object::Ref(_) if matches!(document.resolve(&a).as_ref(), Object::Array(_)) => return Err(shared()),
            o => one(o)?,
        };
        if let Some(changed) = changed {
            element.set(b"A".to_vec(), changed);
            planned.push((t.object, element));
        }
    }
    for (r, d) in &planned {
        document.set(*r, Object::Dict(d.clone()));
    }
    Ok(planned)
}
/// Every structure element reads back as it was, but for the planned bounds.
pub(super) fn structure_kept(before: &Document, after: &Document, planned: &[(ObjRef, Dict)]) -> Result<(), ErrorBody> {
    let (a, b) = (pdfcraft_a11y::tags(before), pdfcraft_a11y::tags(after));
    let kept = |r: ObjRef, expected: Option<Dict>| {
        let expected = planned.iter().find(|p| p.0 == r).map(|p| p.1.clone()).or(expected);
        expected.zip(after.dict(&Object::Ref(r))).is_some_and(|(x, y)| crate::subset_extend::same_dict(x, y))
    };
    if a.len() == b.len()
        && a.iter().all(|t| kept(t.object, before.dict(&Object::Ref(t.object))))
        && planned.iter().all(|p| kept(p.0, None))
    {
        return Ok(());
    }
    Err(failure("table_readback", "The table's tags did not read back as planned."))
}

/// How the one-row text of a cell is set: the edge it keeps and the room it has. `true` when only its decimal
/// places line up with the column. `None` when it is set at the left or nothing shows otherwise.
fn anchor_in(found: &Found, lines: &[TextLine], old: &TextLine) -> Option<(Anchor, [f64; 2], bool)> {
    let [l, _, r, _] = found.cell;
    let (x0, x1, y, size) = (old.rect[0], visible_end(old), old.baseline()[1], old.size);
    let (lp, rp) = (x0 - l, r - x1);
    if lp < 0. || rp < -TOL {
        return None;
    }
    let number = |t: &str| t.chars().any(|c| c.is_ascii_digit()) && !t.chars().any(char::is_alphabetic);
    let pointed = |t: &str| number(t) && t.contains(['.', ',']);
    let column = lines
        .iter()
        .filter(|o| !o.ink.is_empty() && (o.baseline()[1] - y).abs() > size * 0.1)
        .filter(|o| {
            let (cx, cy) = ((o.rect[0] + o.rect[2]) / 2., (o.rect[1] + o.rect[3]) / 2.);
            cx > l && cx < r && cy > found.y[0] && cy < found.y[1]
        })
        .collect::<Vec<_>>();
    let left = column.iter().any(|o| (o.rect[0] - x0).abs() <= 1.);
    let right = column.iter().any(|o| (visible_end(o) - x1).abs() <= 1.);
    let inset = lp >= size && lp > 2. * rp.max(0.);
    let centred = (lp - rp).abs() <= 1.5 && lp >= size;
    let pad = |p: f64| p.clamp(1.5, 8.);
    let at_right = || Some((Anchor::Right, [l + pad(rp), x1], false));
    let at_centre = || {
        let c = (x0 + x1) / 2.;
        let half = ((c - l).min(r - c) - pad(lp)).max((x1 - x0) / 2.);
        Some((Anchor::Centre, [c - half, c + half], false))
    };
    if right && !left {
        at_right()
    } else if left && !right {
        None
    } else if centred {
        at_centre()
    } else if !left && pointed(&old.text) && column.iter().any(|o| pointed(&o.text)) {
        Some((Anchor::Right, [l + pad(rp), x1], true))
    } else if inset && (right || rp <= 8.) {
        at_right()
    } else {
        None
    }
}
/// `anchor_in` for the line `old` when a table cell holds it.
pub(crate) fn cell_anchor(document: &Document, page: &Page, lines: &[TextLine], old: &TextLine) -> Option<(Anchor, [f64; 2])> {
    let s = scan(document, page, None).ok()?;
    if !s.items.iter().any(|i| i.kind == Kind::Shape) {
        return None;
    }
    let found = locate(&edges(&s, &s.pieces.parse().ops), old.rect).filter(|f| f.table && !f.unclear)?;
    anchor_in(&found, lines, old).map(|(anchor, span, _)| (anchor, span))
}
/// The characters from the last decimal separator on.
fn places(text: &str) -> usize {
    let t = text.trim();
    t.rfind(['.', ',']).map_or(0, |i| t[i..].chars().count())
}

/// The readback of a text edit that may stand in a table: the grid lines are where they were, every changed row
/// is still inside the one cell, and a number or centred row keeps its edge (unless `reset`: the user set a format).
pub(super) fn cell_kept(before: &Document, after: &Document, index: usize, reset: bool) -> Result<(), ErrorBody> {
    let flaw = |m: &str| failure("table_readback", m);
    let read = |d: &Document| {
        let page = pdfcraft_model::pages(d).into_iter().nth(index)?;
        let s = scan(d, &page, None).ok()?;
        s.items.iter().any(|i| i.kind == Kind::Shape).then(|| edges(&s, &s.pieces.parse().ops))
    };
    let Some(grid) = read(before) else { return Ok(()) };
    let (old, new) = (crate::text_edit::source_lines(before, index)?, crate::text_edit::source_lines(after, index)?);
    let same = |a: &TextLine, b: &TextLine| a.text == b.text && a.rect.iter().zip(b.rect).all(|(x, y)| (x - y).abs() < 0.05);
    let gone = old.iter().filter(|a| !new.iter().any(|b| same(a, b))).collect::<Vec<_>>();
    let come = new.iter().filter(|b| !old.iter().any(|a| same(a, b))).collect::<Vec<_>>();
    let held = |l: &&TextLine| locate(&grid, l.rect).filter(|f| f.table && !f.unclear);
    let Some(found) = gone.first().and_then(held).or_else(|| gone.last().and_then(held)) else { return Ok(()) };
    let now = read(after).unwrap_or_default();
    let line = |a: &Edge, b: &Edge| a.horizontal == b.horizontal && (a.at - b.at).abs() < 0.05 && (a.span[0] - b.span[0]).abs() < 0.05 && (a.span[1] - b.span[1]).abs() < 0.05;
    if !found.lines.iter().all(|a| now.iter().any(|b| line(a, b))) {
        return Err(flaw("The table's rules did not stay where they were."));
    }
    // Text that reached past the cell's sides before the edit may do so as far as it did.
    let reach = gone.iter().fold([found.cell[0] - TOL, found.cell[2] + TOL], |r, l| [r[0].min(l.rect[0] - 0.05), r[1].max(visible_end(l) + 0.05)]);
    if gone.iter().chain(&come).any(|l| {
        let (cx, cy) = ((l.rect[0] + l.rect[2]) / 2., (l.rect[1] + l.rect[3]) / 2.);
        !inside(found.cell, [cx, cy, cx, cy]) || l.rect[0] < reach[0] || visible_end(l) > reach[1]
    }) {
        return Err(flaw("The edit reached outside its table cell."));
    }
    let [was] = gone[..] else { return Ok(()) };
    let Some((anchor, _, decimal)) = anchor_in(&found, &old, was).filter(|_| !reset) else { return Ok(()) };
    if decimal && come.iter().any(|l| places(&l.text) != places(&was.text)) {
        return Err(refused(ALIGNMENT, "This column lines its numbers up at the decimal point, and a different number of decimals cannot keep that; nothing was changed."));
    }
    let edge = |l: &TextLine| if anchor == Anchor::Centre { (l.rect[0] + visible_end(l)) / 2. } else { visible_end(l) };
    if come.iter().any(|l| (edge(l) - edge(was)).abs() > 1.) {
        return Err(flaw("The text of the cell lost its alignment edge."));
    }
    Ok(())
}

impl Cell {
    /// The band to move below and the height the row grows by, when the text of `added` points more needs more than
    /// the cell has left: its bottom padding is kept (at least a point, at most half a line).
    pub(super) fn room(&self, band: &Band, added: f64) -> Option<(Band, f64)> {
        let gap = (band.bottom - self.rule).max(0.);
        let need = added - gap + gap.min(0.5 * band.size).max(1.);
        (need > 0.5).then(|| (Band { x: self.x, top: self.frame[3], bottom: self.rule, size: band.size }, need))
    }
    /// The cells beside the row that span down past its rule; their contents stay where they are.
    pub(super) fn kept(&self) -> Vec<[f64; 4]> {
        self.row.iter().filter(|c| c[1] < self.rule - TOL).copied().collect()
    }
    /// What happens to an annotation at `r`: `Some(true)` for a link that covers a cell of the row and is
    /// stretched with it, `Some(false)` for one that stays in a cell spanning past the row.
    pub(super) fn annotation(&self, link: bool, r: [f64; 4]) -> Option<bool> {
        if link && self.row.iter().any(|c| c.iter().zip(r).all(|(a, b)| (a - b).abs() <= FILLS)) {
            return Some(true);
        }
        self.kept().iter().any(|c| inside(*c, r)).then_some(false)
    }
    /// The planner's column widened to the whole table.
    pub(super) fn widen(&self, column: [f64; 2]) -> [f64; 2] {
        [column[0].min(self.x[0]), column[1].max(self.x[1])]
    }
    /// The drawing items of the table's own rules, which are no footnote rule.
    pub(super) fn members(&self) -> &[usize] {
        &self.members
    }
    /// What the planner does with an item inside the table's width: text, pictures and rules wholly above the
    /// lower rule stay, those at or below it move, and a rule or box that runs through the row is lengthened.
    pub(super) fn class(&self, item: &Item, ops: &[Op]) -> Result<Option<Class>, ErrorBody> {
        let b = item.bbox;
        if b[2] <= self.x[0] - TOL || b[0] >= self.x[1] + TOL {
            return Ok(None);
        }
        let r = self.rule;
        // What a spanning cell holds stays, drawn marks below the rule too; its sides and fills are lengthened.
        let inset = |c: &[f64; 4]| b[0] > c[0] + TOL && b[1] > c[1] + TOL && b[2] < c[2] - TOL && b[3] <= r + TOL;
        if self.kept().iter().any(|c| if item.kind == Kind::Shape { inset(c) } else { inside(*c, b) }) {
            return Ok(Some(Class::Above));
        }
        if item.kind == Kind::Shape {
            let Some((path, stroked)) = owned(item, ops) else {
                if b[1] <= r + TOL && b[3] >= r - TOL {
                    return Err(refused(GROWTH, "A drawing on the row's lower rule is not one rule or box of its own, so the row cannot grow; nothing was changed.")
                        .detail("object", json!("graphics"))
                        .detail("at", json!(b)));
                }
                return Ok(None);
            };
            let [low, high] = extent(&path, stroked);
            return Ok(Some(if high <= r + TOL {
                Class::Move
            } else if low > r + TOL {
                Class::Above
            } else {
                Class::Grow
            }));
        }
        Ok(Some(if b[1] >= r - TOL {
            Class::Above
        } else if b[3] <= r + TOL {
            if matches!(item.kind, Kind::Tilted | Kind::Unread) { Class::Straddle(item.kind.name()) } else { Class::Move }
        } else {
            Class::Straddle("it crosses the lower rule of the row")
        }))
    }
}
/// The marked-content operators (tags, layers) of a page's content, with their properties, in order.
fn marks(ops: &[Op]) -> Vec<String> {
    ops.iter()
        .filter(|o| matches!(o.op.as_slice(), b"BDC" | b"BMC" | b"EMC"))
        .map(|o| format!("{} {:?}", String::from_utf8_lossy(&o.op), o.operands))
        .collect()
}
/// A row's growth only moves and lengthens drawing; every tag and layer sequence must read back as it was.
pub(super) fn tags_kept(before: &[Op], streams: &[Vec<u8>]) -> Result<(), ErrorBody> {
    let after = pdfcraft_content::Pieces::join(&streams.iter().map(Vec::as_slice).collect::<Vec<_>>()).parse().ops;
    if marks(before) == marks(&after) {
        return Ok(());
    }
    Err(refused(GROWTH, "Growing this row would change the tagged or layered content of the page; nothing was changed."))
}
/// The refusal when the table row would grow but nothing allows it yet: `below` says which consent is missing,
/// making room below (the viewer's existing action) or letting the paragraph grow.
pub(crate) fn consent(height: f64, below: bool) -> ErrorBody {
    let ask = if below { "make room below it" } else { "let the paragraph grow" };
    refused(GROWTH, &format!("This table row must grow by {height:.1} points to hold the text, and what is below it must move; {ask} to allow it. Nothing was changed."))
        .detail("can_move_below", json!(below))
        .detail("needed_height", json!(height))
}
/// A table the row of which cannot grow: the planner's own reason is kept as the cause.
pub(crate) fn blocked(why: &ErrorBody) -> ErrorBody {
    refused(GROWTH, &format!("This table row cannot grow: {}", why.message))
        .detail("can_move_below", json!(false))
        .detail("below_blocked", json!({"reason": why.reason, "object": why.details.get("object").cloned().unwrap_or(Value::Null), "at": why.details.get("at").cloned().unwrap_or(Value::Null)}))
}

// shortcut: the page's drawing is read again at every call (no cache), when per-keystroke edits in tables show it.
/// The left and right edges of the cell a text box stands in, held in by its own left padding (between a point
/// and eight), when the page draws one around it.
pub(crate) fn cell_span(document: &Document, page: &Page, rect: [f64; 4]) -> Option<[f64; 2]> {
    let s = scan(document, page, None).ok()?;
    if !s.items.iter().any(|i| i.kind == Kind::Shape) {
        return None;
    }
    let ops = s.pieces.parse().ops;
    let [left, _, right, _] = locate(&edges(&s, &ops), rect)?.cell;
    let pad = (rect[0] - left).clamp(1.5, 8.);
    Some([left + pad, right - pad])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::below_tests::{open, pdf};

    const GRID: &str = "0.5 w\n20 220 m 220 220 l S\n20 180 m 220 180 l S\n20 140 m 220 140 l S\n20 220 m 20 140 l S\n\
        120 220 m 120 180 l S\n120 180 m 120 140 l S\n220 220 m 220 140 l S\nBT /F1 12 Tf 26 200 Td (aaaa) Tj ET\n\
        BT /F1 12 Tf 26 160 Td (bbbb) Tj ET\n";
    const FIRST: [f64; 4] = [26., 198., 50., 209.];
    const SECOND: [f64; 4] = [26., 158., 50., 169.];

    #[test]
    fn a_cell_is_read_from_rules_that_stand_alone() {
        let document = open(&pdf(GRID));
        let cell = find(&document, 0, FIRST, None).unwrap().unwrap();
        assert_eq!(cell.frame, [20., 180., 120., 220.]);
        assert_eq!((cell.x, cell.rule), ([20., 220.], 180.));
        let span = cell_span(&document, &pdfcraft_model::pages(&document).remove(0), FIRST).unwrap();
        assert_eq!(span, [20. + 6., 120. - 6.]);
    }

    #[test]
    fn a_box_of_its_own_is_no_table() {
        let content = "0.5 w\n20 220 m 120 220 l S\n20 180 m 120 180 l S\n20 220 m 20 180 l S\n120 220 m 120 180 l S\nBT /F1 12 Tf 26 200 Td (aaaa) Tj ET\n";
        assert!(find(&open(&pdf(content)), 0, FIRST, None).unwrap().is_none());
    }

    #[test]
    fn a_cell_that_spans_two_columns_is_read_whole() {
        let content = GRID.replace("120 180 m 120 140 l S\n", "");
        let cell = find(&open(&pdf(&content)), 0, SECOND, None).unwrap().unwrap();
        assert_eq!(cell.frame, [20., 140., 220., 180.]);
    }

    #[test]
    fn a_grid_line_that_ends_inside_a_cell_is_refused() {
        let content = GRID.replace("120 180 m 120 140 l S\n", "120 180 m 120 165 l S\n");
        assert_eq!(find(&open(&pdf(&content)), 0, SECOND, None).err().unwrap().reason, MERGED);
    }

    #[test]
    fn a_drawing_on_the_lower_rule_that_is_no_rule_of_its_own_refuses_growth() {
        let content = format!("{GRID}0 0 1 rg 60 176 m 70 184 l 80 176 l f\n");
        assert_eq!(find(&open(&pdf(&content)), 0, FIRST, None).err().unwrap().reason, GROWTH);
    }

    #[test]
    fn the_row_grows_only_by_what_the_text_needs_past_its_padding() {
        let cell = Cell { frame: [20., 180., 120., 220.], x: [20., 220.], rule: 180., members: vec![], row: vec![] };
        let band = Band { x: [26., 50.], top: 209., bottom: 198., size: 12. };
        let (below, height) = cell.room(&band, 30.).unwrap();
        // 18 points of padding stand under the text; six of them are kept.
        assert_eq!((height, below.bottom, below.x), (18., 180., [20., 220.]));
        assert!(cell.room(&band, 10.).is_none());
    }

    #[test]
    fn rules_through_the_row_are_lengthened_and_the_ones_below_move() {
        let document = open(&pdf(GRID));
        let page = pdfcraft_model::pages(&document).remove(0);
        let cell = find(&document, 0, FIRST, None).unwrap().unwrap();
        let s = scan(&document, &page, None).unwrap();
        let ops = s.pieces.parse().ops;
        let classes = s.items.iter().filter(|i| i.kind == Kind::Shape).map(|i| cell.class(i, &ops).unwrap().unwrap()).collect::<Vec<_>>();
        // Top rule, row rule, bottom rule, left side, first row's middle line, second row's, right side.
        assert_eq!(classes, [Class::Above, Class::Move, Class::Move, Class::Grow, Class::Grow, Class::Move, Class::Grow]);
    }

    /// Two columns, two rows, the footer; the link, note and destinations of `pdf` stand above the table.
    const LOW: &str = "0.5 w 20 150 m 220 150 l S 20 110 m 220 110 l S 20 70 m 220 70 l S 20 150 m 20 70 l S 220 150 m 220 70 l S\n\
        BT /F1 10 Tf 190 20 Td (page 1) Tj ET\n";

    fn baseline(document: &Document, text: &str) -> f64 {
        crate::text_edit::source_lines(document, 0).unwrap().iter().find(|l| l.text.starts_with(text)).unwrap().baseline()[1]
    }
    /// Grows the row around `frame` by the planner, with its readback.
    fn grown(content: &str, frame: [f64; 4]) -> (Document, Document, Cell, f64) {
        let before = open(&pdf(content));
        let cell = find(&before, 0, frame, None).unwrap().unwrap();
        let (band, height) = cell.room(&Band { x: [frame[0], frame[2]], top: frame[3], bottom: frame[1], size: 12. }, 30.).unwrap();
        let after = crate::below::lowered_page(&before, 0, &band, height, None, Some(&cell), None, None).unwrap().0;
        (before, after, cell, height)
    }

    #[test]
    fn a_header_that_spans_columns_grows_its_own_row() {
        let content = format!("{LOW}120 110 m 120 70 l S BT /F1 12 Tf 26 130 Td (head) Tj ET BT /F1 12 Tf 26 90 Td (low) Tj ET\n");
        let (before, after, cell, height) = grown(&content, [26., 128., 50., 139.]);
        assert_eq!(cell.frame, [20., 110., 220., 150.]);
        assert_eq!(baseline(&before, "head"), baseline(&after, "head"));
        assert!((baseline(&before, "low") - height - baseline(&after, "low")).abs() < 0.05);
    }

    #[test]
    fn a_cell_that_spans_rows_beside_the_grown_one_keeps_its_text() {
        let content = "0.5 w 20 150 m 220 150 l S 120 110 m 220 110 l S 20 70 m 220 70 l S 20 150 m 20 70 l S 120 150 m 120 70 l S 220 150 m 220 70 l S\n\
            BT /F1 10 Tf 190 20 Td (page 1) Tj ET BT /F1 12 Tf 126 130 Td (top) Tj ET BT /F1 12 Tf 126 90 Td (low) Tj ET BT /F1 12 Tf 26 90 Td (side) Tj ET\n";
        let (before, after, cell, height) = grown(content, [126., 128., 144., 139.]);
        assert_eq!(cell.kept(), [[20., 70., 120., 150.]]);
        assert_eq!(baseline(&before, "side"), baseline(&after, "side"));
        assert!((baseline(&before, "low") - height - baseline(&after, "low")).abs() < 0.05);
    }

    #[test]
    fn a_multi_line_row_grows_and_then_takes_shorter_text_without_cutting_its_neighbour() {
        use crate::below_tests::{BELOW, FOOTER, LONGER, PARAGRAPH, SHORT, edit, row, rows};
        let table = "0.5 w 10 262 m 390 262 l S 10 198 m 390 198 l S 10 90 m 390 90 l S 10 262 m 10 90 l S 240 262 m 240 90 l S 390 262 m 390 90 l S\n\
            BT /F1 12 Tf 260 236 Td (beside two) Tj 0 -14 Td (beside three) Tj ET\n";
        let before = open(&pdf(&format!("{table}{PARAGRAPH}{BELOW}{FOOTER}")));
        let (grown, _) = edit(&before, LONGER, true, true).unwrap();
        let (shorter, _) = edit(&grown, SHORT, true, true).unwrap();
        for text in ["right top", "beside two", "beside three"] {
            assert_eq!(row(&rows(&before), text), row(&rows(&shorter), text));
        }
        // The row keeps its height, so what is below stays where the growth put it.
        assert_eq!(row(&rows(&grown), "below one"), row(&rows(&shorter), "below one"));
    }

    #[test]
    fn a_number_set_against_the_right_edge_of_its_column_keeps_it() {
        let content = format!("{GRID}BT /F1 12 Tf 190 200 Td (1250) Tj ET BT /F1 12 Tf 208 160 Td (7) Tj ET\n");
        let document = open(&pdf(&content));
        let lines = crate::text_edit::source_lines(&document, 0).unwrap();
        let old = lines.iter().find(|l| l.text == "7").unwrap();
        let (anchor, span) = cell_anchor(&document, &pdfcraft_model::pages(&document).remove(0), &lines, old).unwrap();
        assert_eq!(anchor, Anchor::Right);
        assert!((span[1] - 214.).abs() < 0.1, "{span:?}");
    }

    /// A tagged table of one row and two cells: catalog, pages, page, content, tree root (5), Table (6), TR (7), TD (8, 9).
    fn tagged_pdf(second_cell: &str) -> Document {
        let content = "0.5 w 20 150 m 220 150 l S 20 110 m 220 110 l S 20 150 m 20 110 l S 120 150 m 120 110 l S 220 150 m 220 110 l S\n\
            /TD <</MCID 0>> BDC BT /F1 12 Tf 26 130 Td (one) Tj ET EMC /TD <</MCID 1>> BDC BT /F1 12 Tf 126 130 Td (two) Tj ET EMC\n\
            BT /F1 10 Tf 190 20 Td (page 1) Tj ET";
        let widths = "500 ".repeat(256);
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >> >> /Contents 4 0 R >>"),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /StructTreeRoot /K 6 0 R >>".to_owned(),
            "<< /Type /StructElem /S /Table /P 5 0 R /Pg 3 0 R /K 7 0 R /A << /O /Layout /BBox [20 110 220 150] >> >>".to_owned(),
            "<< /Type /StructElem /S /TR /P 6 0 R /Pg 3 0 R /K [8 0 R 9 0 R] >>".to_owned(),
            "<< /Type /StructElem /S /TD /P 7 0 R /Pg 3 0 R /K 0 >>".to_owned(),
            format!("<< /Type /StructElem /S /TD /P 7 0 R /Pg 3 0 R /K 1 {second_cell} >>"),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![];
        for (n, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for o in offsets {
            out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        open(&out)
    }

    #[test]
    fn the_tagged_tables_bounds_grow_with_its_row() {
        let before = tagged_pdf("");
        let frame = [26., 128., 44., 139.];
        let cell = find(&before, 0, frame, None).unwrap().unwrap();
        let (band, height) = cell.room(&Band { x: [26., 44.], top: 139., bottom: 128., size: 12. }, 30.).unwrap();
        let after = crate::below::lowered_page(&before, 0, &band, height, None, Some(&cell), None, None).unwrap().0;
        let table = after.dict(&Object::Ref(ObjRef::new(6, 0))).unwrap();
        let bounds = attribute(&after, &table, b"BBox");
        assert_eq!(super::super::rect_of(&after, bounds.as_ref()), Some([20., 110. - height, 220., 150.]));
    }

    #[test]
    fn a_tag_that_declares_a_span_the_grid_does_not_draw_is_refused() {
        let document = tagged_pdf("/A << /O /Table /ColSpan 2 >>");
        assert_eq!(find(&document, 0, [26., 128., 44., 139.], None).err().unwrap().reason, TAGS);
    }

    #[test]
    fn text_in_a_column_beside_a_line_stops_it_a_line_short() {
        let mut content = String::new();
        for (n, y) in [250, 236, 222].iter().enumerate() {
            content += &format!("BT /F1 12 Tf 20 {y} Td (aaaa) Tj ET\nBT /F1 12 Tf 220 {y} Td (cccc{n}) Tj ET\n");
        }
        let document = open(&pdf(&content));
        let lines = crate::text_edit::source_lines(&document, 0).unwrap();
        let old = lines.iter().find(|l| l.text == "aaaa").unwrap();
        assert_eq!(crate::text_edit::column_beside(&lines, old), Some(220. - 12.));
    }

    #[test]
    fn indented_lines_below_a_heading_are_no_column_beside_it() {
        let mut content = "BT /F1 12 Tf 20 250 Td (Head) Tj ET\n".to_owned();
        for y in [236, 222, 208] {
            content += &format!("BT /F1 12 Tf 80 {y} Td (indented body text) Tj ET\n");
        }
        let document = open(&pdf(&content));
        let lines = crate::text_edit::source_lines(&document, 0).unwrap();
        let old = lines.iter().find(|l| l.text == "Head").unwrap();
        assert_eq!(crate::text_edit::column_beside(&lines, old), None);
    }

    #[test]
    fn aligned_subscripts_are_no_column_beside_a_line() {
        let mut content = String::new();
        for y in [250, 236, 222] {
            content += &format!("BT /F1 12 Tf 20 {y} Td (Reject H) Tj ET\nBT /F1 7 Tf 120 {} Td (0) Tj ET\n", y - 3);
        }
        let document = open(&pdf(&content));
        let lines = crate::text_edit::source_lines(&document, 0).unwrap();
        let old = lines.iter().find(|l| l.text == "Reject H").unwrap();
        assert_eq!(crate::text_edit::column_beside(&lines, old), None);
    }
}
