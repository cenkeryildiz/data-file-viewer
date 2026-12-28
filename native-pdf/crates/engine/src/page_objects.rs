//! Page-local editing of existing images, filled and stroked vector marks. The grammar is
//! intentionally closed: every painted mark must be accounted for before a point can identify its
//! owner. A mark is one top-level `q … Q` group: a chain of `cm`/clip/paint-state operators and
//! nested `q`, ending in either one image `Do` or path construction and painting (no text,
//! patterns, shadings or inline images). A group may also draw a form XObject; the groups inside
//! it are then marks too, and an edit rewrites a copy of the form for that drawing only.
use crate::{
    drawing,
    fallback::refused,
    form_copy::{self, FormCopy, cm_op, numbers, real, same_dict},
    transaction::{Mutation, Staged},
    verify::AllowedChanges,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{cell::RefCell, collections::BTreeSet, f64::consts::SQRT_2, io::Cursor, ops::Range};

pub const KIND: &str = "object.edit";
type Rect = [f64; 4];
const EMPTY: Rect = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
const MAX_OPS: usize = 1 << 19;
const MAX_FORMS: usize = 64;
const SLIVER: f64 = 2.;
const MAX_BYTES: usize = 16 * 1024 * 1024;
fn bad() -> ErrorBody {
    refused(
        "object_unsupported",
        "The page, selection or requested object edit is outside the supported profile.",
    )
}
fn page(doc: &Document, n: usize) -> Result<Page, ErrorBody> {
    let pages = pdfcraft_model::pages(doc);
    let p = pages.get(n).ok_or_else(bad)?;
    if pages.iter().filter(|other| other.obj == p.obj).count() != 1 || p.user_unit(doc) != 1.0
    {
        return Err(bad());
    }
    Ok(p.clone())
}
fn dictionary(doc: &Document, parent: &Dict, key: &[u8]) -> Result<Dict, ErrorBody> {
    parent
        .get(key)
        .map(|v| doc.dict(v).ok_or_else(bad))
        .unwrap_or_else(|| Ok(Dict::new()))
}
fn args<const N: usize>(op: &Op) -> Result<[f64; N], ErrorBody> {
    op.nums::<N>()
        .filter(|v| op.operands.len() == N && v.iter().all(|x| x.is_finite() && x.abs() <= 1e7))
        .ok_or_else(bad)
}
/// Axis-aligned or quarter-turned, finite and invertible: bounds stay exact under every edit.
fn ortho(m: &Matrix) -> bool {
    let [a, b, c, d, _, _] = m.0;
    // Producers write a zero as 1e-17 or so; that much skew moves no edge.
    let e = 1e-6 * a.abs().max(b.abs()).max(c.abs()).max(d.abs());
    (b.abs() <= e && c.abs() <= e || a.abs() <= e && d.abs() <= e)
        && m.0.iter().all(|v| v.is_finite() && v.abs() <= 1e7)
        && m.invert().is_some()
}
fn within(a: Rect, b: Rect) -> bool {
    const E: f64 = 1e-6;
    a[0] >= b[0] - E && a[1] >= b[1] - E && a[2] <= b[2] + E && a[3] <= b[3] + E
}
fn inter(a: Rect, b: Rect) -> Option<Rect> {
    let r = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (r[0] < r[2] && r[1] < r[3]).then_some(r)
}
fn hull(a: Option<Rect>, b: Option<Rect>) -> Option<Rect> {
    match (a, b) {
        (Some(a), Some(b)) => Some([
            a[0].min(b[0]),
            a[1].min(b[1]),
            a[2].max(b[2]),
            a[3].max(b[3]),
        ]),
        (a, b) => a.or(b),
    }
}
fn grow(bb: &mut Rect, x: f64, y: f64) {
    *bb = [bb[0].min(x), bb[1].min(y), bb[2].max(x), bb[3].max(y)];
}
/// A cubic Bézier's extent: its end point and the turning points of each axis.
fn cubic(bb: &mut Rect, p: [[f64; 2]; 4]) {
    grow(bb, p[3][0], p[3][1]);
    for k in 0..2 {
        let (d0, d1, d2) = (p[1][k] - p[0][k], p[2][k] - p[1][k], p[3][k] - p[2][k]);
        let (a, b, c) = (d0 - 2. * d1 + d2, 2. * (d1 - d0), d0);
        let mut roots = [f64::NAN; 2];
        if a.abs() > 1e-12 {
            let disc = b * b - 4. * a * c;
            if disc >= 0. {
                let s = disc.sqrt();
                roots = [(-b + s) / (2. * a), (-b - s) / (2. * a)];
            }
        } else if b.abs() > 1e-12 {
            roots[0] = -c / b;
        }
        for t in roots.into_iter().filter(|t| *t > 0. && *t < 1.) {
            let u = 1. - t;
            let v = u * u * u * p[0][k]
                + 3. * u * u * t * p[1][k]
                + 3. * u * t * t * p[2][k]
                + t * t * t * p[3][k];
            bb[k] = bb[k].min(v);
            bb[k + 2] = bb[k + 2].max(v);
        }
    }
}
#[derive(Clone, Copy, PartialEq, Debug)]
enum Shape {
    Image,
    Rectangle,
    Path,
}
impl Shape {
    fn name(self) -> &'static str {
        match self {
            Self::Image => "image",
            Self::Rectangle => "rectangle",
            Self::Path => "path",
        }
    }
}
enum Found {
    Mark(Shape, Rect),
    /// A form XObject drawn at `ctm` (page space) under an optional clip.
    Form {
        name: Vec<u8>,
        at: usize,
        ctm: Matrix,
        clip: Option<Rect>,
    },
}
/// A placed picture keeps its own colour space, masks and size: only its placement is edited.
fn image_ok(dict: &Dict) -> Result<(), ErrorBody> {
    let sized = dict.int(b"Width").zip(dict.int(b"Height")).is_some_and(|(w, h)| w > 0 && h > 0);
    if !sized
        || [b"Alternates".as_slice(), b"F", b"OPI", b"OC"].iter().any(|k| dict.get(k).is_some())
        || dict.name(b"Subtype") != Some(b"Image")
    {
        return Err(bad());
    }
    Ok(())
}
/// One mark's operators (`q … Q`) with the page-space geometry of what they paint. Nested `q`
/// may only wrap a single chain: nothing is painted before a nested group and nothing follows
/// it, so every clip, state change and matrix in the group belongs to this mark alone.
fn tag_mark(op: &Op) -> bool {
    matches!(op.op.as_slice(), b"BMC" | b"BDC" | b"EMC")
}
/// An upright rectangle drawn as lines: four corners, each side level or upright.
fn boxed(pts: &[[f64; 2]]) -> Option<Rect> {
    let same = |a: f64, b: f64| (a - b).abs() < 0.01;
    let corners = match pts {
        [a, .., e] if pts.len() == 5 && same(a[0], e[0]) && same(a[1], e[1]) => &pts[..4],
        _ if pts.len() == 4 => pts,
        _ => return None,
    };
    let level = |i: usize| same(corners[i][1], corners[(i + 1) % 4][1]);
    let upright = |i: usize| same(corners[i][0], corners[(i + 1) % 4][0]);
    if !(0..4).all(|i| if i % 2 == 0 { level(i) } else { upright(i) })
        && !(0..4).all(|i| if i % 2 == 0 { upright(i) } else { level(i) })
    {
        return None;
    }
    let (a, c) = (corners[0], corners[2]);
    Some([a[0].min(c[0]), a[1].min(c[1]), a[0].max(c[0]), a[1].max(c[1])])
}
fn walk(
    ops: &[Op],
    outer: Matrix,
    xo: &Dict,
    doc: &Document,
    nested: bool,
    budget: &mut usize,
) -> Result<Found, ErrorBody> {
    let mut ctm = outer;
    let mut clip: Option<Rect> = None;
    let (mut depth, mut done, mut open, mut wclip) = (0usize, false, false, false);
    let (mut bb, mut cur) = (EMPTY, [0., 0.]);
    let (mut width, mut cap, mut join) = (1., 0., 0.);
    let (mut ink, mut painted, mut only_re) = (None::<Rect>, false, true);
    let mut leaf = None;
    for (at, op) in ops.iter().enumerate() {
        *budget = budget.checked_sub(1).ok_or_else(bad)?;
        let name = op.op.as_slice();
        let on_path = matches!(
            name,
            b"m" | b"l"
                | b"c"
                | b"v"
                | b"y"
                | b"h"
                | b"re"
                | b"W"
                | b"W*"
                | b"S"
                | b"s"
                | b"f"
                | b"F"
                | b"f*"
                | b"B"
                | b"B*"
                | b"b"
                | b"b*"
                | b"n"
        );
        // Tag marks draw nothing; they stay where they are when the mark around them changes.
        if tag_mark(op) {
            if open || depth == 0 || op.name(0) == Some(b"OC".as_slice()) {
                return Err(bad());
            }
            continue;
        }
        if (done && name != b"Q") || (depth == 0 && name != b"q") || (open && !on_path) {
            return Err(bad());
        }
        match name {
            b"q" => {
                if painted || !op.operands.is_empty() {
                    return Err(bad());
                }
                depth += 1;
            }
            b"Q" => {
                if !op.operands.is_empty() {
                    return Err(bad());
                }
                depth = depth.checked_sub(1).ok_or_else(bad)?;
                done = true;
            }
            b"cm" => {
                ctm = Matrix(args::<6>(op)?).then(&ctm);
                if !ortho(&ctm) {
                    return Err(bad());
                }
            }
            b"w" => {
                width = args::<1>(op)?[0];
                if width < 0. {
                    return Err(bad());
                }
            }
            b"J" | b"j" => {
                let v = args::<1>(op)?[0];
                if !(0. ..=2.).contains(&v) {
                    return Err(bad());
                }
                if name == b"J" {
                    cap = v;
                } else {
                    join = v;
                }
            }
            b"M" | b"i" => {
                if args::<1>(op)?[0] < 0. {
                    return Err(bad());
                }
            }
            b"d" => {
                if op.operands.len() != 2
                    || !matches!(op.operands[0], Object::Array(_))
                    || op.num(1).is_none()
                {
                    return Err(bad());
                }
            }
            b"ri" | b"gs" => {
                if op.operands.len() != 1 || op.name(0).is_none() {
                    return Err(bad());
                }
            }
            b"g" | b"G" | b"rg" | b"RG" | b"k" | b"K" => {
                let want = match name {
                    b"g" | b"G" => 1,
                    b"rg" | b"RG" => 3,
                    _ => 4,
                };
                if op.operands.len() != want
                    || !op
                        .operands
                        .iter()
                        .all(|v| v.as_f64().is_some_and(|x| (0.0..=1.0).contains(&x)))
                {
                    return Err(bad());
                }
            }
            b"m" | b"l" => {
                let [x, y] = args::<2>(op)?;
                if name == b"l" && !open {
                    return Err(bad());
                }
                let (x, y) = ctm.apply(x, y);
                grow(&mut bb, x, y);
                (cur, open, only_re) = ([x, y], true, false);
            }
            b"c" | b"v" | b"y" => {
                let pt = |x: f64, y: f64| {
                    let (x, y) = ctm.apply(x, y);
                    [x, y]
                };
                let q = match name {
                    b"c" => {
                        let [a, b, c, d, e, f] = args::<6>(op)?;
                        [cur, pt(a, b), pt(c, d), pt(e, f)]
                    }
                    b"v" => {
                        let [c, d, e, f] = args::<4>(op)?;
                        [cur, cur, pt(c, d), pt(e, f)]
                    }
                    _ => {
                        let [a, b, e, f] = args::<4>(op)?;
                        [cur, pt(a, b), pt(e, f), pt(e, f)]
                    }
                };
                if !open {
                    return Err(bad());
                }
                cubic(&mut bb, q);
                (cur, only_re) = (q[3], false);
            }
            b"h" => {
                if !open || !op.operands.is_empty() {
                    return Err(bad());
                }
                only_re = false;
            }
            b"re" => {
                let [x, y, w, h] = args::<4>(op)?;
                for (px, py) in [(x, y), (x + w, y), (x + w, y + h), (x, y + h)] {
                    let (px, py) = ctm.apply(px, py);
                    grow(&mut bb, px, py);
                }
                (cur, open) = ([x, y], true);
            }
            b"W" | b"W*" => {
                if !open || !op.operands.is_empty() {
                    return Err(bad());
                }
                wclip = true;
            }
            b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                if !open || !op.operands.is_empty() || bb[0] > bb[2] {
                    return Err(bad());
                }
                if name != b"n" {
                    let mut r = bb;
                    if matches!(name, b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*") {
                        // shortcut: a miter spike sharper than a right angle is not in the bounds;
                        // the raster guard then refuses the edit, never corrupts it.
                        let k = if join == 0. || cap == 2. { SQRT_2 } else { 1. };
                        let [a, b, c, d, _, _] = ctm.0;
                        let (hx, hy) = (width / 2. * a.hypot(c) * k, width / 2. * b.hypot(d) * k);
                        r = [r[0] - hx, r[1] - hy, r[2] + hx, r[3] + hy];
                    }
                    painted = true;
                    ink = hull(ink, clip.map_or(Some(r), |c| inter(r, c)));
                }
                if wclip {
                    let c = inter(clip.unwrap_or(bb), bb).ok_or_else(bad)?;
                    clip = Some(c);
                }
                (bb, open, wclip) = (EMPTY, false, false);
            }
            // An inline picture is one operator: placed, moved and removed like a drawn one.
            b"BI" if op.inline.is_some() => {
                if painted || leaf.is_some() {
                    return Err(bad());
                }
                let seen = ctm.bbox([0., 0., 1., 1.]);
                let own = clip.map_or(Some(seen), |c| inter(seen, c)).ok_or_else(bad)?;
                leaf = Some(Found::Mark(Shape::Image, own));
                done = true;
            }
            b"Do" => {
                if painted || leaf.is_some() || op.operands.len() != 1 {
                    return Err(bad());
                }
                let key = op.name(0).ok_or_else(bad)?;
                let raw = doc.resolve(xo.get(key).ok_or_else(bad)?);
                let Object::Stream(stream) = &*raw else {
                    return Err(bad());
                };
                leaf = Some(match stream.dict.name(b"Subtype") {
                    Some(b"Image") => {
                        image_ok(&stream.dict)?;
                        let seen = ctm.bbox([0., 0., 1., 1.]);
                        let own = clip
                            .map_or(Some(seen), |c| inter(seen, c))
                            .ok_or_else(bad)?;
                        Found::Mark(Shape::Image, own)
                    }
                    Some(b"Form") if !nested => Found::Form {
                        name: key.to_vec(),
                        at,
                        ctm,
                        clip,
                    },
                    _ => return Err(bad()),
                });
                done = true;
            }
            _ => return Err(bad()),
        }
    }
    if depth != 0 || open {
        return Err(bad());
    }
    let found = match leaf {
        Some(found) if !painted => found,
        None if painted => {
            let own = ink.ok_or_else(bad)?;
            Found::Mark(
                if only_re {
                    Shape::Rectangle
                } else {
                    Shape::Path
                },
                own,
            )
        }
        _ => return Err(bad()),
    };
    if let Found::Mark(_, own) = &found
        && !(own.iter().all(|v| v.abs() <= 1e7) && own[0] < own[2] && own[1] < own[3])
    {
        return Err(bad());
    }
    Ok(found)
}
fn mark_bounds(
    ops: &[Op],
    outer: Matrix,
    xo: &Dict,
    doc: &Document,
    nested: bool,
) -> Result<Rect, ErrorBody> {
    match walk(ops, outer, xo, doc, nested, &mut MAX_OPS.clone())? {
        Found::Mark(_, own) => Ok(own),
        Found::Form { .. } => Err(bad()),
    }
}
#[derive(Clone)]
struct Item {
    /// Index into `Inventory::scopes` when the mark is inside a drawn form.
    scope: Option<usize>,
    /// The group's bytes in its own content (page or form).
    bytes: Range<usize>,
    ops: Vec<Op>,
    shape: Shape,
    /// Page-space bounds of what the mark paints, clips included.
    bounds: Rect,
    /// Space the group is written in, to page space.
    outer: Matrix,
    /// What the clips around the group let through, in page space.
    limit: Rect,
    /// Its look depends on nothing set around it, so it can change its place in the stacking order.
    free: bool,
}
/// One drawing of a form XObject: where it is drawn on the page and what it contains.
struct Scope {
    host: Range<usize>,
    host_ops: Vec<Op>,
    /// Index of the `Do` in `host_ops`.
    at: usize,
    dict: Dict,
    data: Vec<u8>,
    /// The form's own resources; `None` when it uses the page's.
    res: Option<Dict>,
}
struct Inventory {
    pieces: pdfcraft_content::Pieces,
    scopes: Vec<Scope>,
    items: Vec<Item>,
    /// The content ends in the state it began in, so more can be drawn after it.
    clean: bool,
}
/// Graphics state around a mark, as far as it decides whether the mark can be edited alone.
#[derive(Clone)]
struct State {
    ctm: Matrix,
    limit: Rect,
    /// Every clip so far was one upright rectangle, so `limit` is exact.
    exact: bool,
    coloured: bool,
    stated: bool,
    /// Under a soft mask or a state that cannot be read: its look is tied to its place.
    masked: bool,
}
struct Placed {
    bytes: Range<usize>,
    ops: Vec<Op>,
    found: Found,
    state: State,
    marked: bool,
}
/// Every self-contained picture or drawing of a stream. Text and all other content is passed over:
/// an edit rewrites one mark's own bytes, so what is not understood stays exactly as it is.
/// Only content whose structure cannot be followed (unparsed bytes, unbalanced `q`) is refused.
fn scan(
    doc: &Document,
    data: &[u8],
    res: &Dict,
    start: State,
    nested: bool,
) -> Result<(Vec<Placed>, bool), ErrorBody> {
    let parsed = pdfcraft_content::parse(data);
    let ops = &parsed.ops;
    let tail = ops.last().map_or(0, |op| op.span.end);
    if parsed.skipped != 0
        || ops.len() > MAX_OPS
        || !data.get(tail..).ok_or_else(bad)?.iter().all(u8::is_ascii_whitespace)
    {
        return Err(bad());
    }
    let (mut close, mut open) = (vec![0usize; ops.len()], Vec::new());
    for (i, op) in ops.iter().enumerate() {
        if op.is("q") {
            open.push(i);
        } else if op.is("Q") {
            close[open.pop().ok_or_else(bad)?] = i;
        }
    }
    if !open.is_empty() {
        return Err(bad());
    }
    let xo = dictionary(doc, res, b"XObject")?;
    let states = dictionary(doc, res, b"ExtGState")?;
    // Failed tries at nested groups may not add up to more than a few passes over the page.
    let mut budget = ops.len() * 4 + 64;
    let (mut out, mut stack, mut st) = (Vec::new(), Vec::new(), start.clone());
    let (mut text, mut layers) = (false, Vec::<bool>::new());
    // The path being built: its only rectangle, or None once it is anything else.
    let (mut path, mut segments, mut clip) = (None::<Rect>, 0usize, false);
    let mut pts: Vec<[f64; 2]> = Vec::new();
    let mut i = 0;
    while i < ops.len() {
        let op = &ops[i];
        let usable = !text && segments == 0 && !st.masked && st.exact && !layers.contains(&true);
        let mut place = |range: Range<usize>, ops: Vec<Op>, found: Found, st: &State| {
            out.push(Placed { bytes: range, ops, found, state: st.clone(), marked: !layers.is_empty() });
        };
        match op.op.as_slice() {
            b"q" => {
                if usable
                    && let group = &ops[i..=close[i]]
                    && let Ok(found) = walk(group, st.ctm, &xo, doc, nested, &mut budget)
                {
                    place(op.span.start..ops[close[i]].span.end, group.to_vec(), found, &st);
                    for op in &ops[i..=close[i]] {
                        match op.op.as_slice() {
                            b"BMC" | b"BDC" => layers.push(false),
                            b"EMC" => {
                                layers.pop().ok_or_else(bad)?;
                            }
                            _ => {}
                        }
                    }
                    i = close[i];
                } else {
                    stack.push(st.clone());
                }
            }
            b"Q" => st = stack.pop().ok_or_else(bad)?,
            b"Do" | b"BI" if usable => {
                // Drawn beside other things in its group: the one operator gets a group of its own.
                let own = vec![Op::new("q", vec![]), op.clone(), Op::new("Q", vec![])];
                if ortho(&st.ctm) && let Ok(found) = walk(&own, st.ctm, &xo, doc, nested, &mut budget) {
                    place(op.span.clone(), own, found, &st);
                }
            }
            b"cm" => st.ctm = Matrix(args::<6>(op)?).then(&st.ctm),
            b"BT" => text = true,
            b"ET" => text = false,
            b"BMC" | b"BDC" => layers.push(op.name(0) == Some(b"OC".as_slice())),
            b"EMC" => {
                layers.pop().ok_or_else(bad)?;
            }
            b"gs" => {
                st.stated = true;
                let state = op.name(0).and_then(|n| states.get(n)).and_then(|v| doc.dict(v));
                match state.as_ref().map(|d| d.get(b"SMask").map(|m| doc.resolve(m))) {
                    None => st.masked = true,
                    Some(Some(m)) => st.masked = !matches!(&*m, Object::Name(n) if n.as_slice() == b"None"),
                    Some(None) => {}
                }
            }
            b"w" | b"J" | b"j" | b"M" | b"i" | b"d" | b"ri" => st.stated = true,
            b"g" | b"G" | b"rg" | b"RG" | b"k" | b"K" | b"cs" | b"CS" | b"sc" | b"SC" | b"scn" | b"SCN" => {
                st.coloured = true;
            }
            b"re" => {
                let [x, y, w, h] = args::<4>(op)?;
                path = (segments == 0 && ortho(&st.ctm))
                    .then(|| st.ctm.bbox([x.min(x + w), y.min(y + h), x.max(x + w), y.max(y + h)]));
                segments += 1;
            }
            b"m" | b"l" => {
                let [x, y] = args::<2>(op)?;
                let (x, y) = st.ctm.apply(x, y);
                // One outline of lines from the start of the path; anything else is no rectangle.
                if (pts.len() == segments) && (op.is("l") || segments == 0) && segments < 6 {
                    pts.push([x, y]);
                } else {
                    pts.clear();
                }
                (path, segments) = (boxed(&pts), segments + 1);
            }
            b"c" | b"v" | b"y" => {
                pts.clear();
                (path, segments) = (None, segments + 1);
            }
            b"W" | b"W*" => clip = true,
            b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                if clip {
                    match path.and_then(|r| inter(r, st.limit)) {
                        Some(r) => st.limit = r,
                        None => st.exact = false,
                    }
                }
                (path, segments, clip) = (None, 0, false);
                pts.clear();
            }
            _ => {}
        }
        i += 1;
    }
    if text || !layers.is_empty() || segments != 0 {
        return Err(bad());
    }
    let clean = st.ctm.0 == start.ctm.0 && st.limit == start.limit && st.exact && !st.coloured && !st.stated;
    Ok((out, clean))
}
/// A mark as an item, or None when part of it is hidden or its look is not its own.
fn item(p: Placed, page: Rect, scope: Option<usize>) -> Option<Item> {
    let Found::Mark(shape, bounds) = p.found else { return None };
    let image = shape == Shape::Image;
    let area = |r: Rect| (r[2] - r[0]) * (r[3] - r[1]);
    // A clip often cuts a sliver of its picture; the picture may go on losing that much, no more.
    let l = p.state.limit;
    let limit = [l[0].min(bounds[0]), l[1].min(bounds[1]), l[2].max(bounds[2]), l[3].max(bounds[3])];
    let sliver = l.iter().zip(&limit).all(|(a, b)| (a - b).abs() <= SLIVER);
    // A drawing takes its line width from around it, and a page-wide one is the background.
    let stencil = p.ops.iter().filter_map(|o| o.inline.as_ref()).any(|(d, _)| [b"IM".as_slice(), b"ImageMask"].iter().any(|k| d.get(k).is_some()));
    let free = scope.is_none() && !p.marked && !p.state.stated && (image && !stencil || !p.state.coloured) && !p.ops.iter().any(tag_mark);
    (sliver && (image || !p.state.stated && area(bounds) < 0.9 * area(page))).then(|| Item {
        scope,
        bytes: p.bytes,
        ops: p.ops,
        shape,
        bounds,
        outer: p.state.ctm,
        limit,
        free,
    })
}
fn plain_colours(doc: &Document, res: &Dict) -> Result<(), ErrorBody> {
    let spaces = dictionary(doc, res, b"ColorSpace")?;
    if [b"DefaultRGB".as_slice(), b"DefaultGray"]
        .iter()
        .any(|k| spaces.get(k).is_some())
    {
        return Err(bad());
    }
    Ok(())
}
fn expand(
    doc: &Document,
    page_res: &Dict,
    page: Rect,
    (name, at, ctm, clip): (&[u8], usize, Matrix, Option<Rect>),
    (host, host_ops, around): (Range<usize>, Vec<Op>, Rect),
    budget: &mut usize,
    inv: &mut Inventory,
) -> Result<(), ErrorBody> {
    if inv.scopes.len() >= MAX_FORMS {
        return Err(bad());
    }
    let xo = dictionary(doc, page_res, b"XObject")?;
    let raw = doc.resolve(xo.get(name).ok_or_else(bad)?);
    let Object::Stream(stream) = &*raw else {
        return Err(bad());
    };
    let dict = &stream.dict;
    if dict.iter().any(|(k, _)| {
        !matches!(
            k.as_slice(),
            b"Type"
                | b"Subtype"
                | b"BBox"
                | b"Matrix"
                | b"Resources"
                | b"Length"
                | b"Filter"
                | b"DecodeParms"
                | b"FormType"
                | b"Group"
                | b"Name"
                | b"LastModified"
                | b"PTEX.FileName"
                | b"PTEX.PageNumber"
                | b"PTEX.InfoDict"
        )
    }) {
        return Err(bad());
    }
    let b = numbers::<4>(doc, dict.get(b"BBox").ok_or_else(bad)?).ok_or_else(bad)?;
    let form = match dict.get(b"Matrix") {
        Some(m) => Matrix(numbers::<6>(doc, m).ok_or_else(bad)?),
        None => Matrix::IDENTITY,
    };
    let outer = form.then(&ctm);
    if !ortho(&outer) {
        return Err(bad());
    }
    let seen = outer.bbox([
        b[0].min(b[2]),
        b[1].min(b[3]),
        b[0].max(b[2]),
        b[1].max(b[3]),
    ]);
    let limit = clip
        .map_or(Some(seen), |c| inter(seen, c))
        .and_then(|r| inter(r, around))
        .ok_or_else(bad)?;
    let data = stream.decoded_within(*budget).map_err(|_| bad())?;
    *budget = budget.checked_sub(data.len()).ok_or_else(bad)?;
    let own = match dict.get(b"Resources") {
        Some(r) => Some(doc.dict(r).ok_or_else(bad)?),
        None => None,
    };
    let res = own.as_ref().unwrap_or(page_res);
    let index = inv.scopes.len();
    let start = State { ctm: outer, limit, exact: true, coloured: false, stated: false, masked: false };
    let (placed, _) = scan(doc, &data, res, start, true)?;
    let found = placed.into_iter().filter_map(|p| item(p, page, Some(index)));
    inv.items.extend(found);
    inv.scopes.push(Scope { host, host_ops, at, dict: dict.clone(), data, res: own });
    Ok(())
}
fn inventory(
    doc: &Document,
    p: &Page,
    control: Option<&ExecutionControl>,
) -> Result<Inventory, ErrorBody> {
    let pieces = crate::text_edit::pieces(doc, p, control)?;
    if pieces.data().len() > MAX_BYTES {
        return Err(bad());
    }
    let res = dictionary(doc, &p.dict, b"Resources")?;
    let page = p.crop(doc);
    let start = State {
        ctm: Matrix::IDENTITY,
        limit: [-1e7, -1e7, 1e7, 1e7],
        exact: true,
        coloured: false,
        stated: false,
        masked: false,
    };
    let (placed, clean) = scan(doc, pieces.data(), &res, start, false)?;
    let mut inv = Inventory {
        pieces: pdfcraft_content::Pieces::default(),
        scopes: vec![],
        items: vec![],
        clean,
    };
    let mut budget = MAX_BYTES;
    for p in placed {
        if let Found::Form { name, at, ctm, clip } = &p.found {
            // A form that cannot be opened up is passed over like any other content.
            let host = (p.bytes.clone(), p.ops.clone(), p.state.limit);
            let _ = expand(doc, &res, page, (name, *at, *ctm, *clip), host, &mut budget, &mut inv);
        } else {
            inv.items.extend(item(p, page, None));
        }
    }
    inv.pieces = pieces;
    Ok(inv)
}
/// The topmost mark at a point: content is painted in order, so the last one is what is seen there.
fn selected(items: &[Item], pt: [f64; 2]) -> Result<usize, ErrorBody> {
    items.iter().rposition(|i| within([pt[0], pt[1], pt[0], pt[1]], i.bounds)).ok_or_else(bad)
}
/// Links and form fields do not follow what is drawn under them.
fn under_link(doc: &Document, p: &Page, area: Rect) -> bool {
    let Some(annots) = p.dict.get(b"Annots") else { return false };
    let annots = doc.resolve(annots);
    let Object::Array(list) = &*annots else { return true };
    list.iter().filter_map(|a| doc.dict(a)).any(|a| {
        matches!(a.name(b"Subtype"), Some(b"Link" | b"Widget"))
            && a.get(b"Rect").and_then(|r| numbers::<4>(doc, r)).is_none_or(|r| {
                inter([r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])], area).is_some()
            })
    })
}
/// The leading `cm` of a group, which edits fold into instead of stacking another.
fn lead(ops: &[Op]) -> Option<Matrix> {
    ops.get(1)
        .filter(|o| o.is("cm"))
        .and_then(|o| o.nums::<6>().filter(|_| o.operands.len() == 6))
        .map(Matrix)
}
/// Apply `t` to the whole group (clip and state included) in the space the group is written in.
fn prepend(ops: &mut Vec<Op>, t: Matrix) {
    match lead(ops) {
        Some(m) => ops[1] = cm_op(m.then(&t)),
        None => ops.insert(1, cm_op(t)),
    }
}
fn fit(from: Rect, to: Rect, stretch: bool) -> Rect {
    if stretch {
        return to;
    }
    let scale = ((to[2] - to[0]) / (from[2] - from[0])).min((to[3] - to[1]) / (from[3] - from[1]));
    let w = (from[2] - from[0]) * scale;
    let h = (from[3] - from[1]) * scale;
    let x = (to[0] + to[2] - w) / 2.;
    let y = (to[1] + to[3] - h) / 2.;
    [x, y, x + w, y + h]
}
fn bitmap(doc: &mut Document, encoded: &Value) -> Result<(Object, Rect), ErrorBody> {
    let text = encoded
        .as_str()
        .filter(|s| s.len() <= 6 * 1024 * 1024)
        .ok_or_else(bad)?;
    let bytes = STANDARD.decode(text).map_err(|_| bad())?;
    let format = image::guess_format(&bytes).map_err(|_| bad())?;
    if !matches!(format, image::ImageFormat::Png | image::ImageFormat::Jpeg) {
        return Err(bad());
    }
    let decoder = image::ImageReader::with_format(Cursor::new(&bytes), format);
    let (w, h) = decoder.into_dimensions().map_err(|_| bad())?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > 4_000_000 {
        return Err(bad());
    }
    use image::ImageDecoder;
    let mut decoder = image::ImageReader::with_format(Cursor::new(&bytes), format)
        .into_decoder()
        .map_err(|_| bad())?;
    if decoder.icc_profile().map_err(|_| bad())?.is_some()
        || decoder.orientation().map_err(|_| bad())? != image::metadata::Orientation::NoTransforms
    {
        return Err(bad());
    }
    if !matches!(
        decoder.color_type(),
        image::ColorType::L8
            | image::ColorType::La8
            | image::ColorType::Rgb8
            | image::ColorType::Rgba8
    ) {
        return Err(bad());
    }
    let pixels = image::DynamicImage::from_decoder(decoder).map_err(|_| bad())?;
    let mut dict = Dict::new();
    for (k, v) in [
        (b"Type".as_slice(), Object::name("XObject")),
        (b"Subtype", Object::name("Image")),
        (b"Width", Object::Int(w.into())),
        (b"Height", Object::Int(h.into())),
        (b"BitsPerComponent", Object::Int(8)),
    ] {
        dict.set(k.to_vec(), v);
    }
    if pixels.color().has_alpha() {
        let alpha: Vec<_> = pixels
            .as_bytes()
            .chunks_exact(pixels.color().channel_count() as usize)
            .map(|p| p[p.len() - 1])
            .collect();
        let mut mask = dict.clone();
        mask.set(b"ColorSpace".to_vec(), Object::name("DeviceGray"));
        dict.set(
            b"SMask".to_vec(),
            Object::Ref(doc.add(Object::Stream(Stream::flate(mask, &alpha)))),
        );
    }
    dict.set(b"ColorSpace".to_vec(), Object::name("DeviceRGB"));
    let rgb = pixels.into_rgb8();
    Ok((
        Object::Ref(doc.add(Object::Stream(Stream::flate(dict, rgb.as_raw())))),
        [0., 0., w.into(), h.into()],
    ))
}
/// Where the object was and, unless it was deleted, where it is now, in page space.
type Bounds = (Rect, Option<Rect>);
type Expected = ([u8; 32], Dict, Rect, Option<FormCopy>, Option<(Shape, Rect)>);
pub struct Edit {
    pub page: usize,
    pub command: Map<String, Value>,
    expected: RefCell<Option<Expected>>,
    bounds: std::cell::Cell<Option<Bounds>>,
}
impl Edit {
    pub fn new(page: usize, command: &Map<String, Value>) -> Self {
        Self {
            page,
            command: command.clone(),
            expected: RefCell::new(None),
            bounds: std::cell::Cell::new(None),
        }
    }
    /// Of the last `apply`.
    pub(crate) fn bounds(&self) -> Option<Bounds> {
        self.bounds.get()
    }
    pub fn probe(
        &self,
        doc: &Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Value, ErrorBody> {
        let p = page(doc, self.page)?;
        let inv = inventory(doc, &p, control)?;
        let item = &inv.items[selected(
            &inv.items,
            drawing::point(doc, &p, self.command.get("point").unwrap_or(&Value::Null))?,
        )?];
        Ok(
            json!({"ok":true,"object_type":item.shape.name(),"rect":crate::overlay::displayed_box(&p,doc,item.bounds)?}),
        )
    }
}
impl Mutation for Edit {
    fn label(&self) -> &str {
        KIND
    }
    fn apply(
        &self,
        doc: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let p = page(doc, self.page)?;
        let inv = inventory(doc, &p, control)?;
        let cmd = &self.command;
        let arg = |k: &str| cmd.get(k).unwrap_or(&Value::Null);
        let action = arg("action").as_str().ok_or_else(bad)?;
        // On a turned page "left", "flip across" and a new picture's upright would mean another side.
        if p.rotation(doc) != 0
            && (matches!(action, "insert" | "align") || [arg("flip_h"), arg("flip_v")].iter().any(|v| v.as_bool() == Some(true)))
        {
            return Err(bad());
        }
        let mut res = dictionary(doc, &p.dict, b"Resources")?;
        let source = inv.pieces.data();
        let index = if action == "insert" {
            None
        } else {
            Some(selected(
                &inv.items,
                drawing::point(doc, &p, arg("point"))?,
            )?)
        };
        let old = index.map(|i| &inv.items[i]);
        let scope = old.and_then(|o| o.scope).map(|s| &inv.scopes[s]);
        let outer = old.map_or(Matrix::IDENTITY, |o| o.outer);
        // An edit in a form's space is the page-space edit conjugated by the form's placement.
        let conj = |s: Matrix| -> Result<Matrix, ErrorBody> {
            Ok(outer.then(&s).then(&outer.invert().ok_or_else(bad)?))
        };
        let stretch = arg("stretch").as_bool().unwrap_or(false);
        let mut ops = old.map(|o| o.ops.clone()).unwrap_or_default();
        let mut fres = scope.and_then(|s| s.res.clone());
        let mut destination = None;
        if matches!(action, "insert" | "replace") {
            if old.is_some_and(|o| o.shape != Shape::Image) || (scope.is_some() && fres.is_none()) {
                return Err(bad());
            }
            let (img, natural) = bitmap(doc, arg("image"))?;
            let target = fres.as_mut().unwrap_or(&mut res);
            plain_colours(doc, target)?;
            let mut xo = dictionary(doc, target, b"XObject")?;
            let name = format!("DfvImage{}", img.as_ref().ok_or_else(bad)?.num);
            if xo.get(name.as_bytes()).is_some() {
                return Err(bad());
            }
            xo.set(name.as_bytes().to_vec(), img);
            target.set(b"XObject".to_vec(), Object::Dict(xo));
            let draw = Op::new("Do", vec![Object::name(&name)]);
            if old.is_some() {
                *ops.iter_mut().find(|o| o.is("Do") || o.is("BI")).ok_or_else(bad)? = draw;
            } else {
                let to = fit(natural, drawing::rect(doc, &p, arg("rect"))?, stretch);
                ops = vec![
                    Op::new("q", vec![]),
                    cm_op(Matrix(pdfcraft_edit::rect_to_rect([0., 0., 1., 1.], to))),
                    draw,
                    Op::new("Q", vec![]),
                ];
            }
        }
        let before = match old {
            Some(o) => o.bounds,
            None => mark_bounds(&ops, outer, &dictionary(doc, &res, b"XObject")?, doc, false)?,
        };
        if matches!(action, "transform" | "align" | "delete") && under_link(doc, &p, before) {
            return Err(refused(
                "object_link",
                "A link or form field lies on this picture or shape and would stay behind; nothing was changed.",
            ));
        }
        match action {
            "insert" | "replace" | "delete" => {}
            "front" | "back" => {
                // Stacking order is the page's; inside a form it would only reorder the form.
                if !old.is_some_and(|o| o.free) {
                    return Err(refused(
                        "object_order_fixed",
                        "This picture or shape is tied to what is drawn around it, so its place in front or behind cannot change; nothing was changed.",
                    ));
                }
                prepend(&mut ops, outer);
                destination = Some(if action == "front" { source.len() } else { 0 });
            }
            "transform" => {
                let target = if arg("rect").is_null() {
                    before
                } else {
                    fit(before, drawing::rect(doc, &p, arg("rect"))?, stretch)
                };
                let turns = arg("quarters").as_i64().unwrap_or(0);
                if !(-3..=3).contains(&turns) {
                    return Err(bad());
                }
                let scale = Matrix(pdfcraft_edit::rect_to_rect(before, target));
                let turn = Matrix(pdfcraft_edit::turn_about_centre(
                    target,
                    turns as i32,
                    arg("flip_h").as_bool().unwrap_or(false),
                    arg("flip_v").as_bool().unwrap_or(false),
                ));
                prepend(&mut ops, conj(scale.then(&turn))?);
            }
            "align" => {
                let other = selected(&inv.items, drawing::point(doc, &p, arg("anchor"))?)?;
                if Some(other) == index {
                    return Err(bad());
                }
                let a = inv.items[other].bounds;
                let (x, y) = match arg("edge").as_str() {
                    Some("left") => (a[0] - before[0], 0.),
                    Some("right") => (a[2] - before[2], 0.),
                    Some("top") => (0., a[3] - before[3]),
                    Some("bottom") => (0., a[1] - before[1]),
                    Some("center") => ((a[0] + a[2] - before[0] - before[2]) / 2., 0.),
                    Some("middle") => (0., (a[1] + a[3] - before[1] - before[3]) / 2.),
                    _ => return Err(bad()),
                };
                prepend(&mut ops, conj(Matrix::translate(x, y))?);
            }
            "crop" => {
                let target = drawing::rect(doc, &p, arg("rect"))?;
                if old.is_none_or(|o| o.shape != Shape::Image) || !within(target, before) {
                    return Err(bad());
                }
                // The clip goes after the leading `cm`, so it keeps the image's own unit space.
                let first = lead(&ops);
                let space = first.unwrap_or(Matrix::IDENTITY).then(&outer);
                let [l, b, r, t] = space.invert().ok_or_else(bad)?.bbox(target);
                let at = if first.is_some() { 2 } else { 1 };
                let clip = [
                    Op::new("re", [l, b, r - l, t - b].map(real).to_vec()),
                    Op::new("W", vec![]),
                    Op::new("n", vec![]),
                ];
                let had = ops
                    .get(at..at + 3)
                    .is_some_and(|w| w[0].is("re") && w[1].is("W") && w[2].is("n"));
                ops.splice(at..if had { at + 3 } else { at }, clip)
                    .for_each(drop);
            }
            _ => {
                return Err(refused(
                    "object_action_unknown",
                    "This picture or shape action is not one of select, transform, align, crop, replace, front, back, delete or insert; nothing was changed.",
                ));
            }
        }
        let xo = dictionary(doc, fres.as_ref().unwrap_or(&res), b"XObject")?;
        let after = if action == "delete" {
            before
        } else {
            let space = if destination.is_some() { Matrix::IDENTITY } else { outer };
            mark_bounds(&ops, space, &xo, doc, scope.is_some())?
        };
        // A picture that already bleeds off the page may stay or be removed; nothing is pushed further out.
        let room = hull(Some(p.crop(doc)), old.map(|_| before)).ok_or_else(bad)?;
        if !within(after, room) || old.is_some_and(|o| !within(after, o.limit)) {
            return Err(bad());
        }
        let wrap = |mut b: Vec<u8>| {
            b.insert(0, b'\n');
            b.push(b'\n');
            b
        };
        let encoded = wrap(if action == "delete" {
            ops.retain(tag_mark);
            serialize_ops(&ops)
        } else {
            serialize_ops(&ops)
        });
        let mut bytes = source.to_vec();
        let mut copy: Option<FormCopy> = None;
        match scope {
            None => {
                let at = if old.is_none() { Some(source.len()) } else { destination };
                match (old, at) {
                    (Some(o), None) => bytes.splice(o.bytes.clone(), encoded).for_each(drop),
                    (_, pos) => {
                        if let Some(o) = old {
                            bytes.splice(o.bytes.clone(), *b"\n").for_each(drop);
                        }
                        if pos == Some(0) {
                            bytes.splice(0..0, encoded).for_each(drop);
                        } else {
                            if !inv.clean {
                                bytes.splice(0..0, *b"q\n").for_each(drop);
                                bytes.extend_from_slice(b"\nQ\n");
                            }
                            bytes.extend_from_slice(&encoded);
                        }
                    }
                }
            }
            Some(s) => {
                // Copy on write: this drawing gets its own form; every other user keeps the original.
                let mut data = s.data.clone();
                data.splice(old.ok_or_else(bad)?.bytes.clone(), encoded)
                    .for_each(drop);
                let mut dict = s.dict.clone();
                if action == "replace" {
                    dict.set(b"Resources".to_vec(), Object::Dict(fres.ok_or_else(bad)?));
                }
                let made = form_copy::add_copy(doc, &mut res, dict, &data).map_err(|_| bad())?;
                let mut host = s.host_ops.clone();
                host[s.at] = Op::new("Do", vec![Object::Name(made.0.clone())]);
                bytes
                    .splice(s.host.clone(), wrap(serialize_ops(&host)))
                    .for_each(drop);
                copy = Some(made);
            }
        }
        let digest = Sha256::digest(&bytes).into();
        let stream = Object::Ref(doc.add(Object::Stream(Stream::flate(Dict::new(), &bytes))));
        let resources = scope.is_some() || matches!(action, "insert" | "replace");
        doc.update_dict(p.obj, |d| {
            d.set(b"Contents".to_vec(), stream);
            if resources {
                d.set(b"Resources".to_vec(), Object::Dict(res.clone()));
            }
        })
        .map_err(|_| bad())?;
        let region = crate::overlay::displayed_box(
            &p,
            doc,
            [
                before[0].min(after[0]),
                before[1].min(after[1]),
                before[2].max(after[2]),
                before[3].max(after[3]),
            ],
        )?;
        let placed = (action != "delete").then(|| {
            (old.map_or(Shape::Image, |o| o.shape), after)
        });
        self.bounds.set(Some((before, (action != "delete").then_some(after))));
        self.expected.replace(Some((digest, res, region, copy, placed)));
        let attrs = json!({"rect":crate::overlay::displayed_box(&p,doc,after)?,"action":action,"region":region});
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects: BTreeSet::from([p.obj.num]),
                pages: BTreeSet::from([self.page]),
                new_objects: true,
                ..Default::default()
            },
            fields: attrs.as_object().unwrap().clone(),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let a = page(before, self.page)?;
        let b = page(after, self.page)?;
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for k in [b"Contents".as_slice(), b"Resources"] {
            ad.remove(k);
            bd.remove(k);
        }
        let expected = self.expected.borrow();
        let (digest, res, region, copy, placed) = expected.as_ref().ok_or_else(bad)?;
        let inv = inventory(after, &b, None)?;
        let data = inv.pieces.data().strip_suffix(b" ").ok_or_else(bad)?;
        // The writer prints a page box's `0.0` as `0`: the same page.
        if !same_dict(&ad, &bd)
            || &dictionary(after, &b.dict, b"Resources")? != res
            || &<[u8; 32]>::from(Sha256::digest(data)) != digest
        {
            return Err(bad());
        }
        // The edited mark reads back where it was put.
        if placed.as_ref().is_some_and(|(shape, at)| {
            !inv.items.iter().any(|i| {
                i.shape == *shape && i.bounds.iter().zip(at).all(|(a, b)| (a - b).abs() < 0.01)
            })
        }) {
            return Err(bad());
        }
        if let Some(copy) = copy {
            form_copy::check_copy(after, res, copy).map_err(|_| bad())?;
        }
        crate::text_edit::pixel_guard(before, after, self.page, *region)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn doc_with(content: &str) -> Document {
        Document::open(std::sync::Arc::new(crate::formula_tests::pdf_custom(
            "", "<< >>", content,
        )))
        .unwrap()
    }
    /// A page of 200 × 200 points with extra objects numbered from 5.
    fn doc_objects(resources: &str, content: &str, extra: &[String]) -> Document {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources {resources} /Contents 4 0 R >>"
            ),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        objects.extend_from_slice(extra);
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (n, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        Document::open(std::sync::Arc::new(out)).unwrap()
    }
    fn stream(dict: &str, body: &str) -> String {
        format!(
            "<< {dict} /Length {} >>\nstream\n{body}\nendstream",
            body.len()
        )
    }
    fn staged(doc: &Document, command: Value) -> Document {
        let mut out = Document::open(doc.bytes().clone()).unwrap();
        Edit::new(0, command.as_object().unwrap())
            .apply(&mut out, None)
            .unwrap();
        out
    }
    fn items(doc: &Document) -> Inventory {
        inventory(doc, &page(doc, 0).unwrap(), None).unwrap()
    }
    #[test]
    fn side_by_side_rectangle_move_uses_display_coordinates() {
        let doc = doc_with("q 1 0 0 rg 10 10 20 20 re f Q q 0 g 50 10 20 20 re f Q");
        let moved = staged(
            &doc,
            json!({"point":[20,180],"action":"transform","rect":[70,50,90,70]}),
        );
        let inv = items(&moved);
        assert_eq!(inv.items[0].bounds, [70., 130., 90., 150.]);
        assert_eq!(inv.items[1].bounds, [50., 10., 70., 30.]);
        assert_eq!(items(&doc).items[0].bounds, [10., 10., 30., 30.]);
    }
    #[test]
    fn only_whole_marks_are_offered_and_the_topmost_wins() {
        let command = json!({"point":[20,180]});
        let edit = Edit::new(0, command.as_object().unwrap());
        for content in [
            "q 0 0 25 25 re W n q 0 g 10 10 20 20 re f Q q 1 g 50 50 20 20 re f Q Q",
            "q BT ET Q",
            "10 10 20 20 re f",
            "q 0 0 1 sc 10 10 20 20 re f Q",
        ] {
            assert!(edit.probe(&doc_with(content), None).is_err(), "{content}");
        }
        let two = doc_with("q 0 g 10 10 20 20 re f Q q 1 g 15 15 20 20 re f Q");
        assert_eq!(edit.probe(&two, None).unwrap()["rect"], json!([15., 165., 35., 185.]));
        // A clip that covers only the selected mark belongs to it.
        let alone = doc_with("q 0 0 100 100 re W n q 0 g 10 10 20 20 re f Q Q");
        assert_eq!(
            edit.probe(&alone, None).unwrap()["object_type"],
            "rectangle"
        );
    }
    #[test]
    fn stroked_curves_include_width_and_move_with_their_state() {
        let line = doc_with("q 4 w 1 j 1 J 10 10 m 50 10 l 50 40 l S Q");
        assert_eq!(items(&line).items[0].bounds, [8., 8., 52., 42.]);
        let bow = doc_with("q 10 10 m 10 50 50 50 50 10 c f Q");
        assert_eq!(items(&bow).items[0].bounds, [10., 10., 50., 40.]);
        let moved = staged(
            &line,
            json!({"point":[30,160],"action":"transform","rect":[58,108,102,142]}),
        );
        assert_eq!(items(&moved).items[0].bounds, [58., 58., 102., 92.]);
    }
    #[test]
    fn nested_matrices_compose_for_images() {
        let image = stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8",
            "abc",
        );
        let doc = doc_objects(
            "<< /XObject << /Im 5 0 R >> >>",
            "q 2 0 0 2 0 0 cm q 20 0 0 20 10 10 cm /Im Do Q Q",
            &[image],
        );
        let inv = items(&doc);
        assert_eq!(inv.items[0].shape, Shape::Image);
        assert_eq!(inv.items[0].bounds, [20., 20., 60., 60.]);
    }
    #[test]
    fn shared_form_marks_are_copied_for_the_selected_drawing_only() {
        let form = stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 200 200] /Resources << >>",
            "q 1 0 0 rg 10 10 20 20 re f Q q 0 g 100 100 20 20 re f Q",
        );
        let doc = doc_objects(
            "<< /XObject << /Fm 5 0 R >> >>",
            "q /Fm Do Q q 1 0 0 1 50 0 cm /Fm Do Q",
            &[form],
        );
        assert_eq!(items(&doc).items.len(), 4);
        let moved = staged(
            &doc,
            json!({"point":[20,180],"action":"transform","rect":[70,130,90,150]}),
        );
        let inv = items(&moved);
        assert_eq!(inv.items.len(), 4);
        assert_eq!(inv.items[0].bounds, [70., 50., 90., 70.]);
        assert_eq!(inv.items[1].bounds, [100., 100., 120., 120.]);
        assert_eq!(inv.items[2].bounds, [60., 10., 80., 30.]);
        let named = |i: usize| {
            inv.scopes[i].host_ops[inv.scopes[i].at]
                .name(0)
                .map(<[u8]>::to_vec)
        };
        assert_ne!(named(0), named(1));
        assert!(named(0).is_some_and(|n| n.starts_with(b"DfvForm")));
    }
    #[test]
    fn a_picture_among_text_tags_and_state_moves_alone() {
        let image = stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace [/ICCBased 6 0 R] /BitsPerComponent 8",
            "abc",
        );
        let doc = |content: &str| {
            doc_objects(
                "<< /XObject << /Im 5 0 R >> /ExtGState << /M << /SMask << >> >> /A << /ca 0.5 >> >> >>",
                content,
                &[image.clone(), stream("/N 3", "x")],
            )
        };
        let page = "0.5 0 0 0.5 0 0 cm /Cs cs 0 sc BT (a) Tj ET q 0 0 300 300 re W n /P <</MCID 0>> BDC \
            q 1 0 0 1 20 20 cm BT (b) Tj ET 40 0 0 40 0 0 cm /Im Do Q EMC Q";
        let moved = staged(&doc(page), json!({"point":[20,180],"action":"transform","rect":[60,150,80,170]}));
        assert_eq!(items(&moved).items[0].bounds, [60., 30., 80., 50.]);
        let data = items(&moved).pieces.data().to_vec();
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("(a) Tj") && text.contains("(b) Tj") && text.contains("EMC Q"));
        let refused = |content: &str, command: Value| {
            let mut d = doc(content);
            Edit::new(0, command.as_object().unwrap()).apply(&mut d, None).err().unwrap().reason
        };
        // Outside the clip around it, or out of its tag.
        assert_eq!(refused(page, json!({"point":[20,180],"action":"transform","rect":[150,20,170,40]})), "object_unsupported");
        assert_eq!(refused(page, json!({"point":[20,180],"action":"front"})), "object_order_fixed");
        for tied in ["/M gs q 20 0 0 20 10 10 cm /Im Do Q", "/OC /L BDC q 20 0 0 20 10 10 cm /Im Do Q EMC",
            "0 0 m 90 0 l 0 90 l h W n q 20 0 0 20 10 10 cm /Im Do Q", "q 20 0 0 20 10 10 cm /Im Do"] {
            assert_eq!(refused(tied, json!({"point":[20,180],"action":"select"})), "object_unsupported", "{tied}");
        }
        // A tag closed inside the picture's own group, under a clip drawn as lines.
        let tagged = "/P <</MCID 0>> BDC q 9 9 m 31 9 l 31 31 l 9 31 l h W n q 20 0 0 20 10 10 cm /Im Do Q EMC Q";
        let moved = staged(&doc(tagged), json!({"point":[20,180],"action":"transform","rect":[60,150,80,170]}));
        assert_eq!(items(&moved).items[0].bounds, [60., 30., 80., 50.]);
        let gone = staged(&doc(tagged), json!({"point":[20,180],"action":"delete"}));
        let inv = items(&gone);
        assert!(inv.items.is_empty() && String::from_utf8_lossy(inv.pieces.data()).contains("EMC"));
        let among = "0 0 m 100 0 l 100 100 l 0 100 l h W n BT (a) Tj ET q 101 0 0 20 0 10 cm /Im Do Q";
        assert_eq!(items(&doc(among)).items[0].limit, [0., 0., 101., 100.]);
        // To the front of a page that ends in another state, and an insert there.
        let front = staged(&doc("2 0 0 2 0 0 cm q 10 0 0 10 5 5 cm /Im Do Q q 0 g 8 8 9 9 re f Q"), json!({"point":[12,188],"action":"front"}));
        let inv = items(&front);
        assert_eq!((inv.items.last().unwrap().shape, inv.items.last().unwrap().bounds), (Shape::Image, [10., 10., 30., 30.]));
    }
    /// Apply, save, reopen and run the edit's own check, as a session does.
    fn saved(doc: &Document, command: Value) -> Result<Document, ErrorBody> {
        let edit = Edit::new(0, command.as_object().unwrap());
        let mut out = Document::open(doc.bytes().clone()).unwrap();
        edit.apply(&mut out, None)?;
        let bytes = pdfcraft_cos::write_incremental(&out, &Default::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        edit.check(doc, &after)?;
        Ok(after)
    }
    #[test]
    fn real_page_boxes_and_a_bleeding_picture_are_the_same_page() {
        let image = stream(
            "/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8",
            "abc",
        );
        // Office and print producers write `0.0` boxes and let a picture run a hair past them.
        let doc = doc_objects(
            "<< /XObject << /Im 5 0 R >> >> /CropBox [0.0 0.0 200.0 200.0]",
            "q 201 0 0 20 0 10 cm /Im Do Q",
            &[image],
        );
        let gone = saved(&doc, json!({"point":[20,180],"action":"delete"})).unwrap();
        assert!(items(&gone).items.is_empty());
        let moved = saved(&doc, json!({"point":[20,180],"action":"transform","rect":[10,100,110,110]})).unwrap();
        assert!((items(&moved).items[0].bounds[1] - 90.).abs() < 0.1);
    }
    #[test]
    fn an_inline_picture_is_moved_and_removed() {
        let doc = doc_with("q 40 0 0 40 20 20 cm BI /W 1 /H 1 /CS /RGB /BPC 8 ID abc EI Q BT ET");
        assert_eq!(items(&doc).items[0].shape, Shape::Image);
        let moved = saved(&doc, json!({"point":[30,170],"action":"transform","rect":[100,40,140,80]})).unwrap();
        assert_eq!(items(&moved).items[0].bounds, [100., 120., 140., 160.]);
        assert!(items(&saved(&doc, json!({"point":[30,170],"action":"delete"})).unwrap()).items.is_empty());
    }
    #[test]
    fn a_turned_page_keeps_screen_coordinates_and_refuses_sided_actions() {
        let doc = doc_objects("<< >> /Rotate 90", "q 0 g 10 20 30 40 re f Q", &[]);
        // Turned a quarter, user (10, 20) is shown at x 20, y 10.
        let moved = saved(&doc, json!({"point":[40,25],"action":"transform","rect":[120,110,160,140]})).unwrap();
        assert_eq!(items(&moved).items[0].bounds, [110., 120., 140., 160.]);
        for command in [json!({"point":[40,25],"action":"align","anchor":[40,25],"edge":"left"}),
            json!({"point":[40,25],"action":"transform","flip_h":true})] {
            assert!(saved(&doc, command).is_err());
        }
    }
    #[test]
    fn aspect_fit_centres_portrait() {
        assert_eq!(
            fit([0., 0., 1., 2.], [10., 10., 30., 30.], false),
            [15., 10., 25., 30.]
        );
    }
}
