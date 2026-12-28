//! Pictures below a paragraph made a little smaller, so that what stands under them needs less room, and back to
//! their original size once the paragraph gives the room back.
//!
//! A picture is drawn inside `/DFVFit <</K k>> BDC q ... cm ... Q EMC`. `k` counts from its original size and stays with it
//! wherever it moves, so several edits cannot shrink it further than one.
use super::*;

const MARK: &[u8] = b"DFVFit";
/// The smallest size, as a part of the original.
const SMALLEST: f64 = 0.9;

/// The size `op` says the pictures in its marked content have, as a part of the original.
pub(super) fn part(op: &Op) -> Option<f64> {
    let Some(Object::Dict(d)) = op.operands.get(1).filter(|_| op.name(0) == Some(MARK)) else { return None };
    d.get(b"K").and_then(Object::as_f64).filter(|k| (0.5..=1.).contains(k))
}

/// Pictures side by side, which keep their places to each other.
struct Group {
    items: Vec<usize>,
    bbox: [f64; 4],
    part: f64,
}
impl Group {
    fn height(&self) -> f64 {
        self.bbox[3] - self.bbox[1]
    }
}

/// What may change size below the paragraph in `band`, from the top down.
fn groups(document: &Document, page: &Page, s: &Scanned, l: &Layout, band: &Band) -> Result<Vec<Group>, ErrorBody> {
    let free = |i: &Item| {
        matches!(i.kind, Kind::Picture | Kind::Form)
            && !i.background && !i.furniture && !i.shaped
            && classify(i.bbox, l, band, "") == Class::Move
            && i.bbox[3] - i.bbox[1] >= 3. * band.size
            && i.wrap.is_some_and(|w| (w.2[0] * w.2[3] - w.2[1] * w.2[2]).abs() > 1e-9)
    };
    let mut found = s.items.iter().enumerate().filter(|(_, i)| free(i)).map(|(n, i)| Group { items: vec![n], bbox: i.bbox, part: i.part }).collect::<Vec<_>>();
    found.sort_by(|a, b| b.bbox[3].total_cmp(&a.bbox[3]));
    let mut out: Vec<Group> = vec![];
    for g in found {
        match out.last_mut() {
            Some(o) if g.bbox[3] > o.bbox[1] => {
                o.items.extend(g.items);
                hull(&mut o.bbox, g.bbox[0], g.bbox[1]);
                hull(&mut o.bbox, g.bbox[2], g.bbox[3]);
                o.part = o.part.min(g.part);
            }
            _ => out.push(g),
        }
    }
    // Text, lines or notes on or beside a picture belong to it and would not shrink with it.
    let mut others = s.items.iter().enumerate()
        .filter(|(n, i)| !i.background && !i.neutral && !out.iter().any(|g| g.items.contains(n)) && i.bbox[0] < l.column[1] && i.bbox[2] > l.column[0])
        .map(|(_, i)| i.bbox).collect::<Vec<_>>();
    for entry in crate::annotations::entries(document, page)? {
        others.extend(rect_of(document, crate::annotations::dict_for(document, &entry)?.get(b"Rect")).filter(|r| r[0] < l.column[1] && r[2] > l.column[0]));
    }
    out.retain(|g| !others.iter().any(|o| o[1] < g.bbox[3] - 0.5 && o[3] > g.bbox[1] + 0.5));
    Ok(out)
}

/// The page with `group` drawn `by` times as large, read back. Its top edge stays, and its left, middle or right.
fn scaled(document: &Document, index: usize, group: &Group, by: f64, l: &Layout, control: Option<&ExecutionControl>) -> Result<Document, ErrorBody> {
    let page = chain::page_at(document, index)?;
    let s = scan(document, &page, control)?;
    let ops = s.pieces.parse().ops;
    let [x0, _, x1, top] = group.bbox;
    let (left, right) = ((x0 - l.column[0]).abs(), (x1 - l.column[1]).abs());
    let x = if (left - right).abs() < 2. { (x0 + x1) / 2. } else if left < 2. { x0 } else if right < 2. { x1 } else { (x0 + x1) / 2. };
    let scale: M = [by, 0., 0., by, x * (1. - by), top * (1. - by)];
    let (mut inserts, mut want) = (vec![], s.items.iter().map(|i| i.bbox).collect::<Vec<_>>());
    for n in &group.items {
        let item = s.items.get(*n).ok_or_else(bad)?;
        let (first, last, ctm) = item.wrap.ok_or_else(bad)?;
        // In the picture's own space: to the page, scaled there, and back.
        let own = mul(mul(ctm, scale), Matrix(ctm).invert().ok_or_else(bad)?.0);
        let mut k = Dict::new();
        k.set(b"K".to_vec(), num((item.part * by).min(1.)));
        let open = [
            Op::new("BDC", vec![Object::Name(MARK.to_vec().into()), Object::Dict(k)]),
            Op::new("q", vec![]),
            Op::new("cm", own.map(num).to_vec()),
        ];
        let (start, end) = (ops.get(first).ok_or_else(bad)?.span.start, ops.get(last).ok_or_else(bad)?.span.end);
        inserts.push((start..start, [b"\n".as_slice(), &serialize_ops(&open)].concat()));
        inserts.push((end..end, b"\nQ\nEMC\n".to_vec()));
        want[*n] = Matrix(scale).bbox(item.bbox);
    }
    inserts.sort_by_key(|i| i.0.start);
    let mut out = document.clone();
    put(&mut out, &page, s.pieces.splice(inserts))?;
    let out = saved(&out)?;
    let flaw = || failure("below_readback", "Changing the size of a picture changed something else on the page.");
    let now = scan(&out, &chain::page_at(&out, index)?, control)?;
    if now.items.len() != want.len() || now.items.iter().zip(&s.items).zip(&want).any(|((a, b), w)| a.kind != b.kind || a.bbox.iter().zip(w).any(|(p, q)| (p - q).abs() > 0.05)) {
        return Err(flaw());
    }
    let (old, new) = (crate::text_edit::source_lines(document, index)?, crate::text_edit::source_lines(&out, index)?);
    if old.len() != new.len() || old.iter().zip(&new).any(|(a, b)| !crate::text_edit::unchanged_line(a, b)) {
        return Err(flaw());
    }
    let seen = want.iter().enumerate().filter(|(n, _)| group.items.contains(n)).fold(group.bbox, |mut b, (_, w)| {
        hull(&mut b, w[0], w[1]);
        hull(&mut b, w[2], w[3]);
        b
    });
    crate::text_edit::pixel_guard(document, &out, index, crate::overlay::displayed_box(&page, document, [seen[0] - 1., seen[1] - 1., seen[2] + 1., seen[3] + 1.])?)?;
    Ok(out)
}

/// Objects changed, and the area of the page that looks different.
struct Changed {
    objects: BTreeSet<u32>,
    area: [f64; 4],
}
impl Changed {
    fn cover(&mut self, b: [f64; 4]) {
        hull(&mut self.area, b[0], b[1]);
        hull(&mut self.area, b[2], b[3]);
    }
}
/// What stands under `at` in the column moves down by `height` (up when negative).
fn follow(document: Document, index: usize, l: &Layout, band: &Band, at: f64, height: f64, control: Option<&ExecutionControl>, changed: &mut Changed) -> Result<Document, ErrorBody> {
    let under = Band { x: band.x, top: band.top, bottom: at, size: band.size };
    match lowered_page(&document, index, &under, height, control, None, None, Some(l)) {
        Ok((moved, done)) => {
            changed.objects.extend(done.objects);
            changed.cover(done.area);
            Ok(moved)
        }
        Err(e) if e.reason == "below_nothing" => Ok(document),
        Err(e) => Err(e),
    }
}

/// The page with other picture sizes, what changed besides the page itself, and the size as a part of the original.
pub(super) struct Resized {
    pub document: Document,
    pub objects: BTreeSet<u32>,
    pub area: [f64; 4],
    pub part: f64,
}

fn start(document: &Document, index: usize, band: &Band, control: Option<&ExecutionControl>) -> Result<(Layout, Vec<Group>, Changed), ErrorBody> {
    let page = chain::page_at(document, index)?;
    let s = scan(document, &page, control)?;
    let l = layout(&s, band, &[], None)?;
    let found = groups(document, &page, &s, &l, band)?;
    let mut changed = Changed { objects: BTreeSet::from([page.obj.num]), area: EMPTY };
    found.iter().for_each(|g| changed.cover(g.bbox));
    Ok((l, found, changed))
}

/// Makes the pictures below `band` evenly smaller, until what is under them ends `short` higher; `None` when they cannot.
pub(super) fn smaller(document: &Document, index: usize, band: &Band, short: f64, control: Option<&ExecutionControl>) -> Result<Option<Resized>, ErrorBody> {
    let (l, found, mut changed) = start(document, index, band, control)?;
    let wanted = short + 0.1;
    // Each picture by `by`, but none below its limit.
    let limited = |g: &Group, by: f64| by.max(SMALLEST / g.part).min(1.);
    let gain = |by: f64| found.iter().map(|g| g.height() * (1. - limited(g, by))).sum::<f64>();
    let Some(by) = (1..=100).map(|n| 1. - f64::from(n) * 0.001).find(|by| gain(*by) >= wanted) else { return Ok(None) };
    let mut out = document.clone();
    let mut part = 1_f64;
    // From the lowest up, so the places of those above still hold.
    for g in found.iter().rev() {
        let by = limited(g, by);
        if by > 0.9999 {
            continue;
        }
        out = scaled(&out, index, g, by, &l, control)?;
        out = follow(out, index, &l, band, g.bbox[1], -g.height() * (1. - by), control, &mut changed)?;
        part = part.min(g.part * by);
    }
    Ok(Some(Resized { document: out, objects: changed.objects, area: changed.area, part }))
}

/// Gives the pictures below `band` their original size back, when the `freed` height under the paragraph is enough for all.
pub(super) fn original(document: &Document, index: usize, band: &Band, freed: f64, control: Option<&ExecutionControl>) -> Result<Option<Resized>, ErrorBody> {
    let (l, mut found, mut changed) = start(document, index, band, control)?;
    found.retain(|g| g.part < 0.9999);
    let more = |g: &Group| g.height() * (1. / g.part - 1.);
    let all = found.iter().map(more).sum::<f64>();
    if found.is_empty() || all > freed + 0.1 {
        return Ok(None);
    }
    let mut out = follow(document.clone(), index, &l, band, band.bottom, -all, control, &mut changed)?;
    for g in found.iter().rev() {
        let mut g = Group { items: g.items.clone(), ..*g };
        (g.bbox[1], g.bbox[3]) = (g.bbox[1] + all, g.bbox[3] + all);
        out = follow(out, index, &l, band, g.bbox[1], more(&g), control, &mut changed)?;
        out = scaled(&out, index, &g, 1. / g.part, &l, control)?;
        // At its original size it reaches further to the sides.
        let wide = (g.bbox[2] - g.bbox[0]) * (1. / g.part - 1.);
        changed.cover([g.bbox[0] - wide, g.bbox[1], g.bbox[2] + wide, g.bbox[3]]);
    }
    Ok(Some(Resized { document: out, objects: changed.objects, area: changed.area, part: 1. }))
}
