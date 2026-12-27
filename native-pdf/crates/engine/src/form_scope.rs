//! Text edits inside page-level form XObjects (and a form drawn by a form, one level down).
//!
//! The selected drawing is read through a page-space *view*: a copy of the document whose page
//! draws only that form, under the drawing's matrix and the form's box, with the form's own
//! resources. Every text writer then works on the view exactly as on a page. The edited content
//! is written back to a *copy* of the form made for this drawing alone (new object, new resource
//! name, that one `Do` repointed in its host); the original form, every other drawing of it and
//! every other page stay byte-identical. What cannot be owned or read back stays refused.
//!
//! Text drawn by quarter turns, in a form or by the page itself (an empty path), is edited the same way on a view
//! turned upright. The view's `/Rotate` takes the turn back, so the page looks the same and every displayed
//! coordinate of a command or an answer means the same place on both.
use crate::below::{Drawing, Moving};
use crate::fallback::refused;
use crate::form_copy::{self, cm_op, numbers, real};
use crate::text_edit::{self, CharMutation, TextMutation};
use crate::transaction::{Mutation, Staged};
use crate::verify::failure;
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, NOT_FOUND, RESOURCE_LIMIT, STALE_REVISION},
};
use pdfcraft_content::{Matrix, Op, serialize_ops};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, Stream};
use pdfcraft_edit::text::TextLine;
use pdfcraft_model::Page;
use pdfcraft_render::text::PageText;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{ops::Range, sync::Arc};

const MAX_FORMS: usize = 64;
const MAX_OPS: usize = 100_000;
const MAX_BYTES: usize = 2 << 20;
/// The page's colour and graphics-state operators the view replays, per drawing.
const MAX_PAINT: usize = 256;
const FILL: [&[u8]; 6] = [b"g", b"rg", b"k", b"cs", b"sc", b"scn"];
const STROKE: [&[u8]; 6] = [b"G", b"RG", b"K", b"CS", b"SC", b"SCN"];
/// A page, then a form, then a form drawn by that form.
const MAX_DEPTH: usize = 2;
/// What the stream writer and the copy replace in a form's dictionary.
const FORM_KEYS: [&[u8]; 4] = [b"Resources", b"Length", b"Filter", b"DecodeParms"];
const TEXT_DEFAULT: [f64; 5] = [0., 0., 100., 0., 0.];

fn source() -> ErrorBody {
    refused(
        "form_source_unsupported",
        "The form that draws this text cannot be read back safely enough to edit; nothing was changed.",
    )
}
fn shared() -> ErrorBody {
    refused(
        "form_shared_unsupported",
        "This page is used more than once in the page tree, so one drawing of its form cannot be owned; nothing was changed.",
    )
}
fn structure() -> ErrorBody {
    refused(
        "structure_unsupported",
        "This form's text is part of the document's logical structure; a copy of the form would detach it, so nothing was changed.",
    )
}
fn inherited() -> ErrorBody {
    refused(
        "form_state_unsupported",
        "The page sets text spacing, scale, rise, render mode or a font through a graphics state that this form inherits, or colour resources the form does not share; editing it needs a state adapter and nothing was changed.",
    )
}
fn replaced() -> ErrorBody {
    refused(
        "text_edit_replacement_text",
        "This text is in an optional layer or carries separate replacement text, so a change here would not match it. Nothing was changed.",
    )
}
fn changed() -> ErrorBody {
    ErrorBody::new(
        STALE_REVISION,
        "The form drawing this edit was prepared on has changed since. Nothing was changed; prepare it again.",
    )
    .reason("document_changed")
}
fn limit() -> ErrorBody {
    ErrorBody::new(RESOURCE_LIMIT, "This page exceeds the bounded native text-edit profile.")
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

/// One `Do` of a form XObject in a content stream, with the state it is drawn in.
struct Site {
    at: usize,
    span: Range<usize>,
    name: Vec<u8>,
    ctm: Matrix,
    /// The host's colour and plain graphics-state operators in force, in order: the form starts in that state.
    paint: Vec<Op>,
    /// The rectangles the host clips the drawing to, in page space, and whether a shaped clip is in force too.
    clip: [f64; 4],
    shaped: bool,
    state: Result<(), ErrorBody>,
}

const EVERYWHERE: [f64; 4] = [f64::MIN, f64::MIN, f64::MAX, f64::MAX];

fn cut(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
}

/// The resources an inherited paint operator names, as (resource kind, name).
fn named(op: &Op) -> Option<(&'static [u8], &[u8])> {
    match op.op.as_slice() {
        b"gs" => op.name(0).map(|n| (b"ExtGState".as_slice(), n)),
        b"cs" | b"CS" => op.name(0).filter(|n| ![b"DeviceGray".as_slice(), b"DeviceRGB", b"DeviceCMYK", b"Pattern"].contains(n)).map(|n| (b"ColorSpace".as_slice(), n)),
        b"scn" | b"SCN" => match op.operands.last() {
            Some(Object::Name(n)) => Some((b"Pattern".as_slice(), n.as_slice())),
            _ => None,
        },
        _ => None,
    }
}

/// The form drawings of `ops` (drawn with resources `res`, under `base`), in drawing order.
/// `seed` is the paint already in force where `ops` begin (an enclosing form's host).
fn sites(doc: &Document, ops: &[Op], res: &Dict, base: Matrix, seed: &[Op], control: Option<&ExecutionControl>) -> Result<Vec<Site>, ErrorBody> {
    #[derive(Clone)]
    struct St {
        ctm: Matrix,
        /// `Tc Tw Tz Tr Ts`: text state outlives `BT`/`ET` and is inherited by a form.
        text: [f64; 5],
        font_gs: bool,
        paint: Vec<Op>,
        clip: [f64; 4],
        shaped: bool,
    }
    let xobjects = form_copy::sub_dict(doc, res, b"XObject").map_err(|_| source())?;
    // The seed was named in another resource dictionary: it cannot be proved shared, so it is not inherited.
    let seeded = seed.iter().any(|o| named(o).is_some());
    let mut st = St { ctm: base, text: TEXT_DEFAULT, font_gs: false, paint: seed.to_vec(), clip: EVERYWHERE, shaped: false };
    // The path being built: its hull, and whether it is one upright rectangle; and whether it is to clip.
    let (mut path, mut clipping) = (None::<([f64; 4], bool)>, false);
    let (mut saved, mut tags, mut found) = (Vec::<St>::new(), Vec::<bool>::new(), Vec::<Site>::new());
    for (at, op) in ops.iter().enumerate() {
        checkpoint(control)?;
        match op.op.as_slice() {
            b"q" => {
                if saved.len() >= 64 {
                    return Err(limit());
                }
                saved.push(st.clone());
            }
            b"Q" => st = saved.pop().ok_or_else(source)?,
            b"cm" => {
                let m = Matrix::from_operands(&op.operands).filter(|m| m.0.iter().all(|v| v.is_finite())).ok_or_else(source)?;
                st.ctm = m.then(&st.ctm);
            }
            b"Tc" | b"Tw" | b"Tz" | b"Tr" | b"Ts" => {
                let slot = match op.op[1] {
                    b'c' => 0,
                    b'w' => 1,
                    b'z' => 2,
                    b'r' => 3,
                    _ => 4,
                };
                st.text[slot] = op.num(0).filter(|v| v.is_finite()).ok_or_else(source)?;
            }
            b"BMC" | b"BDC" => tags.push(text_edit::tag_replaces(doc, res, op)),
            b"EMC" => {
                tags.pop();
            }
            // A colour or colour space replaces what the same side set before it.
            b"g" | b"rg" | b"k" | b"cs" => {
                st.paint.retain(|o| !FILL.contains(&o.op.as_slice()));
                st.paint.push(op.clone());
            }
            b"G" | b"RG" | b"K" | b"CS" => {
                st.paint.retain(|o| !STROKE.contains(&o.op.as_slice()));
                st.paint.push(op.clone());
            }
            b"sc" | b"scn" | b"SC" | b"SCN" => st.paint.push(op.clone()),
            b"gs" => {
                if text_edit::plain_state(doc, res, op) {
                    st.paint.push(op.clone());
                } else {
                    st.font_gs = true;
                }
            }
            b"m" | b"l" | b"c" | b"v" | b"y" | b"re" => {
                let v: Vec<f64> = op.operands.iter().filter_map(Object::as_f64).collect();
                let points = match v[..] {
                    [x, y, w, h] if op.is("re") => vec![(x, y), (x + w, y), (x, y + h), (x + w, y + h)],
                    _ => v.chunks_exact(2).map(|p| (p[0], p[1])).collect(),
                };
                let [a, b, c, d, ..] = st.ctm.0;
                let rect = path.is_none() && op.is("re") && (b == 0. && c == 0. || a == 0. && d == 0.);
                let mut hull = path.map_or([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |p| p.0);
                for (x, y) in points {
                    let (x, y) = st.ctm.apply(x, y);
                    hull = [hull[0].min(x), hull[1].min(y), hull[2].max(x), hull[3].max(y)];
                }
                path = Some((hull, rect));
            }
            b"W" | b"W*" => clipping = true,
            b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"n" => {
                if let Some((hull, rect)) = path.take()
                    && clipping
                {
                    st.clip = cut(st.clip, hull);
                    st.shaped |= !rect;
                }
                clipping = false;
            }
            b"Do" => {
                let name = op.name(0).ok_or_else(source)?;
                let raw = xobjects.get(name).map(|o| doc.resolve(o));
                if !matches!(raw.as_deref(), Some(Object::Stream(s)) if s.dict.name(b"Subtype") == Some(b"Form")) {
                    continue;
                }
                if found.len() >= MAX_FORMS {
                    return Err(limit());
                }
                let state = if tags.contains(&true) {
                    Err(replaced())
                } else if st.font_gs || st.text != TEXT_DEFAULT || seeded {
                    Err(inherited())
                } else {
                    Ok(())
                };
                found.push(Site { at, span: op.span.clone(), name: name.to_vec(), ctm: st.ctm, paint: st.paint.clone(), clip: st.clip, shaped: st.shaped, state });
            }
            _ => {}
        }
        if st.paint.len() > MAX_PAINT {
            return Err(limit());
        }
    }
    Ok(found)
}

/// One form on the path from the page to the edited text.
struct Level {
    at: usize,
    /// The `Do` in the host's content.
    span: Range<usize>,
    name: Vec<u8>,
    /// The form object, when the host names it by reference.
    form: Option<ObjRef>,
    dict: Dict,
    data: Vec<u8>,
    own_res: Option<Dict>,
    /// What the form inherits from its host besides the matrix (see [`Site::paint`]).
    paint: Vec<Op>,
    /// What the host draws with: the page's resources or the enclosing form's.
    host_res: Dict,
    state: Result<(), ErrorBody>,
}
struct Opened {
    level: Level,
    ops: Vec<Op>,
    /// The resources this form's content draws with.
    effective: Dict,
    total: Matrix,
    form_box: [f64; 4],
    /// The form's box in page space.
    bbox: [f64; 4],
}

fn open(doc: &Document, host_res: &Dict, site: Site) -> Result<Opened, ErrorBody> {
    let xobjects = form_copy::sub_dict(doc, host_res, b"XObject").map_err(|_| source())?;
    let raw = doc.resolve(xobjects.get(&site.name).ok_or_else(source)?);
    let Object::Stream(stream) = &*raw else {
        return Err(source());
    };
    let data = stream.decoded_within(MAX_BYTES).map_err(|_| source())?;
    let parsed = pdfcraft_content::parse(&data);
    if parsed.skipped != 0 || parsed.ops.len() > MAX_OPS {
        return Err(source());
    }
    let own_res = match stream.dict.get(b"Resources") {
        Some(r) => Some(doc.dict(r).ok_or_else(source)?),
        None => None,
    };
    let matrix = match stream.dict.get(b"Matrix") {
        Some(m) => Matrix(numbers::<6>(doc, m).ok_or_else(source)?),
        None => Matrix::IDENTITY,
    };
    let b = numbers::<4>(doc, stream.dict.get(b"BBox").ok_or_else(source)?).ok_or_else(source)?;
    let form_box = [b[0].min(b[2]), b[1].min(b[3]), b[0].max(b[2]), b[1].max(b[3])];
    let total = matrix.then(&site.ctm);
    if total.invert().is_none() || total.0.iter().any(|v| v.abs() > 1e7) || form_box[0] >= form_box[2] || form_box[1] >= form_box[3] {
        return Err(source());
    }
    let effective = own_res.clone().unwrap_or_else(|| host_res.clone());
    // An inherited pattern has to mean the same thing inside the form as in its host; a graphics state or colour
    // space the form names differently is replayed under a stand-in name in the view (`rebound`).
    let shared = site.paint.iter().filter_map(named).all(|(kind, name)| {
        let entry = |r: &Dict| form_copy::sub_dict(doc, r, kind).ok().and_then(|d| d.get(name).cloned());
        entry(host_res).is_some_and(|x| kind != b"Pattern".as_slice() || entry(&effective) == Some(x))
    });
    let state = site.state.and_then(|()| if shared { Ok(()) } else { Err(inherited()) });
    let form = match xobjects.get(&site.name) {
        Some(Object::Ref(r)) => Some(*r),
        _ => None,
    };
    Ok(Opened {
        bbox: total.bbox(form_box),
        level: Level { at: site.at, span: site.span, name: site.name, form, dict: stream.dict.clone(), data, own_res, paint: site.paint, host_res: host_res.clone(), state },
        ops: parsed.ops,
        effective,
        total,
        form_box,
    })
}

/// The page's content, its resources and its operators.
fn page_host(doc: &Document, page_no: usize, control: Option<&ExecutionControl>) -> Result<(Page, Vec<u8>, Vec<Op>, Dict), ErrorBody> {
    let pages = pdfcraft_model::pages(doc);
    let page = pages.get(page_no).cloned().ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
    if pages.iter().filter(|p| p.obj == page.obj).count() != 1 {
        return Err(shared());
    }
    let pieces = text_edit::pieces(doc, &page, control)?;
    if pieces.data().len() > MAX_BYTES {
        return Err(limit());
    }
    let parsed = pieces.parse();
    if parsed.skipped != 0 || parsed.ops.len() > MAX_OPS {
        return Err(source());
    }
    let res = page.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap_or_default();
    Ok((page, pieces.data().to_vec(), parsed.ops, res))
}

fn has_text(ops: &[Op]) -> bool {
    ops.iter().any(|op| matches!(op.op.as_slice(), b"Tj" | b"TJ" | b"'" | b"\""))
}

/// A form drawing that holds text: the `Do` indices that reach it, and where it is on the page.
pub(crate) struct Candidate {
    pub path: Vec<usize>,
    pub bbox: [f64; 4],
}

fn candidates(doc: &Document, page_no: usize, control: Option<&ExecutionControl>) -> Result<Vec<Candidate>, ErrorBody> {
    let (_, _, ops, res) = page_host(doc, page_no, control)?;
    let mut out = Vec::new();
    for site in sites(doc, &ops, &res, Matrix::IDENTITY, &[], control)? {
        let Ok(outer) = open(doc, &res, site) else { continue };
        let path = vec![outer.level.at];
        if has_text(&outer.ops) {
            out.push(Candidate { path: path.clone(), bbox: outer.bbox });
        }
        for inner in sites(doc, &outer.ops, &outer.effective, outer.total, &outer.level.paint, control)? {
            let at = inner.at;
            if let Ok(o) = open(doc, &outer.effective, inner)
                && has_text(&o.ops)
            {
                out.push(Candidate { path: [path.clone(), vec![at]].concat(), bbox: o.bbox });
            }
        }
    }
    Ok(out)
}

/// A drawing found by its path, with everything an edit and its check need. Without levels it is the page's own content.
struct Trace {
    page_no: usize,
    page: Page,
    /// The quarter turns to the left that the view takes back, and the matrix that does it (page to view space).
    quarter: u8,
    turn: Matrix,
    page_data: Vec<u8>,
    levels: Vec<Level>,
    total: Matrix,
    form_box: [f64; 4],
    bbox: [f64; 4],
    /// What the drawing really shows of itself: every box on its path, cut by the hosts' clips; page space.
    shown: [f64; 4],
    shaped: bool,
    leaf_res: Dict,
    /// Whether the drawing may be edited at all, and the named reason when it may not.
    policy: Result<(), ErrorBody>,
}

impl Trace {
    /// The drawing's matrix in the view.
    fn placed(&self) -> Matrix {
        self.total.then(&self.turn)
    }
}

/// Page space to a view whose text, drawn `quarter` turns to the left, stands upright and whose box starts at 0,0.
fn upright(quarter: u8, crop: [f64; 4]) -> Matrix {
    let [a, b, c, d] = match quarter {
        1 => [0., -1., 1., 0.],
        2 => [-1., 0., 0., -1.],
        3 => [0., 1., -1., 0.],
        _ => return Matrix::IDENTITY,
    };
    let [x, y, ..] = Matrix([a, b, c, d, 0., 0.]).bbox(crop);
    Matrix([a, b, c, d, -x, -y])
}

/// Text the page draws turned by quarter turns, which a turned view may edit.
pub(crate) fn turned(error: &ErrorBody) -> bool {
    matches!(&*error.reason, "text_edit_text_turned" | "text_edit_page_turned")
}
fn absent(error: &ErrorBody) -> bool {
    error.reason == "no_editable_text"
}

/// Whether a structure element's content reference (`MCR`) names one of `forms` as its stream.
// shortcut: the walk is bounded and a tree past the bound counts as naming the form; a (revision) index of the
// tree's `Stm` targets belongs in the session if large tagged files make this read slow.
fn named_by_structure(doc: &Document, forms: &[ObjRef]) -> bool {
    let Some(root) = doc.root().and_then(|r| doc.dict(&Object::Ref(r))).and_then(|c| c.get(b"StructTreeRoot").cloned()) else {
        return false;
    };
    let (mut stack, mut seen, mut budget) = (vec![root], std::collections::HashSet::new(), 200_000usize);
    while let Some(node) = stack.pop() {
        budget -= 1;
        if budget == 0 {
            return true;
        }
        if let Object::Ref(r) = &node
            && !seen.insert(*r)
        {
            continue;
        }
        match &*doc.resolve(&node) {
            Object::Dict(d) => {
                if d.reference(b"Stm").is_some_and(|s| forms.contains(&s)) {
                    return true;
                }
                stack.extend(d.get(b"K").cloned());
            }
            Object::Array(items) => stack.extend(items.iter().cloned()),
            _ => {}
        }
    }
    false
}

fn has_mcid(doc: &Document, res: &Dict, ops: &[Op]) -> bool {
    ops.iter().any(|op| op.is("BDC") && text_edit::tag_properties(doc, res, op).is_some_and(|d| d.contains(b"MCID")))
}

fn trace(doc: &Document, page_no: usize, path: &[usize], quarter: u8, control: Option<&ExecutionControl>) -> Result<Trace, ErrorBody> {
    if (path.is_empty() && quarter == 0) || path.len() > MAX_DEPTH {
        return Err(source());
    }
    let (page, page_data, mut ops, mut res) = page_host(doc, page_no, control)?;
    let crop = page.crop(doc);
    let turn = upright(quarter, crop);
    if path.is_empty() {
        return Ok(Trace { page_no, page, quarter, turn, page_data, levels: vec![], total: Matrix::IDENTITY, form_box: crop, bbox: crop, shown: crop, shaped: false, leaf_res: res, policy: Ok(()) });
    }
    let (mut base, mut levels, mut mcid) = (Matrix::IDENTITY, Vec::<Level>::new(), false);
    let (mut form_box, mut bbox) = ([0.; 4], [0.; 4]);
    let mut seed = Vec::<Op>::new();
    let (mut shown, mut shaped) = (crop, false);
    for &at in path {
        let site = sites(doc, &ops, &res, base, &seed, control)?.into_iter().find(|s| s.at == at).ok_or_else(source)?;
        shown = cut(shown, site.clip);
        shaped |= site.shaped;
        let opened = open(doc, &res, site)?;
        shown = cut(shown, opened.bbox);
        mcid |= has_mcid(doc, &opened.effective, &opened.ops);
        (base, form_box, bbox) = (opened.total, opened.form_box, opened.bbox);
        seed.clone_from(&opened.level.paint);
        (ops, res) = (opened.ops, opened.effective);
        levels.push(opened.level);
    }
    let tagged = doc
        .root()
        .and_then(|r| doc.dict(&Object::Ref(r)))
        .is_some_and(|catalog| catalog.contains(b"StructTreeRoot"));
    let last = levels.len() - 1;
    let policy = levels.iter().enumerate().try_for_each(|(i, l)| {
        l.state.clone()?;
        if l.dict.contains(b"OC") {
            return Err(replaced());
        }
        if tagged && (l.dict.contains(b"StructParent") || l.dict.contains(b"StructParents")) {
            return Err(structure());
        }
        // A form that is not the last has to carry its own resources: the copy names the next one there.
        if [b"Ref".as_slice(), b"OPI", b"F", b"FFilter", b"FDecodeParms"].iter().any(|k| l.dict.contains(k)) || (i < last && l.own_res.is_none()) {
            return Err(source());
        }
        Ok(())
    });
    // Marked content inside the form stays where it is in the copy. Only a structure element that names the form
    // itself (an `MCR` with `/Stm`) would be left pointing at the original.
    let policy = policy.and(if tagged && mcid && (levels.iter().any(|l| l.form.is_none()) || named_by_structure(doc, &levels.iter().filter_map(|l| l.form).collect::<Vec<_>>())) {
        Err(structure())
    } else {
        Ok(())
    });
    Ok(Trace { page_no, page, quarter, turn, page_data, levels, total: base, form_box, bbox, shown, shaped, leaf_res: res, policy })
}

/// A host graphics state or colour space the form's own resources name differently, replayed in the view under
/// a stand-in name: (index in the host's paint, resource kind, stand-in name, the host's entry).
type StandIn = (usize, &'static [u8], Vec<u8>, Object);

fn rebound(doc: &Document, leaf: &Level, own: &Dict) -> Vec<StandIn> {
    let entry = |r: &Dict, kind: &[u8], name: &[u8]| form_copy::sub_dict(doc, r, kind).ok().and_then(|d| d.get(name).cloned());
    let mut out = Vec::new();
    for (i, op) in leaf.paint.iter().enumerate() {
        let Some((kind, name)) = named(op).filter(|(k, _)| *k != b"Pattern".as_slice()) else { continue };
        if let Some(host) = entry(&leaf.host_res, kind, name)
            && entry(own, kind, name).as_ref() != Some(&host)
        {
            out.push((i, kind, format!("DfvHost{i}").into_bytes(), host));
        }
    }
    out
}

/// The host's paint with each stand-in's operator naming it.
fn paint_in_view(leaf: &Level, stand_ins: &[StandIn]) -> Vec<Op> {
    let mut paint = leaf.paint.clone();
    for (i, _, name, _) in stand_ins {
        paint[*i].operands = vec![Object::Name(name.clone())];
    }
    paint
}

/// The form's resources with the stand-ins added.
fn view_resources(doc: &Document, own: &Dict, stand_ins: &[StandIn]) -> Result<Dict, ErrorBody> {
    let mut res = own.clone();
    for (_, kind, name, entry) in stand_ins {
        let mut sub = form_copy::sub_dict(doc, &res, kind).map_err(|_| source())?;
        sub.set(name.clone(), entry.clone());
        res.set(kind.to_vec(), Object::Dict(sub));
    }
    Ok(res)
}

/// The resources an edited view ended with, minus the stand-ins; a kind left as it was keeps its original entry.
fn without_stand_ins(doc: &Document, mut res: Dict, own: &Dict, stand_ins: &[StandIn]) -> Result<Dict, ErrorBody> {
    for (_, kind, name, _) in stand_ins {
        let mut sub = form_copy::sub_dict(doc, &res, kind).map_err(|_| source())?;
        sub.remove(name);
        if form_copy::sub_dict(doc, own, kind).map_err(|_| source())? == sub {
            match own.get(kind) {
                Some(original) => res.set(kind.to_vec(), original.clone()),
                None => drop(res.remove(kind)),
            }
        } else {
            res.set(kind.to_vec(), Object::Dict(sub));
        }
    }
    Ok(res)
}

/// The page-space view of one drawing.
struct View {
    doc: Document,
    prefix: Vec<u8>,
    /// How many operators `prefix` holds.
    prefix_ops: usize,
    content: ObjRef,
    page_dict: Dict,
}

fn view(doc: &Document, t: &Trace) -> Result<View, ErrorBody> {
    let mut head = vec![Op::new("q", vec![]), cm_op(t.placed())];
    let mut stand_ins = vec![];
    if let Some(leaf) = t.levels.last() {
        let b = t.form_box;
        head.extend([
            Op::new("re", [b[0], b[1], b[2] - b[0], b[3] - b[1]].map(real).to_vec()),
            Op::new("W", vec![]),
            Op::new("n", vec![]),
        ]);
        // The form starts in the host's colour and plain graphics state.
        stand_ins = rebound(doc, leaf, &t.leaf_res);
        head.extend(paint_in_view(leaf, &stand_ins));
    }
    let prefix = serialize_ops(&head);
    let mut bytes = prefix.clone();
    bytes.push(b'\n');
    bytes.extend_from_slice(t.levels.last().map_or(&t.page_data, |leaf| &leaf.data));
    bytes.extend_from_slice(b"\nQ");
    let mut v = doc.clone();
    let resources = view_resources(doc, &t.leaf_res, &stand_ins)?;
    let content = v.add(Object::Stream(Stream::flate(Dict::new(), &bytes)));
    v.update_dict(t.page.obj, |d| {
        d.set(b"Contents".to_vec(), Object::Ref(content));
        d.set(b"Resources".to_vec(), Object::Dict(resources));
        // The page's paragraph records describe the page's content, not this view of one drawing.
        drop(d.remove(crate::reflow::KEY));
        if t.quarter != 0 {
            let shown = Object::Array(t.turn.bbox(t.page.crop(doc)).map(real).to_vec());
            d.set(b"MediaBox".to_vec(), shown.clone());
            d.set(b"CropBox".to_vec(), shown);
            d.set(b"Rotate".to_vec(), Object::Int((t.page.rotation(doc) - 90 * i64::from(t.quarter)).rem_euclid(360)));
            // Column records and annotations are in the page's own space; `clear_of_annotations` minds the latter.
            drop(d.remove(crate::flow::MEMORY));
            drop(d.remove(b"Annots"));
        }
    })
    .map_err(|_| source())?;
    let page_dict = pdfcraft_model::pages(&v).into_iter().nth(t.page_no).ok_or_else(source)?.dict;
    Ok(View { doc: v, prefix, prefix_ops: head.len(), content, page_dict })
}

/// The view written and reopened, so that the renderer and the checks read exactly its bytes.
fn reopen(v: &Document) -> Result<Document, ErrorBody> {
    let bytes = pdfcraft_cos::write_incremental(v, &pdfcraft_cos::SaveOptions::default()).map_err(|_| source())?;
    Document::open(Arc::new(bytes)).map_err(|_| source())
}

fn without(dict: &Dict, keys: &[&[u8]]) -> Dict {
    let mut d = dict.clone();
    keys.iter().for_each(|k| drop(d.remove(k)));
    d
}

/// Every operator as (name, operands), except the operands of the `Do` at `skip`.
fn shape(data: &[u8], skip: usize) -> Result<Vec<(Vec<u8>, Vec<Object>)>, ErrorBody> {
    let parsed = pdfcraft_content::parse(data);
    if parsed.skipped != 0 {
        return Err(source());
    }
    Ok(parsed.ops.into_iter().enumerate().map(|(i, o)| (o.op, if i == skip { vec![] } else { o.operands })).collect())
}

/// The drawing as an edit was built on it: the host's content, then the `Do` index, form object and content of each level.
type Bound = Vec<(usize, Option<ObjRef>, [u8; 32])>;

fn bound(t: &Trace) -> Bound {
    let mut out: Bound = vec![(usize::MAX, None, Sha256::digest(&t.page_data).into())];
    out.extend(t.levels.iter().map(|l| (l.at, l.form, Sha256::digest(&l.data).into())));
    out
}

/// The form's body and what the writer drew in page space after the view's frame, from the edited view's content.
/// A writer may wrap the whole view in a `q`/`Q` of its own.
fn split(data: &[u8], ops: &[Op], prefix: &[u8], n: usize) -> Option<(Vec<u8>, Vec<u8>)> {
    let lead = if data.starts_with(prefix) {
        0
    } else if ops.first().is_some_and(|o| o.is("q")) && ops.get(1).is_some_and(|o| data[o.span.start..].starts_with(prefix)) {
        1
    } else {
        return None;
    };
    let mut depth = 1i32;
    let mut close = None;
    for (i, op) in ops.iter().enumerate().skip(lead + n) {
        depth += i32::from(op.is("q")) - i32::from(op.is("Q"));
        if depth == 0 {
            close = Some(i);
            break;
        }
    }
    let close = close?;
    // Whitespace at a content stream's ends means nothing; writers join streams with newlines of their own.
    let body = data[ops.get(lead + n - 1)?.span.end..ops[close].span.start].trim_ascii();
    let mut rest = &ops[close + 1..];
    if lead == 1 {
        rest = rest.get(1..).filter(|_| rest.first().is_some_and(|o| o.is("Q")))?;
    }
    let mut open = 0i32;
    for op in rest {
        open += i32::from(op.is("q")) - i32::from(op.is("Q"));
        if open < 0 {
            return None;
        }
    }
    let tail = match (rest.first(), rest.last()) {
        (Some(first), Some(last)) if open == 0 => data[first.span.start..last.span.end].to_vec(),
        (None, _) => vec![],
        _ => return None,
    };
    Some((body.to_vec(), tail))
}

/// The form's new content: its body, then the page-space `tail` carried inside by the inverse of the drawing's matrix.
fn carried(body: &[u8], inv: Matrix, tail: &[u8]) -> Vec<u8> {
    if tail.is_empty() {
        return body.to_vec();
    }
    let mut out = b"q\n".to_vec();
    out.extend_from_slice(body);
    out.extend_from_slice(b"\nQ\nq\n");
    out.extend(serialize_ops(&[cm_op(inv)]));
    out.push(b'\n');
    out.extend_from_slice(tail);
    out.extend_from_slice(b"\nQ");
    out
}

/// Where the page's annotations stand, in view space.
fn marks(doc: &Document, t: &Trace) -> Vec<[f64; 4]> {
    let Some(annots) = t.page.dict.get(b"Annots").map(|a| doc.resolve(a)) else { return vec![] };
    annots
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| doc.dict(a))
        .filter(|a| a.name(b"Subtype") != Some(b"Popup"))
        .filter_map(|a| numbers::<4>(doc, a.get(b"Rect")?))
        .map(|r| t.turn.bbox(r))
        .collect()
}

/// Refuses a turned edit whose changed lines lie under a link or comment: the view does not carry it along.
/// (Content moved to make room is checked by the mover, see `below::Drawing`.)
fn clear_of_annotations(doc: &Document, t: &Trace, vb: &Document, va: &Document) -> Result<(), ErrorBody> {
    let marks = marks(doc, t);
    if marks.is_empty() {
        return Ok(());
    }
    let (old, new) = (text_edit::source_lines(vb, t.page_no)?, text_edit::source_lines(va, t.page_no)?);
    let same = |a: &TextLine, b: &TextLine| a.text == b.text && a.rect.iter().zip(&b.rect).all(|(x, y)| (x - y).abs() < 0.01);
    let moved = old.iter().filter(|l| !new.iter().any(|n| same(l, n))).chain(new.iter().filter(|l| !old.iter().any(|o| same(l, o))));
    for line in moved {
        if marks.iter().any(|m| m[0] < line.rect[2] && m[2] > line.rect[0] && m[1] < line.rect[3] && m[3] > line.rect[1]) {
            return Err(refused(
                "text_edit_turned_annotation",
                "A link, comment or form field lies on this turned text and would no longer match it; nothing was changed.",
            ));
        }
    }
    Ok(())
}

/// An edit of text inside a form drawing, or of turned text, made on its view by `inner`.
pub(crate) struct Scoped {
    inner: Box<dyn Mutation>,
    page: usize,
    path: Vec<usize>,
    quarter: u8,
    /// The drawing the edit was built on; a commit that finds another one refuses.
    bound: Bound,
    /// The writer's new content is a content stream of its own after the page's (a text insertion).
    separate: bool,
}

impl Scoped {
    /// The after-view of an insertion: the before-view plus the one stream the form's copy carries.
    fn with_tail(&self, vb: &Document, b: &Trace, a: &Trace) -> Result<Document, ErrorBody> {
        let bad = || failure("form_scope", "The inserted text is not the only thing added to the form.");
        let (old, new) = (b.levels.last().ok_or_else(bad)?, a.levels.last().ok_or_else(bad)?);
        let marker = carried(old.data.trim_ascii(), b.placed().invert().ok_or_else(bad)?, b"\0");
        let at = marker.iter().position(|c| *c == 0).ok_or_else(bad)?;
        let tail = new.data.strip_prefix(&marker[..at]).and_then(|d| d.strip_suffix(&marker[at + 1..])).ok_or_else(bad)?;
        let mut d = vb.clone();
        let made = d.add(Object::Stream(Stream::flate(Dict::new(), tail)));
        let page = pdfcraft_model::pages(&d).into_iter().nth(self.page).ok_or_else(bad)?;
        let resources = view_resources(&d, &a.leaf_res, &rebound(&d, new, &a.leaf_res))?;
        let was = page.dict.get(b"Contents").cloned().ok_or_else(bad)?;
        let mut list = match &*d.resolve(&was) {
            Object::Array(items) => items.clone(),
            _ => vec![was.clone()],
        };
        list.push(Object::Ref(made));
        d.update_dict(page.obj, |p| {
            p.set(b"Contents".to_vec(), Object::Array(list));
            p.set(b"Resources".to_vec(), Object::Dict(resources));
        })
        .map_err(|_| bad())?;
        reopen(&d)
    }
}

impl Mutation for Scoped {
    fn label(&self) -> &str {
        self.inner.label()
    }

    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        let t = trace(doc, self.page, &self.path, self.quarter, control)?;
        t.policy.clone()?;
        if bound(&t) != self.bound {
            return Err(changed());
        }
        let view = view(doc, &t)?;
        let mut v = view.doc;
        let Some(mut staged) = self.inner.apply(&mut v, control)? else {
            return Ok(None);
        };
        // A paragraph id the block writer made names a record of the view, which the page does not keep:
        // the paragraph describes itself instead, as the row writer's do.
        if let Some(id) = staged.fields.get("block_id").and_then(Value::as_str) {
            let own = crate::reflow::read(&v, self.page, id, "")?;
            staged.fields.insert("flow".into(), own);
            staged.fields.insert("block_id".into(), Value::Null);
        }
        let unread = || failure("form_scope", "The edited form could not be read back from its view.");
        let edited = pdfcraft_model::pages(&v).into_iter().nth(self.page).ok_or_else(unread)?;
        // The row writer remembers paragraph columns in the page dictionary; a view's page is not kept.
        let keep = [b"Contents".as_slice(), b"Resources", crate::flow::MEMORY, crate::reflow::KEY];
        if !form_copy::same_dict(&without(&edited.dict, &keep), &without(&view.page_dict, &keep)) {
            return Err(unread());
        }
        let pieces = text_edit::pieces(&v, &edited, control)?;
        let parsed = pieces.parse();
        if parsed.skipped != 0 {
            return Err(unread());
        }
        let (body, tail) = split(pieces.data(), &parsed.ops, &view.prefix, view.prefix_ops).ok_or_else(unread)?;
        let resources = edited.dict.get(b"Resources").and_then(|r| v.dict(r)).unwrap_or_default();
        let stand_ins = t.levels.last().map(|leaf| rebound(doc, leaf, &t.leaf_res)).unwrap_or_default();
        let resources = without_stand_ins(&v, resources, &t.leaf_res, &stand_ins)?;
        let mut content = carried(&body, t.placed().invert().ok_or_else(unread)?, &tail);
        // What the page keeps as it was: the writers' memory and records described the view, and so did its box.
        let raw = doc.get(t.page.obj);
        let raw = raw.as_dict().ok_or_else(unread)?;
        let restore = |d: &mut Dict| {
            for key in [crate::flow::MEMORY, crate::reflow::KEY, b"MediaBox", b"CropBox", b"Rotate", b"Annots"] {
                match raw.get(key) {
                    Some(old) => d.set(key.to_vec(), old.clone()),
                    None => drop(d.remove(key)),
                }
            }
        };
        if t.levels.is_empty() {
            v.set(view.content, Object::Stream(Stream::flate(Dict::new(), &content)));
            v.update_dict(t.page.obj, |d| {
                match raw.get(b"Resources") {
                    Some(own) if resources == t.leaf_res => d.set(b"Resources".to_vec(), own.clone()),
                    None if resources == t.leaf_res => drop(d.remove(b"Resources")),
                    _ => d.set(b"Resources".to_vec(), Object::Dict(resources.clone())),
                }
                d.set(b"Contents".to_vec(), Object::Ref(view.content));
                restore(d);
            })
            .map_err(|_| unread())?;
        }
        // The copy of each form, from the edited one outwards: the host names it and draws it in place of the original.
        let mut dict = t.levels.last().map(|leaf| leaf.dict.clone()).unwrap_or_default();
        if resources != t.leaf_res {
            dict.set(b"Resources".to_vec(), Object::Dict(resources));
        }
        for i in (0..t.levels.len()).rev() {
            let mut host_res = t.levels[i].host_res.clone();
            let copy = form_copy::add_copy(&mut v, &mut host_res, dict.clone(), &content).map_err(|_| unread())?;
            let draw = serialize_ops(&[Op::new("Do", vec![Object::Name(copy.0)])]);
            let mut host = if i == 0 { t.page_data.clone() } else { t.levels[i - 1].data.clone() };
            host.splice(t.levels[i].span.clone(), draw).for_each(drop);
            if i == 0 {
                // The view's own content object becomes the page's new content.
                v.set(view.content, Object::Stream(Stream::flate(Dict::new(), &host)));
                v.update_dict(t.page.obj, |d| {
                    d.set(b"Contents".to_vec(), Object::Ref(view.content));
                    d.set(b"Resources".to_vec(), Object::Dict(host_res));
                    restore(d);
                })
                .map_err(|_| unread())?;
            } else {
                dict = t.levels[i - 1].dict.clone();
                dict.set(b"Resources".to_vec(), Object::Dict(host_res));
                content = host;
            }
        }
        staged.allowed.objects.insert(t.page.obj.num);
        staged.allowed.new_objects = true;
        staged.allowed.pages.insert(self.page);
        staged.fields.insert("form".into(), json!({"depth": t.levels.len()}));
        *doc = v;
        Ok(Some(staged))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = |m: &str| failure("form_scope", m);
        let (b, a) = (trace(before, self.page, &self.path, self.quarter, None)?, trace(after, self.page, &self.path, self.quarter, None)?);
        if bound(&b) != self.bound {
            return Err(changed());
        }
        let last = b.levels.len().saturating_sub(1);
        let dropped = [b"Contents".as_slice(), b"Resources"];
        if a.levels.len() != b.levels.len() || !form_copy::same_dict(&without(&a.page.dict, &dropped), &without(&b.page.dict, &dropped)) {
            return Err(bad("The page changed beyond the drawing of the selected form."));
        }
        // Each host differs from before only by one `Do` naming a fresh copy and one added resource entry.
        for (i, (x, y)) in a.levels.iter().zip(&b.levels).enumerate() {
            let (host_a, host_b) = if i == 0 { (&a.page_data, &b.page_data) } else { (&a.levels[i - 1].data, &b.levels[i - 1].data) };
            let (xo_a, xo_b) = (form_copy::sub_dict(after, &x.host_res, b"XObject"), form_copy::sub_dict(before, &y.host_res, b"XObject"));
            let (Ok(mut xo_a), Ok(xo_b)) = (xo_a, xo_b) else {
                return Err(bad("The resources of the selected form's host could not be read."));
            };
            xo_a.remove(&x.name);
            let rest = |d: &Dict| without(d, &[b"XObject".as_slice()]);
            if x.name == y.name
                || xo_b.get(&x.name).is_some()
                || x.at != y.at
                || shape(host_a, x.at)? != shape(host_b, y.at)?
                || !form_copy::same_dict(&xo_a, &xo_b)
                || !form_copy::same_dict(&rest(&x.host_res), &rest(&y.host_res))
                || (i < last && !form_copy::same_dict(&without(&x.dict, &FORM_KEYS), &without(&y.dict, &FORM_KEYS)))
            {
                return Err(bad("The selected form's host changed beyond repointing one drawing to its copy."));
            }
        }
        if let (Some(x), Some(y)) = (a.levels.last(), b.levels.last())
            && !form_copy::same_dict(&without(&x.dict, &FORM_KEYS), &without(&y.dict, &FORM_KEYS))
        {
            return Err(bad("The copied form lost or gained dictionary entries."));
        }
        let vb = reopen(&view(before, &b)?.doc)?;
        let va = if self.separate { self.with_tail(&vb, &b, &a)? } else { reopen(&view(after, &a)?.doc)? };
        // Tags, optional-content groups, images, clips and graphics states inside the form keep their order.
        text_edit::wrappers_kept(&vb, &va, self.page)?;
        if self.quarter != 0 {
            clear_of_annotations(before, &b, &vb, &va)?;
        }
        // The form (or the page) clips what it draws: no more text may lie outside its box than did before.
        let area = b.turn.bbox(b.shown);
        let outside = |d: &Document| -> Result<usize, ErrorBody> {
            let lines = text_edit::source_lines(d, self.page)?;
            Ok(lines.iter().filter(|l| l.rect[0] < area[0] - 1. || l.rect[1] < area[1] - 1. || l.rect[2] > area[2] + 1. || l.rect[3] > area[3] + 1.).count())
        };
        if outside(&va)? > outside(&vb)? {
            return Err(refused(
                "form_bounds",
                "The text would reach outside the area this page or form shows, where it would be cut off; nothing was changed.",
            ));
        }
        self.inner.check(&vb, &va)?;
        let page = pdfcraft_model::pages(before).into_iter().nth(self.page).ok_or_else(|| bad("No such page."))?;
        text_edit::pixel_guard(before, after, self.page, crate::overlay::displayed_box(&page, before, b.bbox)?)
    }
}

/// The drawings that hold text and lie under the command's point or selection, topmost first.
fn under(doc: &Document, command: &Map<String, Value>, control: Option<&ExecutionControl>) -> Result<Vec<Candidate>, ErrorBody> {
    let page_no = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(source)?;
    let page = pdfcraft_model::pages(doc).into_iter().nth(page_no).ok_or_else(source)?;
    let coordinate = |k: &str| command.get(k).and_then(Value::as_f64);
    let rects: Vec<[f64; 4]> = command
        .get("rects")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(|r| r.as_array().and_then(|r| <[f64; 4]>::try_from(r.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).ok())).collect())
        .unwrap_or_default();
    let mut list = candidates(doc, page_no, control)?;
    list.retain(|c| {
        let Ok(shown) = crate::overlay::displayed_box(&page, doc, c.bbox) else { return false };
        let at = coordinate("x").zip(coordinate("y")).is_none_or(|(x, y)| x >= shown[0] && x <= shown[2] && y >= shown[1] && y <= shown[3]);
        let hit = rects.is_empty() || rects.iter().any(|r| r[0] < shown[2] && r[2] > shown[0] && r[1] < shown[3] && r[3] > shown[1]);
        at && hit
    });
    list.reverse();
    Ok(list)
}

/// Where `in_forms` found the text: the drawing's path, the quarter turns of the view and what it was built on.
struct Place {
    path: Vec<usize>,
    quarter: u8,
    bound: Bound,
    drawing: Drawing,
}
impl Place {
    fn scoped(self, inner: Box<dyn Mutation>, page: usize) -> Box<dyn Mutation> {
        Box::new(Scoped { inner, page, path: self.path, quarter: self.quarter, bound: self.bound, separate: false })
    }
}

/// Runs `read` on the view of each form drawing under the command, then on turned views of the page's own text
/// (first, when the page itself said its text there is turned: `on_page`), until one finds the text.
/// Its result is returned with its place, once that drawing may be edited.
fn in_forms<T>(
    doc: &Document,
    command: &Map<String, Value>,
    on_page: bool,
    control: Option<&ExecutionControl>,
    mut read: impl FnMut(&Document, &PageText) -> Result<T, ErrorBody>,
) -> Result<Option<(T, Place)>, ErrorBody> {
    let page_no = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(source)?;
    // A page whose forms cannot be read at all simply has no form text to offer.
    let mut list: Vec<Vec<usize>> = match under(doc, command, control) {
        Ok(list) => list.into_iter().map(|c| c.path).collect(),
        Err(_) => {
            checkpoint(control)?;
            vec![]
        }
    };
    list.insert(if on_page { 0 } else { list.len() }, vec![]);
    let turns = |d: &Document| -> Result<Vec<u8>, ErrorBody> {
        let page = pdfcraft_model::pages(d).into_iter().nth(page_no).ok_or_else(source)?;
        // Content the matrix reader cannot follow has no turned text to offer.
        let found = text_edit::quarter_turns(d, &page, control);
        checkpoint(control)?;
        Ok(found.unwrap_or_default().into_iter().collect())
    };
    let mut named = None;
    // shortcut: every call parses the page's forms again and builds a view per form under the point; a
    // (revision, page) cache of `candidates` belongs in the session once a cheap keyed cache exists there.
    for path in list {
        let mut quarters = if path.is_empty() { turns(doc)? } else { vec![0] };
        let mut next = 0;
        while let Some(&quarter) = quarters.get(next) {
            next += 1;
            checkpoint(control)?;
            let Ok(t) = trace(doc, page_no, &path, quarter, control) else { continue };
            let Ok(opened) = view(doc, &t).and_then(|v| reopen(&v.doc)) else { continue };
            let layer = crate::render::extract_text(&opened, &mut None, page_no, control)?;
            match read(&opened, &layer) {
                Ok(found) => {
                    t.policy.clone()?;
                    let drawing = Drawing { area: t.turn.bbox(t.shown), shaped: t.shaped, marks: marks(doc, &t) };
                    return Ok(Some((found, Place { path, quarter, bound: bound(&t), drawing })));
                }
                Err(error) if absent(&error) || turned(&error) => {
                    if quarter == 0 {
                        quarters.extend(turns(&opened)?);
                    }
                    if turned(&error) {
                        named.get_or_insert(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }
    named.map_or(Ok(None), Err)
}

/// `text.replace`, `text.style` and `list.remove_marker`: on the page's own text, else on a form's.
pub(crate) fn text_mutation(
    doc: &Document,
    command: &Map<String, Value>,
    layer: &PageText,
    control: Option<&ExecutionControl>,
) -> Result<Box<dyn Mutation>, ErrorBody> {
    let parse = |d: &Document, l: &PageText| -> Result<Box<dyn Mutation>, ErrorBody> {
        Ok(if text_edit::is_character_style(command) {
            Box::new(CharMutation::parse(d, command, l, control)?)
        } else {
            Box::new(TextMutation::parse(d, command, l, control)?)
        })
    };
    match parse(doc, layer) {
        Err(error) if absent(&error) || turned(&error) => {
            let page = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(source)?;
            match in_forms(doc, command, turned(&error), control, parse)? {
                Some((inner, place)) => Ok(place.scoped(inner, page)),
                None => Err(error),
            }
        }
        other => other,
    }
}

/// Whether the text at the command's point is on `layer`'s page (`Ok`), or there is none (`no_editable_text`).
fn text_here(d: &Document, layer: &PageText, command: &Map<String, Value>, control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    let mut probe = command.clone();
    probe.insert("kind".into(), json!("text.replace"));
    probe.insert("new_text".into(), json!(""));
    TextMutation::parse(d, &probe, layer, control).map(drop)
}

/// A paragraph edit made on a form's text, with what the preview needs of the paragraph before it.
pub(crate) struct Reflow {
    pub mutation: Box<dyn Mutation>,
    pub old: Value,
    pub old_box: [f64; 4],
}

/// `text.reflow` and its preview for a paragraph drawn by a form, once the page's own `page_error` shows the
/// page edits nothing there. Either writer may own the paragraph; the block writer's record belongs to the view
/// and is dropped (see `ParagraphMutation::in_form`). The paragraph grows only inside what the drawing shows: a
/// form's box or clip is never enlarged, since that could show what it clips away, so growth past it is
/// `form_bounds`. With the user's consent the form's own content below the paragraph moves down inside the copy
/// (`below::Moving` on the view); nothing moves on to a next page.
// shortcut: no "make room below" for turned text of the page itself (an empty path): its view is the whole turned
// page, whose margins, links and targets the mover would have to read turned; upgrade when users ask for it.
pub(crate) fn reflow(
    doc: &Document,
    command: &Map<String, Value>,
    layer: &PageText,
    control: Option<&ExecutionControl>,
    preview: bool,
    page_error: ErrorBody,
) -> Result<Reflow, ErrorBody> {
    // Text of the page itself at the point wins, and so does its refusal.
    let on_page = match text_here(doc, layer, command, control) {
        Err(e) if absent(&e) || turned(&e) => turned(&e),
        _ => return Err(page_error),
    };
    let page = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(source)?;
    let (x, y) = command.get("x").and_then(Value::as_f64).zip(command.get("y").and_then(Value::as_f64)).ok_or_else(source)?;
    let found = in_forms(doc, command, on_page, control, |d, l| {
        text_here(d, l, command, control)?;
        let old = crate::reflow::describe(d, page, x, y, control)?;
        let edit = crate::reflow::Rewrite::parse(d, command, control, false)?.in_form();
        let edit = if preview { edit.for_preview() } else { edit };
        let old_box = edit.old_box(d)?;
        Ok((old, edit, old_box))
    })?;
    let Some(((old, edit, old_box), place)) = found else {
        return Err(page_error);
    };
    let edit: Box<dyn Mutation> = if place.path.is_empty() {
        Box::new(edit)
    } else {
        Box::new(Moving::within(edit, command, preview, place.drawing.clone())?)
    };
    Ok(Reflow { mutation: place.scoped(edit, page), old, old_box })
}

/// `text.insert` into a form: only when the chosen font exists in exactly one form drawing under the point and
/// not on the page, so that the text cannot be drawn anywhere else. Anything less clear inserts on the page.
pub(crate) fn insert(doc: &Document, command: &Map<String, Value>, control: Option<&ExecutionControl>) -> Result<Option<Box<dyn Mutation>>, ErrorBody> {
    let Some(font) = command.get("font").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(page_no) = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()) else {
        return Ok(None);
    };
    let Some(page) = pdfcraft_model::pages(doc).into_iter().nth(page_no) else {
        return Ok(None);
    };
    let has_font = |res: &Dict| form_copy::sub_dict(doc, res, b"Font").is_ok_and(|fonts| fonts.contains(font.as_bytes()));
    if has_font(&page.dict.get(b"Resources").and_then(|r| doc.dict(r)).unwrap_or_default()) {
        return Ok(None);
    }
    let Ok(list) = under(doc, command, control) else {
        return Ok(None);
    };
    let mut holding = Vec::new();
    for candidate in list {
        checkpoint(control)?;
        if let Ok(t) = trace(doc, page_no, &candidate.path, 0, control)
            && has_font(&t.leaf_res)
        {
            holding.push((candidate.path, t));
        }
    }
    let [(path, t)] = holding.as_slice() else {
        return Ok(None);
    };
    t.policy.clone()?;
    let inner = Box::new(crate::insert_text::InsertText::parse(doc, command)?);
    Ok(Some(Box::new(Scoped { inner, page: page_no, path: path.clone(), quarter: 0, bound: bound(t), separate: true })))
}

/// `probe_text` for text in a form: the page's own answer when it holds none.
pub(crate) fn probe(
    doc: &Document,
    params: &Map<String, Value>,
    geo: &str,
    font_version: &str,
    on_page: bool,
    control: Option<&ExecutionControl>,
) -> Result<Option<Value>, ErrorBody> {
    let page = params.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(source)?;
    let found = in_forms(doc, params, on_page, control, |d, l| {
        let mut info = text_edit::probe(d, params, l, geo, font_version, control)?;
        if info["found"] == json!(false) {
            return Err(refused("no_editable_text", "No editable source text was found at that selection."));
        }
        // The paragraph as the rows writer reads it: the block writer's records are the page's.
        info["paragraph"] = Value::Null;
        info["paragraph_refused"] = json!("This native profile edits one source line without paragraph reflow.");
        if let Some((x, y)) = params.get("x").and_then(Value::as_f64).zip(params.get("y").and_then(Value::as_f64)) {
            match crate::reflow::describe(d, page, x, y, control) {
                Ok(paragraph) => {
                    info["paragraph"] = paragraph;
                    info["paragraph_refused"] = json!("");
                }
                Err(error) if error.reason.starts_with("paragraph_") => info["paragraph_refused"] = json!(error.message),
                Err(_) => {}
            }
        }
        Ok(info)
    })?;
    Ok(found.map(|(mut info, place)| {
        if !place.path.is_empty() {
            info["form"] = json!(place.path.len());
        }
        info
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::ObjRef;

    const FORM: &str = "BT /F1 12 Tf 10 20 Td (aaaa bbbb) Tj ET";

    /// A 400x300 page drawing `Fm` (object 5, holding `form`) as `content` says.
    fn pdf(content: &str, form: &str, tagged: bool) -> Document {
        let root = if tagged { "/StructTreeRoot << /Type /StructTreeRoot >>" } else { "" };
        pdf_with(content, form, root, "", "", "")
    }

    /// As [`pdf`], with extra entries for the catalog, the page's resources, the form's resources and the form's dictionary.
    fn pdf_with(content: &str, form: &str, root: &str, page_res: &str, form_res: &str, form_dict: &str) -> Document {
        let widths = "500 ".repeat(256);
        let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>");
        let root = format!("<< /Type /Catalog /Pages 2 0 R {root} >>");
        let stream = |dict: &str, body: &str| format!("<< {dict} /Length {} >>\nstream\n{body}\nendstream", body.len()).into_bytes();
        let objects: Vec<Vec<u8>> = vec![
            root.as_bytes().to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /XObject << /Fm 5 0 R >> {page_res} >> /Contents 4 0 R >>").into_bytes(),
            stream("", content),
            stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 200 60] {form_dict} /Resources << /Font << /F1 {font} >> {form_res} >>"), form),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![];
        for (n, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", n + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        Document::open(Arc::new(out)).unwrap()
    }

    /// `text.replace` on the text under the displayed point, staged, reopened and checked.
    fn replace(doc: &Document, x: f64, y: f64, text: &str) -> Result<Document, ErrorBody> {
        let command = json!({"kind": "text.replace", "page": 0, "x": x, "y": y, "new_text": text});
        let layer = crate::render::extract_text(doc, &mut None, 0, None).unwrap();
        let mutation = text_mutation(doc, command.as_object().unwrap(), &layer, None)?;
        let mut staged = doc.clone();
        mutation.apply(&mut staged, None)?.expect("a change");
        let after = reopen(&staged)?;
        mutation.check(doc, &after)?;
        Ok(after)
    }

    /// The form's text sits at page (30, 220) once drawn at (20, 200): displayed y is 300 - 220.
    const ONCE: &str = "q 1 0 0 1 20 200 cm /Fm Do Q";

    #[test]
    fn a_form_drawn_once_is_edited_through_its_own_copy() {
        let doc = pdf(ONCE, FORM, false);
        let after = replace(&doc, 40., 77., "cccc dddd").unwrap();
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        let page = pdfcraft_model::pages(&after).remove(0);
        let content = String::from_utf8_lossy(text_edit::pieces(&after, &page, None).unwrap().data()).into_owned();
        assert!(content.contains("DfvForm") && !content.contains("/Fm Do"), "{content}");
        // Read back through the same view the edit was made on.
        let seen = reopen(&view(&after, &trace(&after, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap();
        assert_eq!(text_edit::source_lines(&seen, 0).unwrap()[0].text, "cccc dddd");
    }

    #[test]
    fn only_the_selected_drawing_of_a_shared_form_changes() {
        let doc = pdf("q 1 0 0 1 20 200 cm /Fm Do Q q 1 0 0 1 20 100 cm /Fm Do Q", FORM, false);
        let after = replace(&doc, 40., 77., "cccc dddd").unwrap();
        let page = pdfcraft_model::pages(&after).remove(0);
        let content = String::from_utf8_lossy(text_edit::pieces(&after, &page, None).unwrap().data()).into_owned();
        // The first drawing names the copy, the second still draws the original.
        assert_eq!(content.matches("DfvForm").count(), 1, "{content}");
        assert_eq!(content.matches("/Fm Do").count(), 1, "{content}");
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
    }

    const MARKED: &str = "/P << /MCID 0 >> BDC BT /F1 12 Tf 10 20 Td (aaaa bbbb) Tj ET EMC";

    #[test]
    fn marked_content_in_a_tagged_form_keeps_its_tag_in_the_copy() {
        let doc = pdf(ONCE, MARKED, true);
        let after = replace(&doc, 40., 77., "cccc dddd").unwrap();
        let seen = reopen(&view(&after, &trace(&after, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap();
        assert_eq!(text_edit::source_lines(&seen, 0).unwrap()[0].text, "cccc dddd");
        let copy = trace(&after, 0, &[2], 0, None).unwrap();
        let body = String::from_utf8_lossy(&copy.levels[0].data).into_owned();
        assert!(body.contains("BDC") && body.contains("/MCID 0") && body.trim_end().ends_with("EMC"), "{body}");
    }

    #[test]
    fn a_form_the_structure_names_or_numbers_is_refused_by_name() {
        let named = "/StructTreeRoot << /Type /StructTreeRoot /K << /Type /MCR /Pg 3 0 R /MCID 0 /Stm 5 0 R >> >>";
        let doc = pdf_with(ONCE, MARKED, named, "", "", "");
        assert_eq!(replace(&doc, 40., 77., "cccc").err().unwrap().reason, "structure_unsupported");
        let numbered = pdf_with(ONCE, MARKED, "/StructTreeRoot << /Type /StructTreeRoot >>", "", "", "/StructParents 0");
        assert_eq!(replace(&numbered, 40., 77., "cccc").err().unwrap().reason, "structure_unsupported");
    }

    #[test]
    fn a_graphics_state_the_form_names_differently_is_replayed_for_the_edit() {
        // The host's /GS0 is not the form's own /GS0: the view replays the host's under a stand-in name.
        let doc = pdf_with(
            "/GS0 gs 1 0 0 1 20 200 cm /Fm Do",
            FORM,
            "",
            "/ExtGState << /GS0 << /Type /ExtGState /ca 0.5 >> >>",
            "/ExtGState << /GS0 << /Type /ExtGState /ca 1 >> >>",
            "",
        );
        let after = replace(&doc, 40., 77., "cccc dddd").unwrap();
        let copy = trace(&after, 0, &[2], 0, None).unwrap();
        let res = copy.levels[0].host_res.clone();
        // The page keeps its own graphics state and the copy keeps the form's: no stand-in leaked into either.
        let gs = form_copy::sub_dict(&after, &res, b"ExtGState").unwrap();
        assert!(gs.contains(b"GS0") && gs.len() == 1, "{gs:?}");
        let own = form_copy::sub_dict(&after, &copy.leaf_res, b"ExtGState").unwrap();
        assert!(own.contains(b"GS0") && own.len() == 1, "{own:?}");
    }

    #[test]
    fn inherited_text_state_is_refused_by_name() {
        let doc = pdf("2 Tc 1 0 0 1 20 200 cm /Fm Do", FORM, false);
        assert_eq!(replace(&doc, 40., 77., "cccc").err().unwrap().reason, "form_state_unsupported");
    }

    /// The lines of the drawing at `path`, read on its upright view.
    fn upright_lines(doc: &Document, path: &[usize], quarter: u8) -> Vec<String> {
        let seen = reopen(&view(doc, &trace(doc, 0, path, quarter, None).unwrap()).unwrap().doc).unwrap();
        text_edit::source_lines(&seen, 0).unwrap().into_iter().map(|l| l.text).collect()
    }

    #[test]
    fn a_form_drawn_at_a_quarter_turn_is_edited_and_edited_again() {
        // The text starts at page (180, 110) and runs up: its middle is displayed near (177, 165).
        let doc = pdf("0 1 -1 0 200 100 cm /Fm Do", FORM, false);
        let after = replace(&doc, 177., 165., "cccc dddd").unwrap();
        let again = replace(&after, 177., 165., "eeee").unwrap();
        assert_eq!(upright_lines(&after, &[1], 1), ["cccc dddd"]);
        assert_eq!(upright_lines(&again, &[1], 1), ["eeee"]);
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
    }

    #[test]
    fn a_form_at_another_angle_or_mirrored_stays_refused() {
        for (matrix, x, y) in [("0.8 0.6 -0.6 0.8 100 100", 116., 159.), ("0 1 1 0 100 100", 123., 163.)] {
            let doc = pdf(&format!("{matrix} cm /Fm Do"), FORM, false);
            assert!(replace(&doc, x, y, "cccc").is_err(), "{matrix}");
        }
    }

    /// A page drawing one upright line and one turned by `matrix`, with extra page entries.
    fn turned_page(matrix: &str, extra: &str) -> Document {
        let widths = "500 ".repeat(256);
        let font = format!("/Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >>");
        let content = format!("BT /F1 12 Tf 1 0 0 1 20 20 Tm (upright line) Tj ET BT /F1 12 Tf {matrix} Tm (aaaa bbbb) Tj ET");
        let mut doc = pdf_with(&content, FORM, "", &font, "", "");
        let page = pdfcraft_model::pages(&doc).remove(0).obj;
        let made = pdfcraft_content::parse(format!("{extra} x").as_bytes()).ops.remove(0).operands;
        doc.update_dict(page, |d| for pair in made.chunks_exact(2) {
            if let Object::Name(key) = &pair[0] { d.set(key.clone(), pair[1].clone()); }
        }).unwrap();
        reopen(&doc).unwrap()
    }

    #[test]
    fn turned_page_text_is_edited_in_place_for_every_quarter_and_page_rotation() {
        // Each middle is in page space, 27 points along the text and 3 above its baseline.
        for (matrix, quarter, middle) in [("0 1 -1 0 200 150", 1, [197., 177.]), ("-1 0 0 -1 200 150", 2, [173., 147.]), ("0 -1 1 0 200 150", 3, [203., 123.])] {
            for rotate in [0, 90, 180, 270] {
                let doc = turned_page(matrix, &format!("/Rotate {rotate} /CropBox [10 10 390 290]"));
                let page = pdfcraft_model::pages(&doc).remove(0);
                let at = crate::overlay::displayed_box(&page, &doc, [middle[0], middle[1], middle[0], middle[1]]).unwrap();
                let after = replace(&doc, at[0], at[1], "cccc dddd").unwrap_or_else(|e| panic!("{matrix} {rotate}: {e:?}"));
                let after = replace(&after, at[0], at[1], "eeee").unwrap_or_else(|e| panic!("{matrix} {rotate} again: {e:?}"));
                assert!(upright_lines(&after, &[], quarter).contains(&"eeee".to_owned()), "{matrix} {rotate}");
                assert_eq!(text_edit::source_lines(&after, 0).unwrap().iter().filter(|l| l.text == "upright line").count(), 1);
                let now = pdfcraft_model::pages(&after).remove(0);
                let keys: &[&[u8]] = &[b"Contents", b"Resources"];
                assert!(form_copy::same_dict(&without(&now.dict, keys), &without(&page.dict, keys)), "{matrix} {rotate}");
            }
        }
    }

    #[test]
    fn turned_text_under_a_link_is_refused_and_one_beside_it_is_not() {
        let link = |rect: &str| turned_page("0 1 -1 0 200 150", &format!("/Annots [<< /Type /Annot /Subtype /Link /Rect [{rect}] >>]"));
        assert_eq!(replace(&link("185 150 205 210"), 197., 123., "cccc").err().unwrap().reason, "text_edit_turned_annotation");
        assert!(replace(&link("300 150 320 210"), 197., 123., "cccc").is_ok());
    }

    /// `text.reflow` on the text under the displayed point, staged, reopened and checked.
    fn reflow(doc: &Document, x: f64, y: f64, text: &str) -> Result<Document, ErrorBody> {
        reflow_with(doc, x, y, text, false)
    }

    /// As [`reflow`], with or without consent to move what is below.
    fn reflow_with(doc: &Document, x: f64, y: f64, text: &str, move_below: bool) -> Result<Document, ErrorBody> {
        let command = json!({"kind": "text.reflow", "page": 0, "x": x, "y": y, "new_text": text, "allow_growth": true, "allow_move_below": move_below});
        let layer = crate::render::extract_text(doc, &mut None, 0, None).unwrap();
        let made = super::reflow(doc, command.as_object().unwrap(), &layer, None, false, refused("page_refused", "the page"))?;
        let mut staged = doc.clone();
        made.mutation.apply(&mut staged, None)?.expect("a change");
        let after = reopen(&staged)?;
        made.mutation.check(doc, &after)?;
        Ok(after)
    }

    /// `text.insert` of `text` in font `F1` at the displayed point, staged, reopened and checked.
    fn insert(doc: &Document, font: &str, x: f64, y: f64, text: &str) -> Result<Option<Document>, ErrorBody> {
        let command = json!({"kind": "text.insert", "page": 0, "x": x, "y": y, "text": text, "font": font, "font_size": 10});
        let Some(mutation) = super::insert(doc, command.as_object().unwrap(), None)? else {
            return Ok(None);
        };
        let mut staged = doc.clone();
        mutation.apply(&mut staged, None)?.expect("a change");
        let after = reopen(&staged)?;
        mutation.check(doc, &after)?;
        Ok(Some(after))
    }

    #[test]
    fn a_paragraph_in_a_form_is_rewritten_by_its_rows_in_the_copy() {
        // Three words or more on a row: a row of two is a label, which the rows writer leaves to the line editor.
        let doc = pdf(ONCE, "BT /F1 12 Tf 10 20 Td (aaaa bbbb cccc dddd) Tj ET", false);
        let described = crate::reflow::describe(&reopen(&view(&doc, &trace(&doc, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap(), 0, 40., 77., None).unwrap();
        assert!(described["block_id"].is_null());
        let after = reflow(&doc, 40., 77., "cccc dddd eeee ffff").unwrap();
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        let seen = reopen(&view(&after, &trace(&after, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap();
        assert_eq!(text_edit::source_lines(&seen, 0).unwrap()[0].text, "cccc dddd eeee ffff");
    }

    /// Four rows set with word gaps (a pdfTeX paragraph), which only the block writer refills.
    const KERNED: &str = "BT /F1 12 Tf 10 48 Td [(aaaa) -625 (aaaa) -625 (aaaa) -625 (aaaa) -625 (aaaa)] TJ 0 -14 Td \
        [(bbbbb) -833 (bbbbb) -833 (bbbbb) -833 (bbbbb)] TJ 0 -14 Td [(cccc) -625 (cccc) -625 (cccc) -625 (cccc) -625 (cccc)] TJ 0 -14 Td \
        [(dddd) -625 (eeee)] TJ ET";
    const KERNED_TEXT: &str = "aaaa aaaa aaaa aaaa aaaa bbbbb bbbbb bbbbb bbbbb cccc cccc cccc cccc cccc dddd";

    #[test]
    fn a_kerned_paragraph_in_a_form_is_refilled_by_the_block_writer_without_a_page_record() {
        let doc = pdf(ONCE, KERNED, false);
        let after = reflow(&doc, 60., 49., &format!("{KERNED_TEXT} ffff")).unwrap();
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        let seen = reopen(&view(&after, &trace(&after, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap();
        let last = text_edit::source_lines(&seen, 0).unwrap().into_iter().map(|l| l.text).last().unwrap();
        assert_eq!(last, "dddd ffff");
        // Set with word gaps again, not with typed spaces.
        let copy = String::from_utf8_lossy(&trace(&after, 0, &[2], 0, None).unwrap().levels[0].data).into_owned();
        assert!(copy.contains("TJ"), "{copy}");
        // The page holds no paragraph record: it describes a view, which the page does not keep.
        let page = pdfcraft_model::pages(&after).remove(0);
        assert!(!page.dict.contains(crate::reflow::KEY));
    }

    #[test]
    fn a_form_paragraph_the_block_writer_sets_describes_itself_for_the_preview() {
        let doc = pdf(ONCE, KERNED, false);
        let command = json!({"kind": "text.reflow", "page": 0, "x": 60., "y": 49., "new_text": format!("{KERNED_TEXT} ffff"), "allow_growth": true});
        let layer = crate::render::extract_text(&doc, &mut None, 0, None).unwrap();
        let made = super::reflow(&doc, command.as_object().unwrap(), &layer, None, true, refused("page_refused", "the page")).unwrap();
        let fields = made.mutation.apply(&mut doc.clone(), None).unwrap().unwrap().fields;
        assert!(fields["block_id"].is_null());
        assert_eq!((&fields["flow"]["valid"], fields["flow"]["box"].as_array().map(Vec::len)), (&json!(true), Some(4)), "{fields:?}");
    }

    #[test]
    fn a_paragraph_that_grows_past_the_forms_box_is_refused_by_name() {
        let doc = pdf(ONCE, KERNED, false);
        let longer = format!("{KERNED_TEXT} eeee {}", "ffff ".repeat(30));
        // The writer refuses rows its own view clips, else the form's box check does: both by name.
        let reason = reflow(&doc, 60., 49., longer.trim()).err().unwrap().reason;
        assert!(["text_edit_clip_text", "form_bounds"].contains(&&*reason), "{reason}");
    }

    #[test]
    fn text_is_inserted_into_a_copy_of_the_form_that_holds_the_font() {
        let doc = pdf(ONCE, FORM, false);
        let after = insert(&doc, "F1", 100., 45., "new words").unwrap().expect("inserted in the form");
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        let page = pdfcraft_model::pages(&after).remove(0);
        let content = String::from_utf8_lossy(text_edit::pieces(&after, &page, None).unwrap().data()).into_owned();
        assert!(content.contains("DfvForm") && !content.contains("/Fm Do"), "{content}");
        let seen = reopen(&view(&after, &trace(&after, 0, &[2], 0, None).unwrap()).unwrap().doc).unwrap();
        assert!(text_edit::source_lines(&seen, 0).unwrap().iter().any(|l| l.text == "new words"));
    }

    #[test]
    fn a_font_the_form_does_not_hold_inserts_on_the_page() {
        let doc = pdf(ONCE, FORM, false);
        assert!(insert(&doc, "F9", 100., 45., "new words").unwrap().is_none());
        // Outside the form's box there is no form to choose either.
        assert!(insert(&doc, "F1", 300., 250., "new words").unwrap().is_none());
    }

    #[test]
    fn a_prepared_edit_refuses_a_drawing_that_moved() {
        let doc = pdf(ONCE, FORM, false);
        let command = json!({"kind": "text.replace", "page": 0, "x": 40., "y": 77., "new_text": "cccc dddd"});
        let layer = crate::render::extract_text(&doc, &mut None, 0, None).unwrap();
        let mutation = text_mutation(&doc, command.as_object().unwrap(), &layer, None).unwrap();
        // The same `Do` index, but the host's content is not what the edit was built on.
        let other = pdf("q 1 0 0 1 20 200 cm /Fm Do Q 0 g", FORM, false);
        assert_eq!(mutation.apply(&mut other.clone(), None).err().unwrap().reason, "document_changed");
    }

    #[test]
    fn the_hosts_colour_state_is_replayed_per_drawing() {
        let doc = pdf("1 0 0 rg 0 0 1 RG q 0 g /Fm Do Q /Fm Do", FORM, false);
        let (_, _, ops, res) = page_host(&doc, 0, None).unwrap();
        let found = sites(&doc, &ops, &res, Matrix::IDENTITY, &[], None).unwrap();
        let names = |s: &Site| s.paint.iter().map(|o| String::from_utf8_lossy(&o.op).into_owned()).collect::<Vec<_>>();
        assert_eq!(names(&found[0]), ["RG", "g"]);
        assert_eq!(names(&found[1]), ["rg", "RG"]);
        let doc = pdf("1 0 0 rg 1 0 0 1 20 200 cm /Fm Do", FORM, false);
        let after = replace(&doc, 40., 77., "cccc dddd").unwrap();
        let page = pdfcraft_model::pages(&after).remove(0);
        let content = String::from_utf8_lossy(text_edit::pieces(&after, &page, None).unwrap().data()).into_owned();
        assert!(content.starts_with("1 0 0 rg") && content.contains("DfvForm"), "{content}");
    }

    /// A page drawing `Outer` (object 5), which draws `Inner` (object 6) that holds the text.
    fn nested(page_content: &str, outer: &str) -> Document {
        let widths = "500 ".repeat(256);
        let font = format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >>");
        let stream = |dict: &str, body: &str| format!("<< {dict} /Length {} >>\nstream\n{body}\nendstream", body.len()).into_bytes();
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources << /XObject << /Im 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream("", page_content),
            stream("/Type /XObject /Subtype /Form /BBox [0.0 0.0 300 200.0] /Resources << /XObject << /Meta 6 0 R >> >>", outer),
            stream(&format!("/Type /XObject /Subtype /Form /BBox [0 0 200 60] /Resources << /Font << /F1 {font} >> >>"), FORM),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = vec![];
        for (n, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", n + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        Document::open(Arc::new(out)).unwrap()
    }

    #[test]
    fn a_form_drawn_by_a_form_is_edited_through_copies_of_both() {
        // Whole-number Reals in the outer form's box read back as Ints once written; that is not a change of its dictionary.
        let doc = nested("1 0 0 1 5.853 0 cm q 1.00354 0 0 0.99979 0 0 cm q 1 0 0 1 0 0 cm /Im Do Q Q", "q 1 0 0 1 20 40 cm /Meta Do Q");
        let after = replace(&doc, 66., 237., "cccc dddd").unwrap();
        assert_eq!(after.get(ObjRef::new(6, 0)), doc.get(ObjRef::new(6, 0)));
    }

    #[test]
    fn text_that_would_leave_the_forms_box_is_refused_by_name() {
        let doc = pdf(ONCE, FORM, false);
        let long = "cccc dddd ".repeat(5);
        assert_eq!(replace(&doc, 40., 77., long.trim()).err().unwrap().reason, "form_bounds");
    }

    /// A paragraph of two rows with a line below it, in a form 200 high.
    const STACKED: &str = "BT /F1 12 Tf 10 180 Td (aaaa bbbb cccc dddd) Tj 0 -14 Td (eeee ffff gggg hhhh) Tj ET BT /F1 12 Tf 10 130 Td (below stays) Tj ET";
    const LONGER: &str = "aaaa bbbb cccc dddd eeee ffff gggg hhhh aaaa bbbb cccc dddd eeee ffff gggg hhhh";

    /// `doc` with the form in object `number` holding `body` in a box 200 high.
    fn set_form(mut doc: Document, number: u32, body: &str) -> Document {
        let r = ObjRef::new(number, 0);
        let Object::Stream(stream) = &*doc.get(r) else { panic!("no form") };
        let mut dict = without(&stream.dict, &[b"Length".as_slice()]);
        dict.set(b"BBox".to_vec(), Object::Array([0, 0, 200, 200].map(Object::Int).to_vec()));
        doc.set(r, Object::Stream(Stream::flate(dict, body.as_bytes())));
        reopen(&doc).unwrap()
    }

    /// The baseline of the line "below stays" in the drawing at `path`, in page space.
    fn below_at(doc: &Document, path: &[usize], quarter: u8) -> f64 {
        let seen = reopen(&view(doc, &trace(doc, 0, path, quarter, None).unwrap()).unwrap().doc).unwrap();
        text_edit::source_lines(&seen, 0).unwrap().into_iter().find(|l| l.text == "below stays").unwrap().baseline()[1]
    }

    #[test]
    fn content_below_in_a_shared_form_moves_down_in_the_copy_with_consent() {
        let doc = set_form(pdf("q 1 0 0 1 0 50 cm /Fm Do Q q 1 0 0 1 200 50 cm /Fm Do Q", STACKED, false), 5, STACKED);
        let asked = reflow(&doc, 40., 67., LONGER).err().unwrap();
        assert_eq!(asked.details.get("can_move_below"), Some(&json!(true)), "{asked:?}");
        let after = reflow_with(&doc, 40., 67., LONGER, true).unwrap();
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        let page = pdfcraft_model::pages(&after).remove(0);
        let content = String::from_utf8_lossy(text_edit::pieces(&after, &page, None).unwrap().data()).into_owned();
        assert_eq!(content.matches("/Fm Do").count(), 1, "{content}");
        assert!(below_at(&after, &[2], 0) < 179.);
        assert!(reflow_with(&after, 40., 67., "aaaa bbbb cccc dddd", true).is_ok());
    }

    #[test]
    fn content_below_in_a_nested_form_moves_down() {
        let doc = nested("q 1 0 0 1 0 50 cm /Im Do Q", "q 1 0 0 1 0 0 cm /Meta Do Q");
        let doc = set_form(doc, 6, STACKED);
        let after = reflow_with(&doc, 40., 67., LONGER, true).unwrap();
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
        assert_eq!(after.get(ObjRef::new(6, 0)), doc.get(ObjRef::new(6, 0)));
        assert!(below_at(&after, &[2, 2], 0) < 179.);
    }

    #[test]
    fn a_move_past_the_forms_box_or_a_host_clip_is_refused() {
        let past = |doc: &Document, text: &str| {
            let error = reflow_with(doc, 40., 67., text, true).err().unwrap();
            assert_eq!(error.details.get("below_blocked").map(|b| b["reason"].clone()), Some(json!("form_bounds")), "{error:?}");
        };
        past(&set_form(pdf("q 1 0 0 1 0 50 cm /Fm Do Q", STACKED, false), 5, STACKED), "aaaa bbbb cccc dddd ".repeat(12).trim());
        past(&set_form(pdf("q 0 170 400 130 re W n 1 0 0 1 0 50 cm /Fm Do Q", STACKED, false), 5, STACKED), LONGER);
    }

    #[test]
    fn an_annotation_over_content_that_would_move_refuses_the_move() {
        let mut doc = set_form(pdf("q 1 0 0 1 0 50 cm /Fm Do Q", STACKED, false), 5, STACKED);
        let page = pdfcraft_model::pages(&doc).remove(0).obj;
        let mut link = Dict::new();
        link.set(b"Subtype".to_vec(), Object::Name(b"Link".to_vec()));
        link.set(b"Rect".to_vec(), Object::Array([10, 178, 80, 182].map(Object::Int).to_vec()));
        doc.update_dict(page, |d| d.set(b"Annots".to_vec(), Object::Array(vec![Object::Dict(link)]))).unwrap();
        let doc = reopen(&doc).unwrap();
        let error = reflow_with(&doc, 40., 67., LONGER, true).err().unwrap();
        assert_eq!(error.details.get("below_blocked").map(|b| b["object"].clone()), Some(json!("annotation")), "{error:?}");
    }

    #[test]
    fn content_below_in_a_quarter_turned_form_moves_toward_its_own_bottom() {
        let doc = set_form(pdf("0 1 -1 0 250 50 cm /Fm Do", STACKED, false), 5, STACKED);
        let before = below_at(&doc, &[1], 1);
        let after = reflow_with(&doc, 66., 190., LONGER, true).unwrap();
        assert!(below_at(&after, &[1], 1) < before - 1.);
        assert_eq!(after.get(ObjRef::new(5, 0)), doc.get(ObjRef::new(5, 0)));
    }
}
