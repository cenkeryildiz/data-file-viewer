//! Room for longer text: when a paragraph needs more rows than the empty space after it gives, everything
//! below it in the same column moves down by the added height, up to the footer. Text, bars and shapes,
//! pictures, links, notes and the places bookmarks and links point at go together; one undo step.
//!
//! Nothing is rewritten: text gets a `0 dy Td` before its first run (the text position at that point is the
//! start of a row, so nothing already shown is disturbed) and every other drawn object is wrapped in
//! `q 1 0 0 1 dx dy cm ... Q`. Whatever cannot be moved whole, or whose owner is unclear, is refused by name.
use crate::fallback::refused;
use crate::flow::{Fit, FlowMutation, SMALLER};
use crate::reflow::Rewrite;
use crate::transaction::{Mutation, Staged};
use crate::verify::failure;
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op, num, serialize_ops};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Mutex;

mod carry;
mod fresh;
mod chain;
mod next;
pub(crate) mod object;
mod pictures;
mod table;
pub(crate) mod tagging;
pub(crate) mod translate;
pub(crate) use table::{cell_anchor, cell_span};

type M = [f64; 6];
const I: M = [1., 0., 0., 1., 0., 0.];

fn mul(a: M, b: M) -> M {
    Matrix(a).then(&Matrix(b)).0
}
/// The column the edited paragraph stands in, and where its old rows end.
#[derive(Clone, Debug)]
pub struct Band {
    pub x: [f64; 2],
    pub top: f64,
    pub bottom: f64,
    /// Type size of the paragraph.
    pub size: f64,
}
/// What a shift touched.
pub struct Shifted {
    pub objects: BTreeSet<u32>,
    pub moved: usize,
    /// The area the moved things leave and fill, in page space.
    pub area: [f64; 4],
    layout: Layout,
    annotations: Vec<(usize, Dict)>,
    graphics: Vec<(Kind, [f64; 4])>,
    /// Table growth only: cells whose text stays although it is below the row's rule, and the tag bounds changed.
    kept: Vec<[f64; 4]>,
    tags: Option<Vec<(pdfcraft_cos::ObjRef, Dict)>>,
}

// The block writer reports how tall its paragraph would grow, without writing anything.
thread_local! {
    static PROBE: RefCell<Option<Option<(Band, f64)>>> = const { RefCell::new(None) };
}
/// Called by the block writer once it knows the region the paragraph would take; stops it when a probe is armed.
pub(crate) fn probe(frame: [f64; 4], region: [f64; 4], size: f64) -> Option<ErrorBody> {
    PROBE.with(|p| {
        let mut p = p.borrow_mut();
        let armed = p.as_mut()?;
        let added = frame[1] - region[1];
        *armed = (added > 0.5).then(|| {
            let band = Band { x: [frame[0].min(region[0]), frame[2].max(region[2])], top: frame[3], bottom: frame[1], size };
            (band, added)
        });
        Some(refused("paragraph_measured", "Measured only; nothing was written."))
    })
}

fn named(reason: &'static str, message: &str, what: &str, at: [f64; 4]) -> ErrorBody {
    refused(reason, message).detail("object", json!(what)).detail("at", json!(at))
}
fn bad() -> ErrorBody {
    refused("below_unsupported", "The page is drawn in a way that cannot be moved down; nothing was changed.")
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Text,
    /// Text that is tilted or whose place or width could not be read.
    Tilted,
    Unread,
    Shape,
    Picture,
    Form,
    Shading,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Tilted => "rotated text",
            Self::Unread => "text that cannot be measured",
            Self::Shape => "graphics",
            Self::Picture => "picture",
            Self::Form => "form",
            Self::Shading => "shading",
        }
    }
}
/// A drawn thing: its ink box in page space and the operators that draw it.
struct Item {
    kind: Kind,
    bbox: [f64; 4],
    /// Text: the run (positioning group) it belongs to. Others: (first, last) operator and the matrix there.
    seg: Option<usize>,
    wrap: Option<(usize, usize, M)>,
    /// Intersection of the plain rectangle clips in force, and whether a shaped clip is in force.
    clip: Option<[f64; 4]>,
    shaped: bool,
    /// Every clip in force, as a place in `Scanned::clips`.
    clips: Vec<usize>,
    furniture: bool,
    pattern: bool,
    /// Text size on the page; empty runs do not vote.
    size: f64,
    neutral: bool,
    /// Only spaces: nothing to see, such as the one Word sets after a picture standing in a line.
    blank: bool,
    background: bool,
    /// A single upright filled rectangle, a picture or a shading: something that can stand behind text.
    plain: bool,
    /// Its size as a part of the original one, when an earlier edit made it smaller (`pictures`).
    part: f64,
}
/// Shows that follow one positioning of the text matrix.
struct Seg {
    first: usize,
    /// Text space to page space, linear part, where the first show starts.
    lin: [f64; 4],
    /// The text matrix was set absolutely (or started) since the run before.
    reset: bool,
}
/// A clip: whether it is one plain rectangle, its box, and the `q ... Q` group it was set in with the matrix there.
#[derive(Clone)]
struct Clip {
    plain: bool,
    bbox: [f64; 4],
    group: Option<(usize, M)>,
}
struct Scanned {
    clips: Vec<Clip>,
    pieces: pdfcraft_content::Pieces,
    items: Vec<Item>,
    segs: Vec<Seg>,
    crop: [f64; 4],
}

fn hull(b: &mut [f64; 4], x: f64, y: f64) {
    *b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
}
const EMPTY: [f64; 4] = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];

fn xobject(document: &Document, page: &Page, name: &[u8]) -> Option<Dict> {
    let resources = page.dict.get(b"Resources").and_then(|r| document.dict(r))?;
    let set = document.dict(resources.get(b"XObject")?)?;
    let object = document.resolve(set.get(name)?);
    match &*object {
        Object::Stream(s) => Some(s.dict.clone()),
        _ => None,
    }
}
fn rect_of(document: &Document, o: Option<&Object>) -> Option<[f64; 4]> {
    let Object::Array(a) = &*document.resolve(o?) else { return None };
    let v = a.iter().filter_map(|n| document.resolve(n).as_f64()).collect::<Vec<_>>();
    let &[a, b, c, d] = v.as_slice() else { return None };
    Some([a.min(c), b.min(d), a.max(c), b.max(d)])
}

fn scan(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<Scanned, ErrorBody> {
    let (pieces, ops, shows, _, _) = crate::sim_style::scan(document, page, control).map_err(|_| bad())?;
    let crop = page.crop(document);
    let (mut items, mut segs) = (Vec::<Item>::new(), Vec::<Seg>::new());
    #[derive(Clone)]
    struct G {
        ctm: M,
        width: f64,
        pattern: [bool; 2],
    }
    let mut g = G { ctm: I, width: 1., pattern: [false; 2] };
    let mut stack: Vec<(G, usize, usize)> = vec![];
    let mut clips: Vec<(bool, [f64; 4], usize)> = vec![];
    let mut all_clips: Vec<Clip> = vec![];
    let (mut tlm, mut lead, mut positioned, mut reset) = (I, 0., true, true);
    let mut path: Option<(usize, [f64; 4], usize, usize)> = None; // first op, hull, subpaths, rectangles
    let mut pending_clip = false;
    let mut next_show = 0;
    let mut marked: Vec<bool> = vec![];
    let mut parts: Vec<f64> = vec![];
    let page_area = (crop[2] - crop[0]) * (crop[3] - crop[1]);
    let add = |items: &mut Vec<Item>, kind, bbox: [f64; 4], clips: &[(bool, [f64; 4], usize)], marked: &[bool], pattern, wrap, seg, size| {
        let clip = clips.iter().map(|c| c.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]);
        let background = kind != Kind::Text
            && (bbox[2] - bbox[0]) * (bbox[3] - bbox[1]) >= 0.9 * page_area
            && bbox[2] - bbox[0] >= 0.9 * (crop[2] - crop[0]);
        items.push(Item {
            kind,
            bbox,
            seg,
            wrap,
            clip,
            shaped: clips.iter().any(|c| !c.0),
            clips: clips.iter().map(|c| c.2).collect(),
            furniture: marked.iter().any(|m| *m),
            pattern,
            size,
            neutral: false,
            blank: false,
            background,
            plain: false,
            part: 1.,
        });
    };
    for (i, op) in ops.iter().enumerate() {
        if let Some(control) = control {
            control.check()?;
        }
        let n = |k: usize| op.num(k).filter(|v| v.is_finite()).ok_or_else(bad);
        match op.op.as_slice() {
            b"q" => stack.push((g.clone(), clips.len(), i)),
            b"Q" => {
                if let Some((saved, len, _)) = stack.pop() {
                    g = saved;
                    clips.truncate(len);
                }
            }
            b"cm" => g.ctm = mul(op.nums::<6>().ok_or_else(bad)?, g.ctm),
            b"w" => g.width = n(0)?,
            b"BMC" => {
                marked.push(false);
                parts.push(parts.last().copied().unwrap_or(1.));
            }
            b"BDC" => {
                let dict = match op.operands.get(1) {
                    Some(Object::Dict(d)) => Some(d.clone()),
                    Some(Object::Name(name)) => page
                        .dict
                        .get(b"Resources")
                        .and_then(|r| document.dict(r))
                        .and_then(|r| document.dict(r.get(b"Properties")?))
                        .and_then(|p| document.dict(p.get(name)?)),
                    _ => None,
                };
                let footer = op.name(0) == Some(b"Artifact") && dict.is_some_and(|d| d.name(b"Type") == Some(b"Pagination"));
                marked.push(footer);
                parts.push(pictures::part(op).unwrap_or(parts.last().copied().unwrap_or(1.)));
            }
            b"EMC" => {
                marked.pop();
                parts.pop();
            }
            b"g" | b"rg" | b"k" => g.pattern[0] = false,
            b"G" | b"RG" | b"K" => g.pattern[1] = false,
            b"cs" => g.pattern[0] = op.name(0) == Some(b"Pattern"),
            b"CS" => g.pattern[1] = op.name(0) == Some(b"Pattern"),
            b"sc" | b"scn" => g.pattern[0] = matches!(op.operands.last(), Some(Object::Name(_))),
            b"SC" | b"SCN" => g.pattern[1] = matches!(op.operands.last(), Some(Object::Name(_))),
            b"BT" => (tlm, positioned, reset) = (I, true, true),
            b"Tm" => {
                tlm = op.nums::<6>().ok_or_else(bad)?;
                (positioned, reset) = (true, true);
            }
            b"Td" | b"TD" => {
                let [x, y] = op.nums::<2>().ok_or_else(bad)?;
                if op.is("TD") {
                    lead = -y;
                }
                tlm = mul([1., 0., 0., 1., x, y], tlm);
                positioned = true;
            }
            b"TL" => lead = n(0)?,
            b"T*" => {
                tlm = mul([1., 0., 0., 1., 0., -lead], tlm);
                positioned = true;
            }
            b"'" | b"\"" => return Err(bad()),
            b"Tj" | b"TJ" => {
                let show = shows.get(next_show).filter(|s| s.index == i).ok_or_else(bad)?;
                next_show += 1;
                if positioned || segs.is_empty() {
                    let l = mul(tlm, g.ctm);
                    segs.push(Seg { first: i, lin: [l[0], l[1], l[2], l[3]], reset });
                    (positioned, reset) = (false, false);
                }
                let seg = Some(segs.len() - 1);
                let (kind, bbox, size, neutral) = match (&show.at, &show.parts, &show.font) {
                    (Some(at), Some(parts), Some((_, fs))) => {
                        let upright = at[1].abs() < 1e-6 && at[2].abs() < 1e-6 && at[0] > 0. && at[3] > 0.;
                        let size = fs * at[2].hypot(at[3]);
                        let advance = parts.total_advance();
                        let w = advance * at[0].hypot(at[1]);
                        let b = if upright {
                            [at[4], at[5] - 0.2 * size, at[4] + w.max(0.), at[5] + 0.7 * size]
                        } else {
                            [(0., -0.2), (0., 0.7), (advance, -0.2), (advance, 0.7)].iter().fold(EMPTY, |mut b, (x, y)| {
                                let (x, y) = Matrix(*at).apply(*x, y * fs);
                                hull(&mut b, x, y);
                                b
                            })
                        };
                        (if upright { Kind::Text } else { Kind::Tilted }, b, size, w.abs() < 0.01 || !parts.draws())
                    }
                    // Its width is unknown, so it stands where its run begins; what it covers shows in the read-back.
                    _ => {
                        let l = mul(tlm, g.ctm);
                        (if l[1].abs() < 1e-6 && l[2].abs() < 1e-6 { Kind::Unread } else { Kind::Tilted }, [l[4], l[5], l[4], l[5]], 0., false)
                    }
                };
                add(&mut items, kind, bbox, &clips, &marked, false, None, seg, size);
                let item = items.last_mut().ok_or_else(bad)?;
                item.neutral = neutral;
                item.blank = show.parts.as_ref().is_some_and(crate::partial::Parts::spaces);
            }
            b"m" | b"l" | b"c" | b"v" | b"y" | b"re" | b"h" => {
                let entry = path.get_or_insert((i, EMPTY, 0, 0));
                let mut put = |x: f64, y: f64| {
                    let (px, py) = Matrix(g.ctm).apply(x, y);
                    hull(&mut entry.1, px, py);
                };
                let v = op.operands.iter().filter_map(Object::as_f64).collect::<Vec<_>>();
                match (op.op.as_slice(), v.as_slice()) {
                    (b"re", &[x, y, w, h]) => {
                        for (a, b) in [(x, y), (x + w, y), (x, y + h), (x + w, y + h)] {
                            put(a, b);
                        }
                        entry.2 += 1;
                        entry.3 += 1;
                    }
                    (b"m", _) => {
                        entry.2 += 1;
                        v.chunks_exact(2).for_each(|p| put(p[0], p[1]));
                    }
                    (b"h", _) => {}
                    _ => v.chunks_exact(2).for_each(|p| put(p[0], p[1])),
                }
            }
            b"W" | b"W*" => pending_clip = true,
            b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                if let Some((first, mut bbox, subpaths, rects)) = path.take() {
                    let stroke = matches!(op.op.as_slice(), b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*");
                    let fill = !matches!(op.op.as_slice(), b"S" | b"s" | b"n");
                    if pending_clip {
                        let plain = subpaths == rects && rects == 1;
                        clips.push((plain, bbox, all_clips.len()));
                        all_clips.push(Clip { plain, bbox, group: stack.last().map(|s| (s.2, s.0.ctm)) });
                    } else if op.op != b"n" && bbox[0] <= bbox[2] {
                        if stroke {
                            let scale = (g.ctm[0] * g.ctm[3] - g.ctm[1] * g.ctm[2]).abs().sqrt();
                            let r = g.width * scale / 2.;
                            bbox = [bbox[0] - r, bbox[1] - r, bbox[2] + r, bbox[3] + r];
                        }
                        let pattern = (fill && g.pattern[0]) || (stroke && g.pattern[1]);
                        add(&mut items, Kind::Shape, bbox, &clips, &marked, pattern, Some((first, i, g.ctm)), None, 0.);
                        items.last_mut().ok_or_else(bad)?.plain = fill && !stroke && subpaths == 1 && rects == 1 && upright(&g.ctm);
                    }
                }
                pending_clip = false;
            }
            b"Do" | b"sh" | b"BI" => {
                let mut area = Matrix(g.ctm).bbox([0., 0., 1., 1.]);
                let mut kind = Kind::Picture;
                if op.is("sh") {
                    kind = Kind::Shading;
                    area = clips.iter().map(|c| c.1).reduce(|a, b| [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]).unwrap_or(crop);
                } else if op.is("Do") {
                    let dict = op.name(0).and_then(|name| xobject(document, page, name)).ok_or_else(bad)?;
                    if dict.name(b"Subtype") == Some(b"Form") {
                        kind = Kind::Form;
                        let own = op_matrix(&dict, document);
                        let b = rect_of(document, dict.get(b"BBox")).ok_or_else(bad)?;
                        area = Matrix(mul(own, g.ctm)).bbox(b);
                    }
                }
                add(&mut items, kind, area, &clips, &marked, false, Some((i, i, g.ctm)), None, 0.);
                let item = items.last_mut().ok_or_else(bad)?;
                item.plain = matches!(kind, Kind::Picture | Kind::Shading) && !op.is("BI") && upright(&g.ctm);
                item.part = parts.last().copied().unwrap_or(1.);
            }
            _ => {}
        }
    }
    Ok(Scanned { clips: all_clips, pieces, items, segs, crop })
}
/// What stands behind (or over) the rows of a paragraph: boxes, pictures and shadings that cover the whole area the
/// old and new rows use, and are not changed by the edit.
pub(crate) struct Backdrop {
    /// Operator ranges (first, last) of those that cover the area; they are the background, not obstacles.
    pub covers: Vec<(usize, usize)>,
    /// The first operator of the group drawn over the paragraph's text, when a cover is painted after it: the new rows
    /// go in front of it, so they stay under it as the old rows were. `None`: they are drawn last, over every cover.
    pub before: Option<usize>,
    /// A box or picture that reaches into the area without covering it, as far as it reaches.
    pub edge: Option<[f64; 4]>,
    /// A cover is painted among the paragraph's own operators or inside the group that holds them.
    pub tangled: bool,
}
/// Sort what the page draws in `area` (page space) into backgrounds and the rest. `own` is the first and last operator
/// of the paragraph's own text and bars; `size` its type size.
pub(crate) fn backdrop(document: &Document, page: &Page, ops: &[Op], own: (usize, usize), area: [f64; 4], size: f64) -> Option<Backdrop> {
    let s = scan(document, page, None).ok()?;
    let mut found = Backdrop { covers: vec![], before: None, edge: None, tangled: false };
    for item in s.items.iter().filter(|i| i.plain && !i.shaped) {
        let Some((first, last, _)) = item.wrap else { continue };
        let seen = item.clip.map_or(item.bbox, |c| [item.bbox[0].max(c[0]), item.bbox[1].max(c[1]), item.bbox[2].min(c[2]), item.bbox[3].min(c[3])]);
        if !(seen[0] < area[2] && seen[2] > area[0] && seen[1] < area[3] && seen[3] > area[1]) {
            continue;
        }
        const SLACK: f64 = 0.5;
        if seen[0] <= area[0] + SLACK && seen[1] <= area[1] + SLACK && seen[2] >= area[2] - SLACK && seen[3] >= area[3] - SLACK {
            found.covers.push((first, last));
            if first > own.1 {
                // Outermost group it stands in, which must come after the paragraph's last operator.
                let (mut depth, mut start) = (0usize, 0usize);
                for (n, op) in ops.iter().enumerate().take(first + 1) {
                    match op.op.as_slice() {
                        b"q" => {
                            if depth == 0 {
                                start = n;
                            }
                            depth += 1;
                        }
                        b"Q" => depth = depth.saturating_sub(1),
                        _ if depth == 0 => start = n,
                        _ => {}
                    }
                }
                // Marked content that opens before the group is entered whole, so it stays matched.
                while start > 0 && matches!(ops[start - 1].op.as_slice(), b"BDC" | b"BMC") {
                    start -= 1;
                }
                if start > own.1 {
                    found.before = Some(found.before.map_or(start, |b| b.min(start)));
                } else {
                    found.tangled = true;
                }
            } else if last > own.0 {
                found.tangled = true;
            }
        } else if seen[2] - seen[0] >= 0.5 * size && seen[3] - seen[1] >= 0.5 * size {
            let cut = [seen[0].max(area[0]), seen[1].max(area[1]), seen[2].min(area[2]), seen[3].min(area[3])];
            found.edge = Some(found.edge.map_or(cut, |e| [e[0].min(cut[0]), e[1].min(cut[1]), e[2].max(cut[2]), e[3].max(cut[3])]));
        }
    }
    Some(found)
}
fn upright(m: &M) -> bool {
    m[1].abs() < 1e-6 && m[2].abs() < 1e-6
}
fn op_matrix(form: &Dict, document: &Document) -> M {
    match form.get(b"Matrix").map(|m| document.resolve(m)).as_deref() {
        Some(Object::Array(a)) if a.len() == 6 => {
            let v = a.iter().filter_map(|n| document.resolve(n).as_f64()).collect::<Vec<_>>();
            <[f64; 6]>::try_from(v).unwrap_or(I)
        }
        _ => I,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Class {
    Above,
    Other,
    Footer,
    Move,
    Grow,
    Straddle(&'static str),
}
#[derive(Clone)]
struct Layout {
    column: [f64; 2],
    zone: f64,
    /// The space text must keep above the zone: a footer is told from the body by it, so text moved closer
    /// could never be moved again, not even back up.
    clear: f64,
    /// From this height down something wider than the column stands below the paragraph, and all of this width moves.
    wide: Option<(f64, [f64; 2])>,
}
impl Layout {
    /// The column at the height of `bbox`.
    fn across(&self, bbox: &[f64; 4]) -> [f64; 2] {
        self.wide.filter(|w| bbox[3] <= w.0 + 0.5).map_or(self.column, |w| w.1)
    }
    /// The lowest baseline a row may take.
    fn floor(&self, size: f64) -> f64 {
        self.zone + (self.clear + 0.25 * size).max(1.25 * size)
    }
}
/// The column from the text that stands below the paragraph's top, and the top of the footer zone or, on a page
/// without one, of the bottom margin. `floor` is
/// the bottom of a form drawing, which stands in for the footer.
fn layout(s: &Scanned, band: &Band, skip: &[usize], floor: Option<f64>) -> Result<Layout, ErrorBody> {
    let seen = s.items.iter().filter(|i| !i.background && !i.neutral);
    // The footer: the lowest cluster of ink, set apart from the page above it.
    let mut by_bottom = seen.clone().map(|i| i.bbox).collect::<Vec<_>>();
    by_bottom.sort_by(|a, b| a[1].total_cmp(&b[1]));
    let mut zone: Option<f64> = None;
    if let Some(first) = by_bottom.first() {
        let mut top = first[3];
        // Extend the cluster over everything within reach of it.
        let mut rest = by_bottom.iter().skip(1);
        let mut apart = None;
        for b in rest.by_ref() {
            if b[1] > top + 0.8 * band.size {
                apart = Some(b);
                break;
            }
            top = top.max(b[3]);
        }
        let height = s.crop[3] - s.crop[1];
        if top <= s.crop[1] + 0.3 * height && apart.is_none_or(|b| b[1] - top >= 1.5 * band.size) {
            zone = Some(top);
        }
    }
    // No footer to stop at (the text ends high, or runs to the bottom): keep the margin the page's text shows at
    // its top or sides, and never go below what is already drawn.
    let mut zone = zone.unwrap_or_else(|| {
        let hull = |i: &mut dyn Iterator<Item = [f64; 4]>| i.fold(EMPTY, |a, r| [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])]);
        let text = hull(&mut seen.clone().filter(|i| i.kind == Kind::Text && i.bbox[2] > i.bbox[0]).map(|i| i.bbox));
        let margin = (s.crop[3] - text[3]).max((text[0] - s.crop[0]).min(s.crop[2] - text[2])).max(0.);
        (s.crop[1] + margin).min(hull(&mut seen.clone().map(|i| i.bbox))[1])
    });
    let footer = zone;
    // Marked page furniture below the paragraph, and the rule over footnotes (smaller text just under a thin rule).
    for i in seen.clone().filter(|i| i.furniture && i.bbox[3] < band.bottom) {
        zone = zone.max(i.bbox[3]);
    }
    let overlaps = |b: &[f64; 4], x: [f64; 2]| b[0] < x[1] && b[2] > x[0];
    // A table's own rules are no footnote rule.
    let rule = s
        .items
        .iter()
        .enumerate()
        .filter(|(n, i)| !i.background && !i.neutral && skip.binary_search(n).is_err())
        .map(|(_, i)| i)
        .filter(|i| i.kind == Kind::Shape && i.bbox[3] - i.bbox[1] <= 2. && i.bbox[2] - i.bbox[0] >= 10. && i.bbox[3] < band.bottom && overlaps(&i.bbox, band.x))
        .map(|i| i.bbox)
        .min_by(|a, b| a[3].total_cmp(&b[3]));
    if let Some(rule) = rule
        && seen.clone().any(|i| i.kind == Kind::Text && i.size < 0.95 * band.size && i.bbox[3] < rule[1] && i.bbox[3] > rule[1] - 2. * band.size && overlaps(&i.bbox, band.x))
        // Under a footnote rule all is footnote; a fraction's bar has the page's text below it.
        && !seen.clone().any(|i| i.kind == Kind::Text && !i.neutral && i.size >= 0.95 * band.size && i.bbox[3] < rule[1] - 2. * band.size && i.bbox[1] > footer && overlaps(&i.bbox, band.x))
    {
        zone = zone.max(rule[3]);
    }
    let clear = if floor.is_none() && zone == footer { 1.5 * band.size } else { 0. };
    let zone = floor.unwrap_or(zone);
    // Text rows below the paragraph's top, merged where the gap between them is no wider than a word space.
    let gap = (0.9 * band.size).max(8.);
    let mut spans = seen
        .filter(|i| i.kind == Kind::Text && i.bbox[2] > i.bbox[0] && i.bbox[3] > zone && i.bbox[1] < band.top)
        .map(|i| [i.bbox[0], i.bbox[2]])
        .collect::<Vec<_>>();
    spans.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let mut merged: Vec<[f64; 2]> = vec![];
    for s in spans {
        match merged.last_mut() {
            Some(last) if s[0] <= last[1] + gap => last[1] = last[1].max(s[1]),
            _ => merged.push(s),
        }
    }
    let mut column = band.x;
    for m in merged.iter().filter(|m| m[0] < band.x[1] && m[1] > band.x[0]) {
        column = [column[0].min(m[0]), column[1].max(m[1])];
    }
    let mut l = Layout { column, zone, clear, wide: None };
    if skip.is_empty() {
        l.wide = widened(s, &l, band);
    }
    Ok(l)
}

/// Where what stands below the paragraph gets wider than its column (a rule, a table, a picture), and how wide. What
/// stands beside the column above that height stays; `None` also when something there would be cut in two.
fn widened(s: &Scanned, l: &Layout, band: &Band) -> Option<(f64, [f64; 2])> {
    let tol = (0.25 * band.size).max(1.);
    let below = s.items.iter().filter(|i| !i.background && !i.neutral && !i.furniture && i.bbox[1] >= l.zone && i.bbox[3] > l.zone + 0.5).map(|i| i.bbox).collect::<Vec<_>>();
    let (mut x, mut top) = (l.column, f64::MIN);
    loop {
        let old = (x, top);
        for b in &below {
            // Under the wide part everything it reaches belongs to it; above, only what is wider than the column.
            let reached = b[2] > x[0] && b[0] < x[1];
            let sticks_out = b[0] < x[0] - tol || b[2] > x[1] + tol;
            let wide = b[3] <= band.bottom + 0.5 && b[2] > l.column[0] && b[0] < l.column[1] && (b[0] < l.column[0] - tol || b[2] > l.column[1] + tol);
            let cut = b[3] > top + 0.5 && b[1] < top - 0.5 && reached;
            if wide || b[3] <= top + 0.5 && reached && sticks_out || cut {
                x = [x[0].min(b[0]), x[1].max(b[2])];
                top = top.max(b[3]);
            }
        }
        if top > band.bottom + 0.5 {
            return None;
        }
        if (x, top) == old {
            break;
        }
    }
    (top > f64::MIN).then_some((top, x))
}

fn classify(bbox: [f64; 4], l: &Layout, band: &Band, what: &'static str) -> Class {
    let tol = (0.25 * band.size).max(1.);
    let column = l.across(&bbox);
    let overlap = bbox[2].min(column[1]) - bbox[0].max(column[0]);
    if overlap <= 0.01 && (bbox[2] > bbox[0] || bbox[2] < column[0] - tol || bbox[0] > column[1] + tol) {
        return Class::Other;
    }
    if bbox[3] <= l.zone + 0.5 {
        return Class::Footer;
    }
    if bbox[1] >= band.bottom - 0.5 {
        return Class::Above;
    }
    if bbox[1] < l.zone {
        return Class::Straddle("its box reaches into the footer");
    }
    if bbox[3] > band.bottom + 0.5 {
        return Class::Straddle(if what.is_empty() { "it crosses the end of the paragraph" } else { what });
    }
    if bbox[0] < column[0] - tol || bbox[2] > column[1] + tol {
        return Class::Straddle("it reaches across the column");
    }
    Class::Move
}

fn reach(clip: Option<[f64; 4]>, bbox: [f64; 4], height: f64) -> bool {
    clip.is_none_or(|c| {
        let moved = [bbox[0], bbox[1] - height, bbox[2], bbox[3] - height];
        c[0] <= moved[0] && c[2] >= moved[2] && c[1] <= moved[1] && c[3] >= bbox[3].max(moved[3])
    })
}

/// A plain, isolated rectangle holding only the paragraph can grow at its bottom.
fn box_to_grow(items: &[Item], index: usize, ops: &[Op], band: &Band, column: [f64; 2]) -> bool {
    let item = &items[index];
    let Some((first, last, ctm)) = item.wrap else { return false };
    if item.kind != Kind::Shape || item.background || item.pattern || item.shaped || item.clip.is_some()
        || last != first + 1 || !ops[first].is("re") || !matches!(ops[last].op.as_slice(), b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*")
        || ctm[0] <= 0. || ctm[3] <= 0. || ctm[1].abs() > 1e-9 || ctm[2].abs() > 1e-9
    { return false; }
    let b = item.bbox;
    let tolerance = 0.25 * band.size;
    if b[0] > band.x[0] || b[2] < band.x[1] || b[1] > band.bottom || b[3] < band.top - tolerance
        || b[0] < column[0] - band.size * 2. || b[2] > column[1] + band.size * 2.
    { return false; }
    items.iter().enumerate().all(|(n, other)| {
        if n == index || other.background || other.neutral { return true; }
        let a = other.bbox;
        let touches = a[0] <= b[2] + 0.5 && a[2] >= b[0] - 0.5 && a[1] <= b[3] + 0.5 && a[3] >= b[1] - 0.5;
        if !touches { return true; }
        // A shared border, a cell neighbour, or any separate object inside the box is ambiguous.
        other.kind == Kind::Text && a[0] >= b[0] && a[2] <= b[2]
            && a[1] >= band.bottom - tolerance && a[3] <= band.top + tolerance
    })
}

/// The edits that take the part of an outline below `split` down by `height`: a box, rounded or not, a grid, or a side
/// rule. `None` unless every line crossing that height is upright, so that nothing but its length changes.
fn lowered(ops: &[Op], (first, last, ctm): (usize, usize, M), split: f64, height: f64) -> Option<Vec<Insert>> {
    if ctm[1].abs() > 1e-9 || ctm[2].abs() > 1e-9 || ctm[0].abs() < 1e-9 || ctm[3].abs() < 1e-9 {
        return None;
    }
    let extra = height / ctm[3];
    let page = |x: f64, y: f64| [ctm[0] * x + ctm[4], ctm[3] * y + ctm[5]];
    let crosses = |a: [f64; 2], b: [f64; 2]| (a[1] < split) != (b[1] < split) && (a[0] - b[0]).abs() > 0.05;
    let (mut start, mut at, mut out) = ([0.; 2], [0.; 2], vec![]);
    // The highest point that goes down and the lowest that stays: they may not change places when a text gets shorter.
    let (mut goes, mut stays) = (f64::MIN, f64::MAX);
    let mut see = |y: f64| if y < split { goes = goes.max(y) } else { stays = stays.min(y) };
    for op in ops.get(first..=last)? {
        let mut v = (0..op.operands.len()).map(|n| op.num(n)).collect::<Option<Vec<f64>>>()?;
        match op.op.as_slice() {
            b"re" if v.len() == 4 => {
                let (mut y0, mut y1) = (v[1], v[1] + v[3]);
                for y in [&mut y0, &mut y1] {
                    let p = page(0., *y)[1];
                    see(p);
                    if p < split {
                        *y -= extra;
                    }
                }
                (v[1], v[3]) = (y0, y1 - y0);
                (start, at) = (page(v[0], v[1]), page(v[0], v[1]));
            }
            b"m" | b"l" | b"c" | b"v" | b"y" if !v.is_empty() && v.len() % 2 == 0 => {
                let points = v.chunks(2).map(|p| page(p[0], p[1])).collect::<Vec<_>>();
                let end = points[points.len() - 1];
                if op.is("m") {
                    start = end;
                } else if op.is("l") && crosses(at, end) || !op.is("l") && points.iter().any(|p| (p[1] < split) != (at[1] < split)) {
                    return None;
                }
                at = end;
                for (p, y) in points.iter().zip(v.iter_mut().skip(1).step_by(2)) {
                    see(p[1]);
                    if p[1] < split {
                        *y -= extra;
                    }
                }
            }
            b"h" if !crosses(at, start) => {
                at = start;
                continue;
            }
            b"S" | b"n" => continue,
            b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" if !crosses(at, start) => continue,
            _ => return None,
        }
        let name = std::str::from_utf8(&op.op).ok()?;
        out.push((op.span.clone(), 1, serialize_ops(&[Op::new(name, v.into_iter().map(num).collect())])));
    }
    (goes > f64::MIN && stays < f64::MAX && goes - height < stays).then_some(out)
}
/// The height at which the outlines around a paragraph are made longer.
fn middle(band: &Band) -> f64 {
    (band.top + band.bottom) / 2.
}
/// Boxes, pictures and side rules around the paragraph and what follows it: one with room left stays as the ground it
/// is, and an outline without room gets longer. Boxes inside one another do the same.
fn frames(s: &Scanned, ops: &[Op], band: &Band, height: f64, classes: &mut [Class]) {
    let tol = (0.25 * band.size).max(1.);
    let around = |n: &usize| {
        let (i, b) = (&s.items[*n], s.items[*n].bbox);
        let spans = b[0] <= band.x[0] + tol && b[2] >= band.x[1] - tol;
        let side = i.kind == Kind::Shape && b[2] - b[0] <= 2. && (b[0] >= band.x[1] - tol || b[2] <= band.x[0] + tol);
        i.seg.is_none() && (spans || side) && b[3] >= band.top - tol && b[1] < band.bottom
    };
    // A rule beside the column belongs to a box when one like it stands on the other side.
    let paired = |n: usize, all: &[usize]| {
        let b = s.items[n].bbox;
        b[0] < band.x[1] && b[2] > band.x[0] || all.iter().map(|m| s.items[*m].bbox).any(|o| {
            (b[2] <= band.x[0] + tol) == (o[0] >= band.x[1] - tol) && (b[1] - o[1]).abs() <= 3. && (b[3] - o[3]).abs() <= 3.
        })
    };
    let found = (0..s.items.len()).filter(|n| matches!(classes[*n], Class::Straddle(_) | Class::Other)).filter(around).collect::<Vec<_>>();
    let found = found.iter().copied().filter(|n| matches!(classes[*n], Class::Straddle(_)) || paired(*n, &found)).collect::<Vec<_>>();
    let mut below = vec![];
    for (i, _) in s.items.iter().zip(classes.iter()).filter(|(_, c)| **c == Class::Move) {
        below.push(i.bbox);
    }
    let full = |n: &usize| {
        let edge = s.items[*n].bbox[1];
        let low = below.iter().filter(|a| a[3] > edge + 0.5).fold(band.bottom, |low, a| low.min(a[1]));
        below.iter().any(|a| a[3] <= edge + 0.5) || edge > low - height - tol
    };
    let tight = found.iter().copied().filter(full).collect::<Vec<_>>();
    let near = |a: usize, b: usize| (s.items[a].bbox[1] - s.items[b].bbox[1]).abs() <= 3.;
    let mut grow = found.iter().copied().filter(|n| tight.iter().any(|t| near(*n, *t))).collect::<Vec<_>>();
    for n in found.iter().filter(|n| !grow.contains(n)) {
        classes[*n] = Class::Above;
    }
    // What stays above or moves below keeps its place to an outline that gets longer; anything else it touches does not.
    loop {
        let kept = grow.iter().copied().filter(|n| {
            let (item, b) = (&s.items[*n], s.items[*n].bbox);
            item.kind == Kind::Shape && !item.pattern && !item.shaped && reach(item.clip, b, height)
                && (matches!(classes[*n], Class::Straddle(_)) || paired(*n, &grow))
                && item.wrap.is_some_and(|w| lowered(ops, w, middle(band), height).is_some())
                && s.items.iter().zip(classes.iter()).enumerate().all(|(m, (o, c))| {
                    let a = o.bbox;
                    let touches = a[0] <= b[2] + 0.5 && a[2] >= b[0] - 0.5 && a[1] <= b[3] + 0.5 && a[3] >= b[1] - 0.5;
                    !touches || o.background || o.neutral || matches!(c, Class::Move | Class::Above) || grow.contains(&m)
                })
        }).collect::<Vec<_>>();
        if kept.len() == grow.len() {
            break;
        }
        grow = kept;
    }
    for n in grow {
        classes[n] = Class::Grow;
    }
}
/// The `q ... Q` groups to move whole because a clip set in them would cut off what moves: (first, last, matrix there).
/// `None` when a clip belongs to no group, or its group also holds something that stays.
fn clipped_groups(s: &Scanned, ops: &[Op], classes: &[Class], height: f64) -> Option<Vec<(usize, usize, M)>> {
    let mut found = std::collections::BTreeMap::<usize, M>::new();
    for (item, _) in s.items.iter().zip(classes).filter(|(_, c)| **c == Class::Move) {
        for clip in item.clips.iter().map(|n| &s.clips[*n]) {
            if !clip.plain || !reach(Some(clip.bbox), item.bbox, height) {
                let (first, ctm) = clip.group?;
                found.insert(first, ctm);
            }
        }
    }
    let mut out: Vec<(usize, usize, M)> = vec![];
    for (first, ctm) in found {
        if out.last().is_some_and(|g| first < g.1) {
            continue;
        }
        let (mut depth, mut last) = (0i64, None);
        for (n, op) in ops.iter().enumerate().skip(first) {
            match op.op.as_slice() {
                b"q" => depth += 1,
                b"Q" => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                last = Some(n);
                break;
            }
        }
        out.push((first, last?, ctm));
    }
    let whole = s.items.iter().zip(classes).all(|(i, c)| {
        let at = i.wrap.map(|w| w.0).or(i.seg.map(|n| s.segs[n].first)).unwrap_or(0);
        *c == Class::Move || i.neutral || !out.iter().any(|g| (g.0..=g.1).contains(&at))
    });
    whole.then_some(out)
}

/// Edits in joined byte positions. Order puts a closing `Q` before an opening `q`.
type Insert = (std::ops::Range<usize>, u8, Vec<u8>);

fn planned(
    s: &Scanned,
    l: &Layout,
    band: &Band,
    height: f64,
    document: &Document,
    page: &Page,
    cell: Option<&table::Cell>,
    drawing: Option<&Drawing>,
) -> Result<(Vec<Insert>, Vec<usize>, Vec<usize>), ErrorBody> {
    let shown = |b: [f64; 4]| crate::overlay::displayed_box(page, document, b).unwrap_or(b);
    let ops = s.pieces.parse().ops;
    let mut classes = Vec::with_capacity(s.items.len());
    for (index, i) in s.items.iter().enumerate() {
        classes.push(if cell.is_none() && box_to_grow(&s.items, index, &ops, band, l.column) {
            Class::Grow
        } else if i.background || i.neutral {
            Class::Above
        } else {
            let mut c = classify(i.bbox, l, band, "");
            // A subscript of the paragraph's last row dips under its box; its baseline does not, so it is not below.
            if i.kind == Kind::Text && matches!(c, Class::Straddle(_)) && i.bbox[1] + 0.2 * i.size >= band.bottom - 0.5 {
                c = Class::Above;
            }
            // The next row of a closely set text begins above the last one's lower edge.
            if i.kind == Kind::Text && cell.is_none() && matches!(c, Class::Straddle(_)) && i.bbox[1] > l.zone
                && i.bbox[3] <= band.bottom + 0.4 * i.size && i.bbox[1] + 0.2 * i.size < band.bottom - 0.3 * i.size
            {
                let lower = [i.bbox[0], i.bbox[1], i.bbox[2], band.bottom];
                // The lower row of a matrix or fraction beside the last line is no next row: no text on it stands under that line.
                let level = |o: &&Item| o.kind == Kind::Text && !o.neutral && (o.bbox[1] + 0.2 * o.size - i.bbox[1] - 0.2 * i.size).abs() < 0.1 * i.size;
                let under = s.items.iter().filter(level).any(|o| o.bbox[0] < band.x[1] && o.bbox[2] > band.x[0]);
                c = if under { classify(lower, l, band, "") } else { Class::Straddle("it stands beside the last line") };
            }
            // A table's rules, boxes and cells are placed by its own row; the footer stays where it is.
            if let Some(cell) = cell
                && c != Class::Footer
                && let Some(own) = cell.class(i, &ops)?
            {
                c = own;
            }
            // Tilted or unreadable text that is not wholly below cannot be placed.
            if matches!(i.kind, Kind::Tilted | Kind::Unread) && matches!(c, Class::Straddle(_)) {
                Class::Straddle(i.kind.name())
            } else {
                c
            }
        });
    }
    if cell.is_none() {
        frames(s, &ops, band, height, &mut classes);
    }
    // What a clip would cut off goes with its clip.
    let groups = if cell.is_none() && drawing.is_none() { clipped_groups(s, &ops, &classes, height) } else { None };
    let grouped = |at: usize| groups.iter().flatten().any(|g| (g.0..=g.1).contains(&at));
    // In a form drawing: nothing may leave what the form shows, and the page's annotations do not come along.
    if let Some(drawing) = drawing {
        for (i, _) in s.items.iter().zip(&classes).filter(|(_, c)| matches!(c, Class::Move | Class::Grow)) {
            let swept = [i.bbox[0], i.bbox[1] - height, i.bbox[2], i.bbox[3]];
            if swept[1] < l.zone - 0.01 {
                return Err(named("form_bounds", "What is below would leave the area the form shows; nothing was changed.", i.kind.name(), shown(swept)).detail("short", json!(l.zone - swept[1])));
            }
            if drawing.marks.iter().any(|m| m[0] < swept[2] && m[2] > swept[0] && m[1] < swept[3] && m[3] > swept[1]) {
                return Err(named(
                    "below_object_unclear",
                    "A link, comment or form field lies on content of this form that would move and cannot go with it; nothing was changed.",
                    "annotation",
                    shown(i.bbox),
                ));
            }
        }
    }
    for (i, c) in s.items.iter().zip(&classes) {
        if let Class::Straddle(why) = c {
            return Err(named(
                "below_object_unclear",
                &format!("Moving the text below would split an object ({why}); nothing was changed."),
                i.kind.name(),
                shown(i.bbox),
            ));
        }
        if *c == Class::Move && (i.pattern || groups.is_none() && (i.shaped || !reach(i.clip, i.bbox, height))) {
            return Err(named(
                "below_object_unclear",
                "An object below is clipped or painted with a pattern anchored to the page and would not move cleanly; nothing was changed.",
                i.kind.name(),
                shown(i.bbox),
            ));
        }
    }
    let moving = (0..s.items.len()).filter(|n| matches!(classes[*n], Class::Move | Class::Grow)).collect::<Vec<_>>();
    if let Some(low) = moving.iter().map(|n| s.items[*n].bbox[1]).min_by(f64::total_cmp)
        && drawing.is_none()
        && height > 0.
        && low - height < l.zone + band.size.max(l.clear)
    {
        return Err(named(
            "below_bottom_margin",
            "What is below would run into the footer; nothing was changed.",
            "bottom margin",
            shown([l.column[0], low - height, l.column[1], low]),
        )
        .detail("short", json!(l.zone + band.size.max(l.clear) - (low - height))));
    }
    // Text moves a run at a time: every run is wholly below or wholly not.
    let mut want = vec![false; s.segs.len()];
    let mut seen = vec![None::<bool>; s.segs.len()];
    for n in 0..s.items.len() {
        let item = &s.items[n];
        let Some(seg) = item.seg else { continue };
        if item.neutral {
            continue;
        }
        let m = classes[n] == Class::Move;
        match seen[seg] {
            Some(old) if old != m => {
                return Err(named(
                    "below_object_unclear",
                    "One line of text runs both below and beside the paragraph and cannot be split; nothing was changed.",
                    "text",
                    shown(item.bbox),
                ));
            }
            _ => seen[seg] = Some(m),
        }
        want[seg] = m;
    }
    // Text in a group that moves whole goes with it.
    for (n, seg) in s.segs.iter().enumerate() {
        want[n] &= !grouped(seg.first);
    }
    let mut inserts = text_shifts(&s.segs, &ops, &want, [0., -height])?;
    let mut wrap = |(first, last, ctm): (usize, usize, M)| -> Result<(), ErrorBody> {
        let [a, b, c, d, ..] = ctm;
        let det = a * d - b * c;
        if det.abs() < 1e-9 {
            return Err(bad());
        }
        let (u, v) = (c * height / det, -a * height / det);
        let start = ops.get(first).ok_or_else(bad)?.span.start;
        let end = ops.get(last).ok_or_else(bad)?.span.end;
        let open = serialize_ops(&[Op::new("q", vec![]), Op::new("cm", [1., 0., 0., 1., u, v].map(num).to_vec())]);
        inserts.push((start..start, 1, open));
        inserts.push((end..end, 0, b"\nQ\n".to_vec()));
        Ok(())
    };
    for group in groups.iter().flatten() {
        wrap(*group)?;
    }
    for n in moving.iter().filter(|n| classes[**n] == Class::Move) {
        if let Some(own) = s.items[*n].wrap.filter(|w| !grouped(w.0)) {
            wrap(own)?;
        }
    }
    for n in moving.iter().filter(|n| classes[**n] == Class::Grow) {
        let item = &s.items[*n];
        let Some((first, last, ctm)) = item.wrap else { continue };
        if let Some(edits) = cell.is_none().then(|| lowered(&ops, (first, last, ctm), middle(band), height)).flatten() {
            inserts.extend(edits);
        } else {
            let op = &ops[first];
            let extra = height / ctm[3];
            if op.is("re") {
                let [x, y, w, h] = op.nums::<4>().ok_or_else(bad)?;
                let (y, h) = if h >= 0. { (y - extra, h + extra) } else { (y, h - extra) };
                let bytes = serialize_ops(&[Op::new("re", [x, y, w, h].map(num).to_vec())]);
                inserts.push((op.span.clone(), 1, bytes));
            } else {
                // A rule of one segment (the side of a table): its lower end goes down.
                let end = ops.get(first + 1).filter(|o| o.is("l")).ok_or_else(bad)?;
                let (a, b) = (op.nums::<2>().ok_or_else(bad)?, end.nums::<2>().ok_or_else(bad)?);
                let (low, [x, y]) = if a[1] <= b[1] { (op, a) } else { (end, b) };
                let name = if low.is("m") { "m" } else { "l" };
                inserts.push((low.span.clone(), 1, serialize_ops(&[Op::new(name, vec![num(x), num(y - extra)])])));
            }
        }
    }
    inserts.sort_by_key(|i| (i.0.start, i.1));
    let growing = moving.iter().copied().filter(|n| classes[*n] == Class::Grow).collect();
    Ok((inserts, moving, growing))
}

/// A `Td` before each run whose place changes, so `want`ed runs move `by` (page space) and the others stay.
fn text_shifts(segs: &[Seg], ops: &[Op], want: &[bool], by: [f64; 2]) -> Result<Vec<Insert>, ErrorBody> {
    let mut inserts: Vec<Insert> = vec![];
    // The shift of the text position at each run, so a run that follows relative to the one before is corrected once.
    let mut cur = false;
    for (n, seg) in segs.iter().enumerate() {
        if seg.reset {
            cur = false;
        }
        if want[n] != cur {
            let [a, b, c, d] = seg.lin;
            let det = a * d - b * c;
            if det.abs() < 1e-9 {
                return Err(bad());
            }
            let sign = if want[n] { 1. } else { -1. };
            let [dx, dy] = [sign * by[0], sign * by[1]];
            let at = ops.get(seg.first).ok_or_else(bad)?.span.start;
            let td = serialize_ops(&[Op::new("Td", vec![num((d * dx - c * dy) / det), num((a * dy - b * dx) / det)])]);
            inserts.push((at..at, 1, td));
            cur = want[n];
        }
    }
    Ok(inserts)
}

fn put(document: &mut Document, page: &Page, streams: Vec<Vec<u8>>) -> Result<(), ErrorBody> {
    let contents = streams
        .iter()
        .map(|b| Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), b)))))
        .collect();
    document.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(contents))).map_err(|_| bad())
}

/// Moves what is drawn below the paragraph's old rows, its annotations and destinations, by `height` down.
#[cfg(test)]
pub fn shift(
    document: &mut Document,
    index: usize,
    band: &Band,
    height: f64,
    control: Option<&ExecutionControl>,
) -> Result<Shifted, ErrorBody> {
    shift_in(document, index, band, height, control, None, None, None)
}
/// `shift`, for the row of a table cell when `cell` is given: the band is the table's width down to the row's rule.
fn shift_in(
    document: &mut Document,
    index: usize,
    band: &Band,
    height: f64,
    control: Option<&ExecutionControl>,
    cell: Option<&table::Cell>,
    drawing: Option<&Drawing>,
    // The page as laid out before something was taken off it, where that is what counts.
    fixed: Option<&Layout>,
) -> Result<Shifted, ErrorBody> {
    let page = pdfcraft_model::pages(document).into_iter().nth(index).ok_or_else(bad)?;
    let mut s = scan(document, &page, control)?;
    let mut floor = None;
    if let Some(Drawing { area: a, shaped, .. }) = drawing {
        if *shaped {
            return Err(refused("below_object_unclear", "This form is clipped to a shape, so how far its content may move is unknown; nothing was changed."));
        }
        // A panel or border over (nearly) the whole drawing is its background, as one over the whole page is;
        // what moves stays within it.
        let mut low = a[1];
        for i in s.items.iter_mut().filter(|i| i.kind != Kind::Text) {
            let (w, h) = (i.bbox[2].min(a[2]) - i.bbox[0].max(a[0]), i.bbox[3].min(a[3]) - i.bbox[1].max(a[1]));
            if w >= 0.9 * (a[2] - a[0]) && h >= 0.9 * (a[3] - a[1]) {
                i.background = true;
                if i.bbox[1] < band.bottom {
                    low = low.max(i.bbox[1]);
                }
            }
        }
        floor = Some(low);
    }
    let mut l = match fixed {
        Some(l) => l.clone(),
        None => layout(&s, band, cell.map(table::Cell::members).unwrap_or_default(), floor)?,
    };
    if let Some(cell) = cell {
        l.column = cell.widen(l.column);
        l.wide = None;
    }
    let (inserts, moving, growing) = planned(&s, &l, band, height, document, &page, cell, drawing)?;
    let shown = |b: [f64; 4]| crate::overlay::displayed_box(&page, document, b).unwrap_or(b);
    let mut area = [l.column[0], band.bottom, l.column[1], band.bottom];
    for n in &moving {
        let b = s.items[*n].bbox;
        area = [area[0].min(b[0]), area[1].min(b[1] - height), area[2].max(b[2]), area[3].max(b[3]).max(b[3] - height)];
    }
    let graphics = s.items.iter().enumerate().filter(|(_, item)| !matches!(item.kind, Kind::Text | Kind::Tilted | Kind::Unread)).map(|(n, item)| {
        let mut b = item.bbox;
        if moving.binary_search(&n).is_ok() {
            b[1] -= height;
            if growing.binary_search(&n).is_err() { b[3] -= height; }
        }
        (item.kind, b)
    }).collect::<Vec<_>>();
    // Annotations: classed by where they stand, the same way.
    let tolerance = 0.4 * band.size;
    let mut objects = BTreeSet::from([page.obj.num]);
    let entries = if drawing.is_some() { vec![] } else { crate::annotations::entries(document, &page)? };
    let mut changed: Vec<(usize, Dict)> = vec![];
    for (n, entry) in entries.iter().enumerate() {
        let dict = crate::annotations::dict_for(document, entry)?;
        if dict.name(b"Subtype") == Some(b"Popup") {
            continue;
        }
        let Some(r) = rect_of(document, dict.get(b"Rect")) else {
            return Err(refused("below_object_unclear", "An annotation has no readable bounds."));
        };
        let column = l.across(&r);
        let overlap = r[2].min(column[1]) - r[0].max(column[0]);
        if overlap <= 0. || r[3] <= l.zone {
            continue;
        }
        match cell.and_then(|c| c.annotation(dict.name(b"Subtype") == Some(b"Link"), r)) {
            // A link over a whole cell gets taller with it.
            Some(true) => {
                if dict.contains(b"QuadPoints") {
                    return Err(named("below_object_unclear", "A link over a table cell cannot be stretched with it.", "annotation", shown(r)));
                }
                let mut moved = dict.clone();
                moved.set(b"Rect".to_vec(), Object::Array([r[0], r[1] - height, r[2], r[3]].map(num).to_vec()));
                changed.push((n, moved));
                area = [area[0].min(r[0]), area[1].min(r[1] - height), area[2].max(r[2]), area[3].max(r[3])];
                continue;
            }
            Some(false) => continue,
            None => {}
        }
        if r[1] >= band.bottom - tolerance {
            continue;
        }
        if r[3] > band.bottom + tolerance || r[0] < column[0] - tolerance || r[2] > column[1] + tolerance {
            return Err(named(
                "below_object_unclear",
                "An annotation here would be split by the move; nothing was changed.",
                "annotation",
                shown(r),
            ));
        }
        if r[1] - height < l.zone {
            return Err(named("below_bottom_margin", "An annotation would run into the footer; nothing was changed.", "annotation", shown(r)).detail("short", json!(l.zone - (r[1] - height))));
        }
        if !matches!(dict.name(b"Subtype"), Some(b"Link" | b"Text" | b"FreeText" | b"Highlight" | b"Underline" | b"StrikeOut" | b"Squiggly" | b"Square" | b"Circle" | b"Line" | b"Ink" | b"Polygon" | b"PolyLine" | b"Stamp" | b"Caret")) {
            return Err(named("below_object_unclear", "This annotation type cannot be moved safely.", "annotation", shown(r)));
        }
        if let Some(popup) = dict.reference(b"Popup") {
            for (at, entry) in entries.iter().enumerate() {
                if at != n && crate::annotations::dict_for(document, entry)?.reference(b"Popup") == Some(popup) {
                    return Err(named("below_object_unclear", "This popup belongs to more than one annotation.", "annotation popup", shown(r)));
                }
            }
            let (at, entry) = entries.iter().enumerate().find(|(_, e)| e.as_ref() == Some(popup))
                .ok_or_else(|| named("below_object_unclear", "The note popup has no clear page owner.", "annotation popup", shown(r)))?;
            let mut popup_dict = crate::annotations::dict_for(document, entry)?;
            if popup_dict.name(b"Subtype") != Some(b"Popup") || popup_dict.reference(b"Parent") != entries[n].as_ref() {
                return Err(named("below_object_unclear", "The note popup has no clear parent.", "annotation popup", shown(r)));
            }
            let rect = popup_dict.get(b"Rect").cloned().ok_or_else(bad)?;
            if rect_of(document, Some(&rect)).is_none() { return Err(bad()); }
            popup_dict.set(b"Rect".to_vec(), offset(document, &rect, [0., -height]));
            changed.push((at, popup_dict));
        }
        let mut moved = dict.clone();
        for key in [b"Rect".as_slice(), b"QuadPoints", b"Vertices", b"L", b"CL"] {
            if let Some(value) = moved.get(key).cloned() {
                moved.set(key.to_vec(), offset(document, &value, [0., -height]));
            }
        }
        if let Some(Object::Array(lists)) = moved.get(b"InkList").cloned() {
            let lists = lists.iter().map(|v| offset(document, v, [0., -height])).collect();
            moved.set(b"InkList".to_vec(), Object::Array(lists));
        }
        changed.push((n, moved));
        area = [area[0].min(r[0]), area[1].min(r[1] - height), area[2].max(r[2]), area[3].max(r[3])];
    }
    let kept = cell.map(table::Cell::kept).unwrap_or_default();
    let count = moving.len() + changed.len();
    if count == 0 {
        return Ok(Shifted { objects, moved: 0, area, layout: l.clone(), annotations: changed, graphics, kept, tags: None });
    }
    let refs = changed.iter().filter_map(|(n, _)| entries[*n].as_ref()).collect::<BTreeSet<_>>();
    for r in &refs {
        if entries.iter().filter(|e| e.as_ref() == Some(*r)).count() != 1 {
            return Err(refused("below_object_unclear", "An annotation is shared on the page."));
        }
    }
    if !refs.is_empty() {
        for other in pdfcraft_model::pages(document).iter().filter(|p| p.obj != page.obj) {
            for entry in crate::annotations::entries(document, other)? {
                if entry.as_ref().is_some_and(|r| refs.contains(&r))
                    || crate::annotations::dict_for(document, &entry)?.reference(b"Popup").is_some_and(|r| refs.contains(&r)) {
                    return Err(refused("below_object_unclear", "An annotation is shared with another page."));
                }
            }
        }
    }
    let edits = inserts.into_iter().map(|(range, _, bytes)| (range, bytes));
    let streams = s.pieces.splice(edits);
    if cell.is_some() {
        table::tags_kept(&s.pieces.parse().ops, &streams)?;
    }
    put(document, &page, streams)?;
    // shortcut: a table inside a form keeps its structure bounds as they were; rebind them on the real page when tagged form tables show up.
    let tags = cell.filter(|_| drawing.is_none()).map(|c| table::rebound(document, index, c, l.zone, height)).transpose()?;
    objects.extend(tags.iter().flatten().map(|t| t.0.num));
    // shortcut: a remembered paragraph in a cell spanning past the row is moved with the rest and then no longer matches, when re-editing such cells shows it.
    // shortcut: a bookmark or link target inside a form's moved content keeps its old place; map it on the real page when that matters.
    if drawing.is_none() {
        // The wide part first: what moves down into its height afterwards has moved already.
        let parts = match l.wide {
            Some((top, x)) => vec![(x, top.min(band.bottom), l.zone), (l.column, band.bottom, top.max(l.zone))],
            None => vec![(l.column, band.bottom, l.zone)],
        };
        for (x, upper, lower) in &parts {
            crate::flow::shift_memos(document, &page, *x, &Band { bottom: *upper, ..band.clone() }, *lower, height)?;
        }
        objects.extend(crate::flow::relink(document, &page, changed.clone(), vec![])?);
        for (x, upper, lower) in parts {
            // A destination stands at the top of what it points at.
            let upper = if upper < band.bottom { upper + band.size } else { upper };
            objects.extend(destinations(document, &page, page.obj, &|y| (y <= upper.min(band.bottom) - 0.5 && y > lower + if lower > l.zone { band.size } else { 0. }).then_some(y - height), Some(x), band.size)?);
        }
    }
    Ok(Shifted { objects, moved: count, area, layout: l.clone(), annotations: changed, graphics, kept, tags })
}

/// An array of coordinates with each (x, y) pair moved `by`; nested lists likewise.
fn offset(document: &Document, value: &Object, by: [f64; 2]) -> Object {
    match document.resolve(value).as_ref() {
        Object::Array(v) => {
            let mut at = 0;
            Object::Array(
                v.iter()
                    .map(|n| match document.resolve(n).as_ref() {
                        Object::Array(_) => offset(document, n, by),
                        o => match o.as_f64() {
                            Some(x) => {
                                at += 1;
                                num(x + by[(at + 1) % 2])
                            }
                            None => n.clone(),
                        },
                    })
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// Destinations that point into a moved part of this page go with it, to page `to`: `map` gives the new height of a
/// height that moves. Returns the objects changed.
fn destinations(document: &mut Document, page: &Page, to: pdfcraft_cos::ObjRef, map: &dyn Fn(f64) -> Option<f64>, column: Option<[f64; 2]>, tol: f64) -> Result<BTreeSet<u32>, ErrorBody> {
    let target = Object::Ref(page.obj);
    fn walk(o: &Object, target: &Object, f: &dyn Fn(&[Object]) -> Option<Vec<Object>>) -> Option<Object> {
        match o {
            Object::Array(v) => {
                if v.first() == Some(target)
                    && let Some(new) = f(v)
                {
                    return Some(Object::Array(new));
                }
                let mut any = false;
                let out = v
                    .iter()
                    .map(|e| match walk(e, target, f) {
                        Some(n) => {
                            any = true;
                            n
                        }
                        None => e.clone(),
                    })
                    .collect();
                any.then_some(Object::Array(out))
            }
            Object::Dict(d) => {
                let mut any = false;
                let mut out = d.clone();
                for (k, v) in d.iter() {
                    if let Some(n) = walk(v, target, f) {
                        out.set(k.clone(), n);
                        any = true;
                    }
                }
                any.then_some(Object::Dict(out))
            }
            _ => None,
        }
    }
    let fix = |v: &[Object]| -> Option<Vec<Object>> {
        let mut out = v.to_vec();
        let number = |i: usize| v.get(i).and_then(Object::as_f64);
        match v.get(1).and_then(Object::as_name)? {
            b"XYZ" => {
                let y = map(number(3)?)?;
                if number(2).zip(column).is_some_and(|(x, c)| x < c[0] - tol || x > c[1] + tol) {
                    return None;
                }
                out[3] = num(y);
            }
            b"FitH" | b"FitBH" => out[2] = num(map(number(2)?)?),
            b"FitR" => {
                let top = number(5)?;
                let y = map(top)?;
                out[5] = num(y);
                out[3] = num(number(3)? + y - top);
            }
            _ => return None,
        }
        out[0] = Object::Ref(to);
        Some(out)
    };
    let mut objects = BTreeSet::new();
    let found = document
        .scan_objects()
        .filter(|(_, o)| !matches!(o.as_ref(), Object::Stream(_)))
        .filter_map(|(r, o)| walk(&o, &target, &fix).map(|n| (r, n)))
        .collect::<Vec<_>>();
    for (r, new) in found {
        objects.insert(r.num);
        document.set(r, new);
    }
    Ok(objects)
}

/// The shift read back from the document it made: the same words, each moved by nothing or by `height` and only
/// inside the column; nothing outside the moved area drawn differently.
fn read_back(before: &Document, after: &Document, index: usize, band: &Band, height: f64, done: &Shifted) -> Result<(), ErrorBody> {
    let flaw = |m: &str| failure("below_readback", m);
    let (old, new) = (crate::text_edit::source_lines(before, index)?, crate::text_edit::source_lines(after, index)?);
    if old.len() != new.len() {
        return Err(flaw("Moving the text below changed how many lines the page has."));
    }
    for (a, b) in old.iter().zip(&new) {
        let dy = a.rect[1] - b.rect[1];
        let moved = (dy - height).abs() < 0.05;
        let same = a.text == b.text && (a.rect[0] - b.rect[0]).abs() < 0.05 && (a.rect[2] - b.rect[2]).abs() < 0.05;
        let base = a.baseline()[1];
        let (x, y) = ((a.rect[0] + a.rect[2]) / 2., (a.rect[1] + a.rect[3]) / 2.);
        let [c0, c1] = done.layout.across(&a.rect);
        let held = done.kept.iter().any(|c| x > c[0] && x < c[2] && y > c[1] && y < c[3]);
        let below = !held && a.rect[0] >= c0 - band.size && a.rect[2] <= c1 + band.size && base < band.bottom - 0.5 && base > done.layout.zone;
        // A run of spaces draws nothing: it may stay where it was.
        if !same || !(moved || dy.abs() < 0.05) || moved != below && !(a.text.trim().is_empty() && !moved) {
            return Err(flaw("Text moved that should not, or did not move with what is below."));
        }
    }
    let page = pdfcraft_model::pages(before).into_iter().nth(index).ok_or_else(bad)?;
    let after_page = pdfcraft_model::pages(after).into_iter().nth(index).ok_or_else(bad)?;
    crate::flow::links_kept((before, &page), (after, &after_page), done.annotations.clone(), vec![])?;
    if let Some(planned) = &done.tags {
        table::structure_kept(before, after, planned)?;
    }
    let graphics = scan(after, &after_page, None)?.items.into_iter().filter(|i| !matches!(i.kind, Kind::Text | Kind::Tilted | Kind::Unread)).collect::<Vec<_>>();
    if graphics.len() != done.graphics.len() || graphics.iter().zip(&done.graphics).any(|(a, (kind, bbox))| a.kind != *kind || a.bbox.iter().zip(bbox).any(|(x, y)| (x - y).abs() > 0.05)) {
        return Err(flaw("The bounds of a graphic changed differently from the planned move."));
    }
    let (x, y) = (done.area[0] - 4., done.area[1] - 1.);
    crate::text_edit::pixel_guard(
        before,
        after,
        index,
        crate::overlay::displayed_box(&page, before, [x, y.min(done.layout.zone - 1.), done.area[2] + 4., (band.bottom + 0.4 * band.size).max(done.area[3] + 1.)])?,
    )
}

fn saved(document: &Document) -> Result<Document, ErrorBody> {
    let bytes = pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default()).map_err(|_| bad())?;
    Document::open(std::sync::Arc::new(bytes)).map_err(|_| bad())
}

/// `document` with what is below `band` on page `index` moved down by `height`, saved and reopened, and the move
/// read back. Refuses when nothing moves.
#[allow(clippy::too_many_arguments)]
fn lowered_page(document: &Document, index: usize, band: &Band, height: f64, control: Option<&ExecutionControl>, cell: Option<&table::Cell>, drawing: Option<&Drawing>, fixed: Option<&Layout>) -> Result<(Document, Shifted), ErrorBody> {
    // The page is drawn from its saved bytes, so what was staged before this move must be in them.
    let staged = if document.is_modified() { Some(saved(document)?) } else { None };
    let document = staged.as_ref().unwrap_or(document);
    let mut shifted = document.clone();
    let done = shift_in(&mut shifted, index, band, height, control, cell, drawing, fixed)?;
    if done.moved == 0 {
        return Err(refused("below_nothing", "Nothing below the paragraph would move."));
    }
    let shifted = saved(&shifted)?;
    read_back(document, &shifted, index, band, height, &done)?;
    Ok((shifted, done))
}

/// Everything a paragraph edit that moved what is below it leaves for the check.
struct Moved {
    /// The page after the move and before the paragraph's own rewrite.
    shifted: Document,
    second: Box<Rewrite>,
    /// The second page, when the paragraph's last rows went on at its top.
    next: Option<next::Carried>,
}
/// What `Moving` needs to know of the real page when the page it works on is the view of one form drawing.
#[derive(Clone)]
pub(crate) struct Drawing {
    /// What the drawing shows, in view space: its boxes and the rectangles it is clipped to.
    pub area: [f64; 4],
    /// Also clipped to a shape that is no plain rectangle.
    pub shaped: bool,
    /// The page's annotations, in view space.
    pub marks: Vec<[f64; 4]>,
}

/// What the person allows an edit to do for room.
#[derive(Clone, Copy, Default)]
struct Allowed {
    /// Move what is below it.
    below: bool,
    /// Carry the paragraph's last rows (and nothing else) over to the top of the next page.
    next: bool,
    /// Set the paragraph a little closer and smaller, and go on to the next page unasked when that is not enough.
    /// The document then never gets a page more.
    text: bool,
    /// Make the pictures below a little smaller.
    pictures: bool,
}
fn consents(command: &Map<String, Value>) -> Result<Allowed, ErrorBody> {
    let flag = |key: &str, message: &'static str| match command.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ErrorBody::new(dfv_pdf_protocol::errors::INVALID_ARGUMENT, message)),
    };
    let text = flag("allow_fit_text", "Consent to adjust the text must be a boolean.")?;
    Ok(Allowed {
        below: flag("allow_move_below", "Consent to move what is below must be a boolean.")?,
        next: flag("allow_next_page", "Consent to continue on the next page must be a boolean.")? || text,
        text,
        pictures: flag("allow_fit_pictures", "Consent to adjust the pictures must be a boolean.")?,
    })
}

fn sized(edit: Rewrite, fit: Option<Fit>) -> Rewrite {
    match (edit, fit) {
        (Rewrite::Rows(m), Some(fit)) => Rewrite::Rows(Box::new(m.refit(fit))),
        (edit, _) => edit,
    }
}

/// A paragraph edit that may make room by moving what is below it down.
pub struct Moving {
    first: Box<Rewrite>,
    command: Map<String, Value>,
    fallback: bool,
    allow: Allowed,
    /// A paragraph set smaller by an earlier edit is first tried at its original size again.
    base: Option<Fit>,
    preview: bool,
    /// The page worked on is the view of a form drawing.
    drawing: Option<Drawing>,
    state: Mutex<Option<Moved>>,
    /// The staged result of an edit of a paragraph that goes on across pages.
    linked: Mutex<Option<chain::Expected>>,
    /// The page once the paragraph was written, and once the pictures below it then got their size back.
    pictured: Mutex<Option<(Document, chain::Expected)>>,
}
impl Moving {
    /// The paragraph edit of `command`; `allow_move_below` is the user's consent to move what is below it.
    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        control: Option<&ExecutionControl>,
        fallback: bool,
    ) -> Result<Self, ErrorBody> {
        let allow = consents(command)?;
        let mut first = Rewrite::parse(document, command, control, fallback)?;
        let plain = ["format", "width"].iter().all(|k| command.get(*k).is_none_or(Value::is_null));
        let mut base = None;
        if let Rewrite::Rows(m) = &first
            && allow.text && plain && m.target.fitted() && !m.target.linked()
            && command.get("new_text").and_then(Value::as_str).is_some_and(|t| !t.split_whitespace().eq(m.target.text().split_whitespace()))
        {
            base = Some(Fit { size: 1., tight: false });
        }
        first = sized(first, base);
        Ok(Self { first: Box::new(first), command: command.clone(), fallback, allow, base, preview: false, drawing: None, state: Mutex::new(None), linked: Mutex::new(None), pictured: Mutex::new(None) })
    }
    /// The same for `first`, already parsed (and made a preview, if `preview`) on the view of a form drawing.
    pub(crate) fn within(first: Rewrite, command: &Map<String, Value>, preview: bool, drawing: Drawing) -> Result<Self, ErrorBody> {
        let allow = consents(command)?;
        Ok(Self { first: Box::new(first), command: command.clone(), fallback: false, allow, base: None, preview, drawing: Some(drawing), state: Mutex::new(None), linked: Mutex::new(None), pictured: Mutex::new(None) })
    }
    /// The same edit of `document`, on which the paragraph stands as before but other things have moved.
    fn again(&self, document: &Document, control: Option<&ExecutionControl>) -> Result<Self, ErrorBody> {
        let mut first = self.parsed(document, &self.command, control)?;
        if self.preview {
            first = first.for_preview();
        }
        let same = |a: [f64; 4], b: [f64; 4]| [0, 1, 3].iter().all(|n| (a[*n] - b[*n]).abs() < 1.);
        if !same(first.old_box(document)?, self.first.old_box(document)?) {
            return Err(refused("below_unsupported", "With the text below moved, the paragraph would take in another line; nothing was changed."));
        }
        Ok(Self { first: Box::new(first), command: self.command.clone(), fallback: self.fallback, allow: self.allow, base: self.base, preview: self.preview, drawing: None, state: Mutex::new(None), linked: Mutex::new(None), pictured: Mutex::new(None) })
    }
    /// A further parse of the paragraph, matching `first`.
    fn parsed(&self, document: &Document, command: &Map<String, Value>, control: Option<&ExecutionControl>) -> Result<Rewrite, ErrorBody> {
        let edit = Rewrite::parse(document, command, control, self.fallback)?;
        Ok(if self.drawing.is_some() { edit.in_form() } else { sized(edit, self.base) })
    }
    pub fn for_preview(mut self) -> Self {
        self.preview = true;
        self.first = Box::new(self.first.for_preview());
        self
    }
    pub fn old_box(&self, document: &Document) -> Result<[f64; 4], ErrorBody> {
        self.first.old_box(document)
    }
    fn page(&self) -> Option<usize> {
        self.command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok())
    }
    /// The table cell the paragraph stands in, with the band to move below and the height its row must grow by.
    /// `None` when it is no table cell, or when the cell has room left for the text.
    fn row(&self, document: &Document, band: &Band, added: f64, control: Option<&ExecutionControl>) -> Result<Option<(table::Cell, Band, f64)>, ErrorBody> {
        let Some(index) = self.page() else { return Ok(None) };
        let Some(cell) = table::find(document, index, [band.x[0], band.bottom, band.x[1], band.top], control)? else { return Ok(None) };
        Ok(cell.room(band, added).map(|(band, height)| (cell, band, height)))
    }
    /// Growth was not allowed: when the text would need its table row to grow, that is the reason to give.
    fn row_without_growth(&self, document: &Document, control: Option<&ExecutionControl>, asked: ErrorBody) -> ErrorBody {
        let mut command = self.command.clone();
        command.insert("allow_growth".into(), json!(true));
        let Ok(first) = self.parsed(document, &command, control) else { return asked };
        let probe = Self { first: Box::new(first), command, fallback: self.fallback, allow: Allowed::default(), base: None, preview: false, drawing: self.drawing.clone(), state: Mutex::new(None), linked: Mutex::new(None), pictured: Mutex::new(None) };
        match probe.need(document, control).ok().flatten().map(|(band, added)| probe.row(document, &band, added, control)) {
            Some(Ok(Some((_, _, height)))) => table::consent(height, false),
            Some(Err(error)) => error,
            _ => asked,
        }
    }
    /// How far the paragraph grows and the column it grows in, or `None` when it does not grow.
    fn need(&self, document: &Document, control: Option<&ExecutionControl>) -> Result<Option<(Band, f64)>, ErrorBody> {
        match self.first.as_ref() {
            Rewrite::Rows(m) => m.below_need(document),
            Rewrite::Block(m) => {
                PROBE.with(|p| *p.borrow_mut() = Some(None));
                let _ = m.apply(&mut document.clone(), control);
                Ok(PROBE.with(|p| p.borrow_mut().take()).flatten())
            }
        }
    }
    /// The page with the room made and the paragraph written, or why not.
    fn made(&self, document: &Document, band: Band, height: f64, control: Option<&ExecutionControl>, cell: Option<&table::Cell>, fit: Option<Fit>) -> Result<(Document, Moved, Option<Staged>, Shifted, f64), ErrorBody> {
        let index = self.page().ok_or_else(bad)?;
        let (shifted, done) = lowered_page(document, index, &band, height, control, cell, self.drawing.as_ref(), None)?;
        // The room is made: the second writing asks for no more.
        let mut command = self.command.clone();
        command.insert("room_made".into(), json!(true));
        let mut second = match fit {
            Some(fit) => Rewrite::Rows(Box::new(self.first.fitting(&shifted, &command, control, self.fallback).ok_or_else(bad)?.refit(fit))),
            None => self.parsed(&shifted, &command, control)?,
        };
        if self.preview {
            second = second.for_preview();
        }
        // A line moved away can be read into the paragraph at its new place (a one-line entry and the next one's
        // indented line): the second writing would then drop it.
        // The right side may differ: a lone line's room to grow depends on what stands beside it.
        let same = |a: [f64; 4], b: [f64; 4]| [0, 1, 3].iter().all(|n| (a[*n] - b[*n]).abs() < 1.);
        if !same(second.old_box(&shifted)?, self.first.old_box(document)?) {
            return Err(refused("below_unsupported", "With the text below moved down, the paragraph would take in another line; nothing was changed."));
        }
        let mut result = shifted.clone();
        let staged = second.apply(&mut result, control)?;
        Ok((result, Moved { shifted, second: Box::new(second), next: None }, staged, done, height))
    }
    /// The rows an edit took away may give the pictures below their original size back.
    fn with_pictures(&self, pristine: &Document, document: &mut Document, mut staged: Staged, control: Option<&ExecutionControl>) -> Result<Staged, ErrorBody> {
        let (Some(index), None, Some(lines)) = (self.page(), &self.drawing, staged.fields.get("lines").and_then(Value::as_u64)) else { return Ok(staged) };
        let Some(writer) = self.first.fitting(pristine, &self.command, control, self.fallback) else { return Ok(staged) };
        let (band, rows, leading) = writer.spot();
        let freed = rows.saturating_sub(lines as usize) as f64 * leading;
        if freed <= 0. {
            return Ok(staged);
        }
        let written = saved(document)?;
        // Without it the edit stands as it is.
        let Ok(Some(done)) = pictures::original(&written, index, &band, freed, control) else {
            if let Some(control) = control { control.check()?; }
            return Ok(staged);
        };
        staged.allowed.objects.extend(done.objects);
        staged.fields.insert("fitted".into(), json!({"text": 1., "rows": 1., "pictures": done.part}));
        let page = chain::page_at(&written, index)?;
        staged.fields.insert("moved_below".into(), json!({"height": 0., "objects": 0, "box": crate::overlay::displayed_box(&page, &written, done.area)?}));
        let expected = chain::Expected::page(done.document.clone(), index);
        *document = done.document;
        *self.pictured.lock().map_err(|_| bad())? = Some((written, expected));
        Ok(staged)
    }
    /// The paragraph set as `fit` says where it stands, when that needs less than `height` more room than it has;
    /// else the writer again and the room it would need.
    fn in_place(&self, writer: FlowMutation, fit: Fit, height: f64, document: &Document, control: Option<&ExecutionControl>) -> Result<(Document, Moved, Staged), (FlowMutation, Option<(Band, f64)>)> {
        let writer = writer.refit(fit);
        let need = match writer.below_need(document) {
            Ok(need) => need,
            Err(_) => return Err((writer, None)),
        };
        if need.as_ref().is_some_and(|n| n.1 > height - 0.5) {
            return Err((writer, None));
        }
        let mut result = document.clone();
        match writer.apply(&mut result, control) {
            Ok(Some(staged)) => Ok((result, Moved { shifted: document.clone(), second: Box::new(Rewrite::Rows(Box::new(writer))), next: None }, staged)),
            _ => Err((writer, need)),
        }
    }
}
impl Mutation for Moving {
    fn label(&self) -> &str {
        "text.reflow"
    }
    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        *self.state.lock().map_err(|_| bad())? = None;
        *self.linked.lock().map_err(|_| bad())? = None;
        *self.pictured.lock().map_err(|_| bad())? = None;
        // A paragraph that goes on across pages is rewritten as one, whichever of its pages was clicked.
        if let Rewrite::Rows(rows) = self.first.as_ref()
            && rows.target.linked()
            && self.drawing.is_none()
            && let Some(done) = chain::edit(self, document, control)
        {
            return done;
        }
        let pristine = document.clone();
        // Space after a paragraph moves what follows even where no text is overlapped.
        let spacing = self.first.forces_room();
        let obstacle = if spacing {
            crate::flow::room_wanted()
        } else {
            match self.first.apply(document, control) {
                Err(e) if matches!(&*e.reason, "paragraph_obstacle" | "paragraph_page_bounds") => e,
                Err(e) if e.reason == "paragraph_growth_required" => {
                    *document = pristine;
                    return Err(self.row_without_growth(document, control, e));
                }
                // Its original size does not work here for another reason: it keeps the one it has.
                Err(_) if self.base.is_some() => {
                    if let Some(control) = control { control.check()?; }
                    *document = pristine;
                    let mut plain = Rewrite::parse(document, &self.command, control, self.fallback)?;
                    if self.preview {
                        plain = plain.for_preview();
                    }
                    let shifted = document.clone();
                    let staged = plain.apply(document, control)?;
                    *self.state.lock().map_err(|_| bad())? = Some(Moved { shifted, second: Box::new(plain), next: None });
                    return Ok(staged);
                }
                other => {
                    let staged = other?;
                    return match staged {
                        Some(staged) if self.allow.pictures => self.with_pictures(&pristine, document, staged, control).map(Some),
                        staged => Ok(staged),
                    };
                }
            }
        };
        *document = pristine;
        let Some((band, height)) = self.need(document, control).ok().flatten() else {
            if let Some(control) = control { control.check()?; }
            // The writer's own reason, if it has one, is the better answer than the wish for room.
            return if spacing { self.first.apply(document, control) } else { Err(obstacle) };
        };
        let keep = |document: &mut Document, (result, moved, staged): (Document, Moved, Staged)| {
            *document = result;
            *self.state.lock().map_err(|_| bad())? = Some(moved);
            Ok(Some(staged))
        };
        // The same text in the same place, set a little closer.
        let mut writer = if self.allow.text { self.first.fitting(document, &self.command, control, self.fallback) } else { None };
        if self.preview {
            writer = writer.map(FlowMutation::for_preview);
        }
        let mut sizes = vec![];
        if let Some(w) = writer.take() {
            let heading = w.target.heading();
            match self.in_place(w, Fit { size: 1., tight: true }, height, document, control) {
                Ok(done) => return keep(document, done),
                Err((w, need)) => {
                    writer = Some(w);
                    sizes.push((Fit { size: 1., tight: true }, need));
                }
            }
            if !heading {
                sizes.extend(SMALLER.map(|size| (Fit { size, tight: true }, None)));
            }
        }
        let asked = height;
        let grown = band.clone();
        // A cell of a table grows with its whole row: the rule below it goes down with what is below.
        let (band, height, cell) = match self.row(document, &band, height, control)? {
            Some((cell, band, height)) => (band, height, Some(cell)),
            None => (band, height, None),
        };
        let mut tried = self.made(document, band.clone(), height, control, cell.as_ref(), None);
        let mut needs = vec![];
        let mut resized = None;
        // Moving failed for want of room, not because something cannot be moved: less of it may do.
        let short = tried.as_ref().err()
            .filter(|why| self.allow.below && matches!(&*why.reason, "below_bottom_margin" | "form_bounds"))
            .map(|why| why.details.get("short").and_then(Value::as_f64).unwrap_or(0.));
        // Still no room: the paragraph a little smaller, where it stands or with what is below moved down.
        if let (Err(_), Some(mut w)) = (&tried, writer) {
            for (fit, known) in sizes {
                if let Some(control) = control { control.check()?; }
                let mut need = known;
                if fit.size < 1. {
                    match self.in_place(w, fit, asked, document, control) {
                        Ok(done) => return keep(document, done),
                        Err((back, n)) => (w, need) = (back, n),
                    }
                }
                let (Some((band, added)), Some(short)) = (need, short) else { continue };
                needs.push((Some(fit), band.clone(), added));
                if asked - added < short - 0.01 { continue; }
                let Ok(row) = self.row(document, &band, added, control) else { continue };
                let (band, height, cell) = row.map_or((band, added, None), |(cell, band, height)| (band, height, Some(cell)));
                let less = self.made(document, band, height, control, cell.as_ref(), Some(fit));
                if less.is_ok() {
                    tried = less;
                    break;
                }
            }
        }
        // And the pictures below, with the paragraph changed as little as that leaves possible.
        if let (Err(_), Some(short), true, None, Some(index)) = (&tried, short, self.allow.pictures, &self.drawing, self.page()) {
            for (fit, band, added) in std::iter::once((None, grown, asked)).chain(needs) {
                if let Some(control) = control { control.check()?; }
                let Ok(Some(done)) = pictures::smaller(document, index, &band, short - (asked - added), control) else { continue };
                let Ok(row) = self.row(&done.document, &band, added, control) else { continue };
                let (band, height, cell) = row.map_or((band, added, None), |(cell, band, height)| (band, height, Some(cell)));
                let less = self.made(&done.document, band, height, control, cell.as_ref(), fit);
                if less.is_ok() {
                    tried = less;
                    resized = Some(done);
                    break;
                }
            }
        }
        match (tried, self.allow.below) {
            (Ok((result, moved, staged, done, height)), true) => {
                *document = result;
                *self.state.lock().map_err(|_| bad())? = Some(moved);
                let Some(mut staged) = staged else { return Ok(None) };
                staged.allowed.objects.extend(done.objects.iter().copied());
                let mut area = done.area;
                if let Some(pictures::Resized { objects, area: b, part, .. }) = resized {
                    staged.allowed.objects.extend(objects);
                    hull(&mut area, b[0], b[1]);
                    hull(&mut area, b[2], b[3]);
                    let mut fitted = staged.fields.get("fitted").cloned().unwrap_or_else(|| json!({"text": 1., "rows": 1.}));
                    fitted["pictures"] = json!(part);
                    staged.fields.insert("fitted".into(), fitted);
                }
                let shown = pdfcraft_model::pages(document)
                    .into_iter()
                    .nth(self.command.get("page").and_then(Value::as_u64).unwrap_or(0) as usize)
                    .and_then(|p| crate::overlay::displayed_box(&p, document, area).ok())
                    .ok_or_else(bad)?;
                staged.fields.insert("moved_below".into(), json!({"height": height, "objects": done.moved, "box": shown}));
                Ok(Some(staged))
            }
            (Ok((.., height)), false) if cell.is_some() => Err(table::consent(height, true)),
            (Ok((.., height)), false) => Err(obstacle.detail("can_move_below", json!(true)).detail("needed_height", json!(height))),
            // Nothing stands below it: the space after has nothing to push, and the rest is written as it is.
            (Err(why), _) if spacing && why.reason == "below_nothing" => self.first.apply(document, control),
            (Err(why), _) if cell.is_some() => {
                if let Some(control) = control { control.check()?; }
                Err(table::blocked(&why))
            }
            (Err(why), _) => {
                if let Some(control) = control { control.check()?; }
                let blocked = json!({"reason": why.reason, "object": why.details.get("object"), "at": why.details.get("at")});
                let error = obstacle.detail("can_move_below", json!(false)).detail("below_blocked", blocked);
                if self.drawing.is_some() {
                    // A view holds one form's content: there is no next page to carry rows to.
                    return Err(if matches!(&*why.reason, "below_nothing" | "form_bounds") {
                        error.detail("can_continue_next_page", json!(false)).detail("next_page_blocked", json!({"reason": "next_page_form_unsupported"}))
                    } else {
                        error
                    });
                }
                let mut offered = next::offer(self, document, &band, height, &why, None, control);
                // What follows cannot take the rest: a page is added for it, unless the text adjusts by itself.
                if let (Some(Err(_)), Some(index)) = (&offered, self.page().filter(|n| !self.allow.text && fresh::fits(document, *n))) {
                    if let Some(control) = control { control.check()?; }
                    if let Ok((with, objects)) = fresh::add(document, index)
                        && let Some(again) = next::offer(self, &with, &band, height, &why, Some(index + 1), control)
                    {
                        // With an empty page to go to, what still stands in the way is on this page: the better reason.
                        offered = Some(again.map(|(result, moved, mut staged)| {
                            fresh::allow(&mut staged, &result, objects);
                            (result, moved, staged)
                        }));
                    }
                }
                match offered {
                    None => Err(error),
                    Some(Ok((result, moved, staged))) if self.allow.next => {
                        *document = result;
                        *self.state.lock().map_err(|_| bad())? = Some(moved);
                        Ok(Some(staged))
                    }
                    Some(Ok((_, moved, _))) => {
                        let c = moved.next.as_ref().ok_or_else(bad)?;
                        let (rows, height, pages) = c.summary();
                        Err(error.detail("can_continue_next_page", json!(true)).detail("continue_rows", json!(rows)).detail("continue_height", json!(height)).detail("continue_pages", json!(pages)))
                    }
                    Some(Err(e)) => Err(error
                        .detail("can_continue_next_page", json!(false))
                        .detail("next_page_blocked", json!({"reason": e.reason, "object": e.details.get("object"), "at": e.details.get("at")}))),
                }
            }
        }
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        if let Some(expected) = self.linked.lock().map_err(|_| bad())?.as_ref() {
            return expected.check(after);
        }
        if let Some((written, expected)) = self.pictured.lock().map_err(|_| bad())?.as_ref() {
            self.first.check(before, written)?;
            return expected.check(after);
        }
        let reset = ["format", "width"].iter().any(|k| self.command.get(*k).is_some_and(|v| !v.is_null()));
        match self.state.lock().map_err(|_| bad())?.as_ref() {
            Some(moved) => {
                moved.second.check(&moved.shifted, after)?;
                match &moved.next {
                    Some(next) => next.check(&moved.shifted, after),
                    None => self.page().map_or(Ok(()), |index| table::cell_kept(&moved.shifted, after, index, reset)),
                }
            }
            None => {
                self.first.check(before, after)?;
                self.page().map_or(Ok(()), |index| table::cell_kept(before, after, index, reset))
            }
        }
    }
}


/// The boxes (native page space) of everything the page draws except full-page backgrounds: text, graphics,
/// pictures and forms. New content is placed clear of them.
pub(crate) fn drawn_boxes(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<Vec<[f64; 4]>, ErrorBody> {
    Ok(scan(document, page, control)?
        .items
        .iter()
        .filter(|i| !i.background && !i.neutral && i.bbox.iter().all(|v| v.is_finite()) && i.bbox[0] <= i.bbox[2] && i.bbox[1] <= i.bbox[3])
        .map(|i| i.bbox)
        .collect())
}

/// The boxes of everything the page draws that is not text, for tests.
#[cfg(test)]
pub(crate) fn content_for_tests(document: &Document, page: &Page) -> Vec<u8> {
    scan(document, page, None).unwrap().pieces.splice(vec![]).concat()
}
#[cfg(test)]
pub(crate) fn scan_for_tests(document: &Document, page: &Page) -> Vec<[f64; 4]> {
    scan(document, page, None)
        .unwrap()
        .items
        .iter()
        .filter(|i| !matches!(i.kind, Kind::Text | Kind::Tilted | Kind::Unread))
        .map(|i| i.bbox)
        .collect()
}
