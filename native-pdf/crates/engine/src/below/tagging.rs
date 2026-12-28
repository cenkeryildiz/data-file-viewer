//! Tags and page content kept in step: one readback check for every edit of a tagged page, the structure element
//! for inserted or newly tagged content, marking content as decoration, and the accessibility findings.
//! Page content is only ever wrapped in (or relabelled by) marked-content operators; no painted operator changes.
use super::*;
use crate::structure::{role_map, standard};
use crate::text_edit::{source_lines, tag_properties, unchanged_line};
use crate::verify::AllowedChanges;
use dfv_pdf_protocol::errors::{INVALID_ARGUMENT, NOT_FOUND};
use pdfcraft_cos::{ObjRef, PdfString};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::{Range, RangeInclusive};

/// Elements of these standard roles only group blocks.
const GROUPING: [&[u8]; 8] = [b"Document", b"Part", b"Art", b"Sect", b"Div", b"NonStruct", b"BlockQuote", b"Private"];
const ROLES: [&str; 11] = ["P", "H1", "H2", "H3", "H4", "H5", "H6", "Figure", "LI", "TD", "TH"];
/// The roles a confirmed retag may take content from (an emptied element of these leaves no hole in a list or table).
const RELEASABLE: [&[u8]; 9] = [b"P", b"H1", b"H2", b"H3", b"H4", b"H5", b"H6", b"Span", b"Figure"];
const MAX_DEPTH: usize = 64;
const MAX_NODES: usize = 1_000_000;
const MAX_FINDINGS: usize = 200;

type Touched = BTreeSet<u32>;

fn tree(document: &Document) -> Option<(ObjRef, Dict)> {
    let catalog = document.dict(&Object::Ref(document.root()?))?;
    let r = catalog.reference(b"StructTreeRoot")?;
    Some((r, document.dict(&Object::Ref(r))?))
}

pub(super) fn tagged(document: &Document) -> bool {
    tree(document).is_some()
}

fn page_at(document: &Document, index: usize) -> Result<Page, ErrorBody> {
    pdfcraft_model::pages(document).into_iter().nth(index).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))
}

fn unsupported_tree() -> ErrorBody {
    refused("tag_tree_unsupported", "The document's tags are stored in a way that cannot be changed safely here; nothing was changed.")
}

fn unsupported_content() -> ErrorBody {
    refused("tag_content_unsupported", "This page's content cannot be read safely enough to tag it; nothing was changed.")
}

/// The entries of an element's `/K`, whether it is one item or an array.
fn kid_list(document: &Document, d: &Dict) -> Vec<Object> {
    let Some(k) = d.get(b"K") else { return Vec::new() };
    match document.resolve(k).as_ref() {
        Object::Array(a) => a.clone(),
        _ => vec![k.clone()],
    }
}

/// The carried part's operators for the next page, and the operators of the old page's tags that lost everything.
pub(super) struct Follow {
    pub(super) copy: Vec<Op>,
    pub(super) emptied: Vec<usize>,
}

/// The drawing operators `gone` of page `from` move to page `to`, with whatever `annots` were already moved there.
/// Their elements keep them: each gets the new marked content where the old one stood in its kids.
pub(super) fn carry_over(document: &mut Document, from: usize, to: usize, ops: &[Op], gone: &BTreeSet<usize>, annots: &[ObjRef], touched: &mut Touched) -> Result<Follow, ErrorBody> {
    let refuse = |m: &str| refused("next_page_tags_unsupported", m);
    let (page, other) = (page_at(document, from)?, page_at(document, to)?);
    let tagged = tagged(document);
    let resources = page.dict.get(b"Resources").and_then(|r| document.dict(r)).unwrap_or_default();
    for op in ops.iter().filter(|o| o.is("BDC") || o.is("BMC")) {
        // A layer would be lost, and so would replacement text that is no part of a tag.
        let spoken = tag_properties(document, &resources, op).is_some_and(|d| d.int(b"MCID").is_none() && (d.contains(b"ActualText") || d.contains(b"Alt")));
        if op.name(0) == Some(b"OC") || spoken {
            return Err(refuse("The carried part is in a layer or has replacement text that cannot go with it; nothing was changed."));
        }
    }
    let state = states(document, &page, ops).0;
    let there = page_ops(document, &other);
    let parents = other.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
    let mut next = free_id(&parents, &states(document, &other, &there).0);
    let drawing = |n: usize| matches!(ops[n].op.as_slice(), b"S" | b"s" | b"f" | b"F" | b"f*" | b"B" | b"B*" | b"b" | b"b*" | b"Tj" | b"TJ" | b"Do" | b"sh" | b"BI");
    // Old marked content id: the operator that opens it, and the ids it goes on as.
    let mut ids = BTreeMap::<i64, (usize, Vec<i64>)>::new();
    let mut out = Follow { copy: Vec::new(), emptied: Vec::new() };
    // The tag open in the copy: its old id, or `None` for decoration.
    let mut open: Option<Option<i64>> = None;
    for (n, op) in ops.iter().enumerate() {
        if matches!(op.op.as_slice(), b"BMC" | b"BDC" | b"EMC" | b"MP" | b"DP") {
            continue;
        }
        let carried = drawing(n) && gone.contains(&n);
        let want = if carried && tagged {
            match (state[n].mcid, state[n].artifact) {
                (Some((id, _)), _) => Some(Some(id)),
                (None, Some(_)) => Some(None),
                _ => None,
            }
        } else {
            None
        };
        // A tag's sequence ends before the graphics state or text object around it does.
        if open.is_some() && (matches!(op.op.as_slice(), b"q" | b"Q" | b"BT" | b"ET") || carried && want != open) {
            out.copy.push(Op::new("EMC", vec![]));
            open = None;
        }
        if let Some(tag) = want
            && open != want
        {
            out.copy.push(match tag {
                None => Op::new("BMC", vec![Object::name("Artifact")]),
                Some(id) => {
                    let at = state[n].mcid.map_or(n, |m| m.1);
                    let role = ops[at].operands.first().cloned().ok_or_else(unsupported_content)?;
                    let mut properties = tag_properties(document, &resources, &ops[at]).ok_or_else(unsupported_content)?;
                    properties.set(b"MCID".to_vec(), Object::Int(next));
                    ids.entry(id).or_insert((at, Vec::new())).1.push(next);
                    next += 1;
                    Op::new("BDC", vec![role, Object::Dict(properties)])
                }
            });
            open = want;
        }
        if drawing(n) && !gone.contains(&n) {
            if !matches!(op.op.as_slice(), b"Tj" | b"TJ" | b"Do" | b"sh" | b"BI") {
                out.copy.push(Op::new("n", vec![]));
            }
        } else {
            out.copy.push(op.clone());
        }
    }
    if open.is_some() {
        out.copy.push(Op::new("EMC", vec![]));
    }
    if !tagged {
        return Ok(out);
    }
    if page.dict.int(b"StructParents").is_none() && !ids.is_empty() {
        return Err(refuse("This page's tags cannot be matched to its content; nothing was changed."));
    }
    let owned = owners(document);
    let mut old = page.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
    let mut new = parents;
    for (id, (at, news)) in &ids {
        let target = owned.sole(page.obj, *id).ok_or_else(|| refuse("A tag of the carried part has no clear owner; nothing was changed."))?;
        let whole = state.iter().enumerate().all(|(n, s)| !drawing(n) || gone.contains(&n) || s.mcid.map(|m| m.0) != Some(*id));
        let d = document.dict(&Object::Ref(target)).ok_or_else(unsupported_tree)?;
        let own = d.reference(b"Pg");
        let mut kids = kid_list(document, &d);
        let place = kids.iter().position(|k| holds(document, k, own, None, page.obj, *id)).ok_or_else(unsupported_tree)?;
        let added = news.iter().map(|n| {
            let mut m = Dict::new();
            m.set(b"Type".to_vec(), Object::name("MCR"));
            m.set(b"Pg".to_vec(), Object::Ref(other.obj));
            m.set(b"MCID".to_vec(), Object::Int(*n));
            Object::Dict(m)
        });
        kids.splice(if whole { place..place + 1 } else { place + 1..place + 1 }, added);
        document.update_dict(target, |d| d.set(b"K".to_vec(), Object::Array(kids))).map_err(|_| unsupported_tree())?;
        touched.insert(target.num);
        for n in news {
            claim(&mut new, *n, Object::Ref(target))?;
        }
        if whole {
            if let Some(slot) = usize::try_from(*id).ok().and_then(|i| old.get_mut(i)) {
                *slot = Object::Null;
            }
            // The opening operator and the one that closes it.
            let mut depth = 0i32;
            for (n, op) in ops.iter().enumerate().skip(*at) {
                match op.op.as_slice() {
                    b"BMC" | b"BDC" => depth += 1,
                    b"EMC" => depth -= 1,
                    _ => continue,
                }
                if depth == 0 {
                    out.emptied.extend([*at, n]);
                    break;
                }
            }
        }
    }
    if !ids.is_empty() {
        put_parents(document, &page, old, touched)?;
        let other = page_at(document, to)?;
        put_parents(document, &other, new, touched)?;
    }
    // A tagged link says which page it stands on.
    for (element, _, target) in owned.objects.iter().filter(|o| annots.contains(&o.2)) {
        let mut d = document.dict(&Object::Ref(*element)).ok_or_else(unsupported_tree)?;
        let mut kids = kid_list(document, &d);
        for kid in &mut kids {
            let Some(mut m) = document.dict(kid) else { continue };
            if m.name(b"Type") != Some(b"OBJR") || m.reference(b"Obj") != Some(*target) {
                continue;
            }
            m.set(b"Pg".to_vec(), Object::Ref(other.obj));
            match kid {
                Object::Ref(r) => {
                    touched.insert(r.num);
                    document.set(*r, Object::Dict(m));
                }
                _ => *kid = Object::Dict(m),
            }
        }
        d.set(b"K".to_vec(), Object::Array(kids));
        document.set(*element, Object::Dict(d));
        touched.insert(element.num);
    }
    Ok(out)
}

/// Who owns what, read from the structure tree: marked-content ids and object references.
#[derive(Default)]
struct Owners {
    marks: HashMap<(ObjRef, i64), Vec<ObjRef>>,
    /// (element, page, referenced object).
    objects: Vec<(ObjRef, Option<ObjRef>, ObjRef)>,
    /// (element, form) for marked content inside a form.
    forms: Vec<(ObjRef, ObjRef)>,
}

impl Owners {
    /// The one element that owns marked content `id` of `page`, however often it lists it.
    fn sole(&self, page: ObjRef, id: i64) -> Option<ObjRef> {
        let (first, rest) = self.marks.get(&(page, id))?.split_first()?;
        rest.iter().all(|o| o == first).then_some(*first)
    }
}

fn owners(document: &Document) -> Owners {
    let mut out = Owners::default();
    let Some((root, d)) = tree(document) else { return out };
    let mut seen = HashSet::new();
    let mut stack: Vec<(Object, ObjRef, Option<ObjRef>)> = kid_list(document, &d).into_iter().rev().map(|k| (k, root, None)).collect();
    let mut left = MAX_NODES;
    while let Some((item, owner, page)) = stack.pop() {
        if left == 0 {
            break;
        }
        left -= 1;
        let (dict, at) = match &item {
            Object::Int(n) => {
                if let Some(page) = page {
                    out.marks.entry((page, *n)).or_default().push(owner);
                }
                continue;
            }
            Object::Ref(r) => (document.dict(&item), Some(*r)),
            Object::Dict(m) => (Some(m.clone()), None),
            _ => continue,
        };
        let Some(dict) = dict else { continue };
        let own = dict.reference(b"Pg").or(page);
        if dict.contains(b"S") {
            if at.is_some_and(|r| !seen.insert(r)) {
                continue;
            }
            let owner = at.unwrap_or(owner);
            stack.extend(kid_list(document, &dict).into_iter().rev().map(|k| (k, owner, own)));
        } else if dict.name(b"Type") == Some(b"MCR") {
            // A mark inside a form (`/Stm`) is not page content.
            if let Some(form) = dict.reference(b"Stm") {
                out.forms.push((owner, form));
            }
            if let (Some(page), Some(n), false) = (own, dict.int(b"MCID"), dict.contains(b"Stm")) {
                out.marks.entry((page, n)).or_default().push(owner);
            }
        } else if dict.name(b"Type") == Some(b"OBJR")
            && let Some(target) = dict.reference(b"Obj")
        {
            out.objects.push((owner, own, target));
        }
    }
    out
}

/// The marked content around one operator.
#[derive(Clone, Copy, Default)]
struct State {
    /// The id and the operator that opened its sequence.
    mcid: Option<(i64, usize)>,
    /// The operator that opened the artifact around it.
    artifact: Option<usize>,
}

/// The page's operators' marked-content states, and every `(mcid, inside an artifact)` it opens.
fn states(document: &Document, page: &Page, ops: &[Op]) -> (Vec<State>, Vec<(i64, bool)>) {
    let resources = page.dict.get(b"Resources").and_then(|r| document.dict(r)).unwrap_or_default();
    let (mut stack, mut out, mut ids) = (vec![State::default()], Vec::with_capacity(ops.len()), Vec::new());
    for (at, op) in ops.iter().enumerate() {
        let mut now = stack.last().copied().unwrap_or_default();
        match op.op.as_slice() {
            b"BMC" | b"BDC" => {
                if op.name(0) == Some(b"Artifact") {
                    now.artifact = Some(at);
                } else if let Some(id) = op.is("BDC").then(|| tag_properties(document, &resources, op)).flatten().and_then(|d| d.int(b"MCID")) {
                    ids.push((id, now.artifact.is_some()));
                    now.mcid = Some((id, at));
                }
                stack.push(now);
            }
            b"EMC" => {
                if stack.len() > 1 {
                    stack.pop();
                }
            }
            _ => {}
        }
        out.push(now);
    }
    (out, ids)
}

fn page_ops(document: &Document, page: &Page) -> Vec<Op> {
    crate::text_edit::pieces(document, page, None).map(|p| p.parse().ops).unwrap_or_default()
}

/// The value the number tree under `node` holds for `key`.
fn lookup(document: &Document, node: &Object, key: i64, depth: usize) -> Option<Object> {
    let d = document.dict(node)?;
    if let Some(nums) = d.get(b"Nums").map(|n| document.resolve(n))
        && let Object::Array(a) = nums.as_ref()
        && let Some(pair) = a.chunks_exact(2).find(|p| p[0].as_int() == Some(key))
    {
        return Some(pair[1].clone());
    }
    if depth >= MAX_DEPTH {
        return None;
    }
    let kids = document.resolve(d.get(b"Kids")?);
    let Object::Array(kids) = kids.as_ref() else { return None };
    kids.iter().find_map(|k| lookup(document, k, key, depth + 1))
}

fn parent_entry(document: &Document, key: i64) -> Option<Object> {
    lookup(document, tree(document)?.1.get(b"ParentTree")?, key, 0)
}

fn parent_array(document: &Document, key: i64) -> Vec<Object> {
    match parent_entry(document, key).map(|o| document.resolve(&o)).as_deref() {
        Some(Object::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// Whether an operator shows any text; an empty one, or one that only moves the pen, does not.
fn writes(op: &Op) -> bool {
    matches!(op.op.as_slice(), b"Tj" | b"TJ" | b"'" | b"\"")
        && op.operands.iter().any(|o| match o {
            Object::Array(a) => a.iter().any(|o| o.as_string().is_some_and(|s| !s.bytes.is_empty())),
            o => o.as_string().is_some_and(|s| !s.bytes.is_empty()),
        })
}

/// Whether all an operator shows is spaces.
fn spaces(op: &Op) -> bool {
    let blank = |o: &Object| o.as_string().is_none_or(|s| s.bytes.iter().all(|b| *b == b' '));
    op.operands.iter().all(|o| match o {
        Object::Array(a) => a.iter().all(blank),
        o => blank(o),
    })
}

/// One broken link between a page and the tags: (page, what, id).
type Fault = (usize, &'static str, i64);

fn faults(document: &Document, pages: &BTreeSet<usize>, owners: &Owners) -> BTreeSet<Fault> {
    let mut out = BTreeSet::new();
    let all = pdfcraft_model::pages(document);
    for &index in pages {
        let Some(page) = all.get(index) else { continue };
        let ops = page_ops(document, page);
        let (state, ids) = states(document, page, &ops);
        let mut present = HashSet::new();
        for (id, artifact) in ids {
            if !present.insert(id) {
                out.insert((index, "content_twice", id));
            }
            match owners.marks.get(&(page.obj, id)).map_or(0, Vec::len) {
                0 if !artifact => _ = out.insert((index, "no_owner", id)),
                2.. => _ = out.insert((index, "two_owners", id)),
                _ => {}
            }
            if artifact {
                out.insert((index, "tag_in_artifact", id));
            }
        }
        // shortcut: a page that already had untagged text is not watched for more of it; count by place if that shows.
        if ops.iter().zip(&state).any(|(o, s)| writes(o) && s.mcid.is_none() && s.artifact.is_none()) {
            out.insert((index, "untagged_text", 0));
        }
        let array = page.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
        for (n, e) in (0i64..).zip(&array) {
            if let Some(e) = e.as_ref()
                && !owners.marks.get(&(page.obj, n)).is_some_and(|o| o.contains(&e))
            {
                out.insert((index, "parent_points_away", n));
            }
        }
        for ((_, id), by) in owners.marks.iter().filter(|((p, _), _)| *p == page.obj) {
            if !present.contains(id) {
                out.insert((index, "owner_without_content", *id));
            }
            let back = usize::try_from(*id).ok().and_then(|n| array.get(n)).and_then(Object::as_ref);
            if !back.is_some_and(|b| by.contains(&b)) {
                out.insert((index, "parent_missing", *id));
            }
        }
        let annots: Vec<ObjRef> = match page.dict.get(b"Annots").map(|a| document.resolve(a)).as_deref() {
            Some(Object::Array(a)) => a.iter().filter_map(Object::as_ref).collect(),
            _ => Vec::new(),
        };
        for annot in &annots {
            let Some(key) = document.dict(&Object::Ref(*annot)).and_then(|d| d.int(b"StructParent")) else { continue };
            let owner = parent_entry(document, key).and_then(|o| o.as_ref());
            if !owners.objects.iter().any(|o| Some(o.0) == owner && o.2 == *annot) {
                out.insert((index, "annotation_unlinked", i64::from(annot.num)));
            }
        }
        for (_, _, target) in owners.objects.iter().filter(|o| o.1 == Some(page.obj)) {
            let d = document.dict(&Object::Ref(*target));
            if d.is_none_or(|d| d.contains(b"Rect") && !annots.contains(target)) {
                out.insert((index, "dangling_object", i64::from(target.num)));
            }
        }
    }
    out
}

/// The text each element with replacement text has on the pages: an edit of it would leave the replacement stale.
fn replaced_texts(document: &Document, pages: &BTreeSet<usize>, owners: &Owners) -> BTreeMap<(u32, usize), String> {
    let mut out = BTreeMap::new();
    // Only elements with content on these pages are read: each read walks the whole tree.
    let all = pdfcraft_model::pages(document);
    let on: HashSet<ObjRef> = pages.iter().filter_map(|i| all.get(*i)).map(|p| p.obj).collect();
    let here: HashSet<ObjRef> = owners.marks.iter().filter(|((p, _), _)| on.contains(p)).flat_map(|m| m.1.iter().copied()).collect();
    for tag in pdfcraft_a11y::tags(document).into_iter().filter(|t| t.actual_text.is_some() && here.contains(&t.object)) {
        for item in pdfcraft_a11y::tag_content(document, tag.object).unwrap_or_default() {
            if let Some(page) = item.page.filter(|p| pages.contains(p)) {
                out.entry((tag.object.num, page)).or_insert_with(String::new).extend(item.text.split_whitespace());
            }
        }
    }
    out
}

/// No edit may add a fault to the tags of the pages it changed. Faults that were there before do not count.
pub(crate) fn kept(before: &Document, after: &Document, pages: &BTreeSet<usize>) -> Result<(), ErrorBody> {
    if pages.is_empty() || tree(before).is_none() || tree(after).is_none() {
        return Ok(());
    }
    let (was, is) = (owners(before), owners(after));
    let old = faults(before, pages, &was);
    if let Some((page, what, _)) = faults(after, pages, &is).into_iter().find(|f| !old.contains(f)) {
        return Err(failure("tag_readback", "The edit would leave the page's tags out of step with its content.")
            .detail("page", json!(page))
            .detail("fault", json!(what)));
    }
    // Text the element did not have on a page before counts as well: rows carried there are not in its reading text.
    let had = replaced_texts(before, pages, &was);
    let known: HashSet<u32> = had.keys().map(|k| k.0).collect();
    if replaced_texts(after, pages, &is).iter().any(|(k, v)| known.contains(&k.0) && had.get(k) != Some(v)) {
        return Err(failure("tag_actual_text", "This text has its own reading text in the tags, which the edit would leave wrong. Clear it in Reading order first."));
    }
    Ok(())
}

/// Every edit's last step on a tagged document: text a writer drew again outside the tags goes back under the element
/// it came from, and annotations that left a page leave the tags. What cannot be placed is left for `kept` to refuse.
/// `rewrites`: the edit rewrites text that was there, so what it adds belongs to the text drawn just before it.
pub(crate) fn follow(before: &Document, document: &mut Document, allowed: &mut AllowedChanges, rewrites: bool) -> Result<(), ErrorBody> {
    if allowed.layout || allowed.full_rewrite || tree(before).is_none() || tree(document).is_none() {
        return Ok(());
    }
    let mut held = None;
    // A link that went to another of the edit's pages is not gone.
    let left = allowed.pages.iter().filter_map(|i| page_at(document, *i).ok()).flat_map(|p| annotations(document, &p)).collect::<Vec<_>>();
    for &index in &allowed.pages.clone() {
        let (Ok(was), Ok(is)) = (page_at(before, index), page_at(document, index)) else { continue };
        if was.obj != is.obj {
            continue;
        }
        let gone: Vec<ObjRef> = annotations(before, &was).into_iter().filter(|a| !left.contains(a)).collect();
        let moved = if was.dict.get(b"Contents") == is.dict.get(b"Contents") { None } else { redrawn(before, &was, document, &is, rewrites) };
        if gone.is_empty() && moved.is_none() {
            continue;
        }
        let owners = held.get_or_insert_with(|| owners(before));
        for annot in gone {
            unlink(before, document, owners, annot, &mut allowed.objects)?;
        }
        if let Some(moved) = moved {
            rejoin(document, &is, index, owners, moved, &mut allowed.objects)?;
        }
    }
    Ok(())
}

fn annotations(document: &Document, page: &Page) -> Vec<ObjRef> {
    match page.dict.get(b"Annots").map(|a| document.resolve(a)).as_deref() {
        Some(Object::Array(a)) => a.iter().filter_map(Object::as_ref).collect(),
        _ => Vec::new(),
    }
}

/// Takes a removed annotation out of the element that names it; an element of its own that is left empty goes too.
fn unlink(before: &Document, document: &mut Document, owners: &Owners, annot: ObjRef, touched: &mut Touched) -> Result<(), ErrorBody> {
    for owner in owners.objects.iter().filter(|o| o.2 == annot).map(|o| o.0) {
        let Some(d) = document.dict(&Object::Ref(owner)) else { continue };
        let mut kids = kid_list(document, &d);
        kids.retain(|k| !document.dict(k).is_some_and(|m| m.name(b"Type") == Some(b"OBJR") && m.reference(b"Obj") == Some(annot)));
        let own = Roles::new(document).is_some_and(|r| matches!(r.of(owner).as_slice(), b"Form" | b"Link" | b"Annot"));
        if kids.is_empty() && own && !d.contains(b"ID") && let Some(parent) = d.reference(b"P") {
            let p = document.dict(&Object::Ref(parent)).ok_or_else(unsupported_tree)?;
            let mut siblings = kid_list(document, &p);
            siblings.retain(|k| k.as_ref() != Some(owner));
            document.update_dict(parent, |p| p.set(b"K".to_vec(), Object::Array(siblings))).map_err(|_| unsupported_tree())?;
            touched.insert(parent.num);
        }
        document.update_dict(owner, |d| d.set(b"K".to_vec(), Object::Array(kids))).map_err(|_| unsupported_tree())?;
        touched.insert(owner.num);
    }
    if let Some(key) = before.dict(&Object::Ref(annot)).and_then(|d| d.int(b"StructParent")).filter(|k| parent_entry(document, *k).is_some())
        && let Some((root_ref, root)) = tree(document)
    {
        put_entry(document, root_ref, root, key, Object::Null, touched)?;
    }
    Ok(())
}

/// What leaves the tags with deleted pages.
struct Departed {
    pages: HashSet<ObjRef>,
    annots: HashSet<ObjRef>,
    seen: HashSet<ObjRef>,
    map: Dict,
}

/// The tags after pages were deleted: their content and annotations leave the tree, and so does every element left with
/// nothing. Otherwise the tags would keep pointing at pages that are gone and could still hold their reading texts.
pub(crate) fn depart(before: &Document, document: &mut Document, touched: &mut Touched) -> Result<(), ErrorBody> {
    let Some((root_ref, mut root)) = tree(document) else { return Ok(()) };
    let (old, new) = (pdfcraft_model::pages(before), pdfcraft_model::pages(document));
    let left: HashSet<ObjRef> = new.iter().map(|p| p.obj).collect();
    let stay: HashSet<ObjRef> = new.iter().flat_map(|p| annotations(document, p)).collect();
    let old: Vec<Page> = old.into_iter().filter(|p| !left.contains(&p.obj)).collect();
    let annots: HashSet<ObjRef> = old.iter().flat_map(|p| annotations(before, p)).filter(|a| !stay.contains(a)).collect();
    let used: HashSet<i64> = new.iter().filter_map(|p| p.dict.int(b"StructParents")).collect();
    let keys: BTreeSet<i64> = old
        .iter()
        .filter_map(|p| p.dict.int(b"StructParents"))
        .chain(annots.iter().filter_map(|a| before.dict(&Object::Ref(*a))?.int(b"StructParent")))
        .filter(|k| !used.contains(k))
        .collect();
    let mut gone = Departed { pages: old.iter().map(|p| p.obj).collect(), annots, seen: HashSet::new(), map: role_map(document) };
    if prune(document, &mut root, None, &mut gone, 0, touched)? {
        document.set(root_ref, Object::Dict(root));
        touched.insert(root_ref.num);
    }
    for key in keys {
        if parent_entry(document, key).is_some()
            && let Some((root_ref, root)) = tree(document)
        {
            put_entry(document, root_ref, root, key, Object::Null, touched)?;
        }
    }
    Ok(())
}

/// Takes what is on departed pages out of the kids of `holder`, whose own page is `page`; whether it changed.
fn prune(document: &mut Document, holder: &mut Dict, page: Option<ObjRef>, gone: &mut Departed, depth: usize, touched: &mut Touched) -> Result<bool, ErrorBody> {
    if depth >= MAX_DEPTH {
        return Err(unsupported_tree());
    }
    let off = |page: Option<ObjRef>, gone: &Departed| page.is_some_and(|p| gone.pages.contains(&p));
    let (mut kept, mut changed, mut filled) = (Vec::new(), false, false);
    for mut kid in kid_list(document, holder) {
        if let Object::Int(_) = kid {
            if off(page, gone) {
                changed = true;
            } else {
                filled = true;
                kept.push(kid);
            }
            continue;
        }
        let Some(mut d) = document.dict(&kid) else {
            kept.push(kid);
            continue;
        };
        let own = d.reference(b"Pg").or(page);
        if !d.contains(b"S") {
            if off(own, gone) || d.reference(b"Obj").is_some_and(|o| gone.annots.contains(&o)) {
                changed = true;
            } else {
                filled = true;
                kept.push(kid);
            }
            continue;
        }
        if kid.as_ref().is_some_and(|r| !gone.seen.insert(r)) {
            filled = true;
            kept.push(kid);
            continue;
        }
        let lost = prune(document, &mut d, own, gone, depth + 1, touched)?;
        let here = d.reference(b"Pg").is_some_and(|p| gone.pages.contains(&p));
        if !lost && !here {
            filled = true;
            kept.push(kid);
            continue;
        }
        if here {
            d.remove(b"Pg");
        }
        // Reading text for the whole element would still read out the part that went.
        d.remove(b"ActualText");
        let empty = kid_list(document, &d).is_empty();
        if empty {
            silence(&mut d, &mut HashSet::new(), 0);
        }
        let cell = empty && matches!(standard(document, &gone.map, d.name(b"S").unwrap_or_default()).as_slice(), b"TD" | b"TH");
        match &mut kid {
            Object::Ref(r) => {
                document.set(*r, Object::Dict(d));
                touched.insert(r.num);
            }
            inline => *inline = Object::Dict(d),
        }
        changed = true;
        // An emptied cell keeps its place while its row still has others.
        if !empty || cell {
            kept.push(kid);
        }
        filled |= !empty;
    }
    if changed {
        if !filled {
            kept.clear();
        }
        holder.set(b"K".to_vec(), Object::Array(kept));
    }
    Ok(changed)
}

/// What each marked content id of a page draws, nested ids included.
fn marked(document: &Document, page: &Page) -> HashMap<i64, Vec<(Vec<u8>, Vec<Object>)>> {
    let resources = page.dict.get(b"Resources").and_then(|r| document.dict(r)).unwrap_or_default();
    let (mut out, mut stack) = (HashMap::<_, Vec<_>>::new(), Vec::<Option<i64>>::new());
    for op in page_ops(document, page) {
        match op.op.as_slice() {
            b"BMC" => stack.push(None),
            b"BDC" => {
                let id = tag_properties(document, &resources, &op).and_then(|d| d.int(b"MCID"));
                out.entry(id.unwrap_or(-1)).or_default();
                stack.push(id);
            }
            b"EMC" => _ = stack.pop(),
            _ => stack.iter().flatten().for_each(|id| out.entry(*id).or_default().push((op.op.clone(), op.operands.clone()))),
        }
    }
    out
}

/// The tags after content or annotations were removed for privacy: a removed annotation leaves them, and on the
/// `redacted` pages an element whose content changed, with every element around it, loses the texts and files that may
/// repeat what was removed. The library does this for the owning element only. Returns what must no longer be reachable.
pub(crate) fn detach(before: &Document, document: &mut Document, redacted: &BTreeSet<usize>) -> Result<HashSet<ObjRef>, ErrorBody> {
    let (old, new) = (pdfcraft_model::pages(before), pdfcraft_model::pages(document));
    let left: HashSet<ObjRef> = new.iter().flat_map(|p| annotations(document, p)).collect();
    let gone: HashSet<ObjRef> = old.iter().flat_map(|p| annotations(before, p)).filter(|a| !left.contains(a)).collect();
    let mut doomed = gone.clone();
    if tree(before).is_none() || tree(document).is_none() {
        return Ok(doomed);
    }
    let was = owners(before);
    let mut changed: HashSet<ObjRef> = HashSet::new();
    if !redacted.is_empty() {
        let is = owners(document);
        for index in redacted {
            let (Some(a), Some(b)) = (old.get(*index), new.get(*index)) else { return Err(unsupported_tree()) };
            let after = marked(document, b);
            for (id, _) in marked(before, a).into_iter().filter(|(id, ops)| after.get(id) != Some(ops)) {
                changed.extend(was.marks.get(&(a.obj, id)).into_iter().flatten());
            }
        }
        changed.extend(was.forms.iter().filter(|f| !is.forms.contains(f)).map(|f| f.0));
        changed.extend(was.objects.iter().filter(|o| gone.contains(&o.2)).map(|o| o.0));
        let root = tree(document).ok_or_else(unsupported_tree)?.0;
        for mut at in changed.clone() {
            for _ in 0..MAX_DEPTH {
                let Some(up) = document.dict(&Object::Ref(at)).and_then(|d| d.reference(b"P")).filter(|p| *p != root) else { break };
                changed.insert(up);
                at = up;
            }
        }
    }
    let mut touched = Touched::new();
    for annot in gone {
        unlink(before, document, &was, annot, &mut touched)?;
    }
    for element in changed {
        document.update_dict(element, |d| silence(d, &mut doomed, 0)).map_err(|_| unsupported_tree())?;
    }
    Ok(doomed)
}

/// Removes the texts and files of an element, and of the kids written in place in it.
fn silence(d: &mut Dict, files: &mut HashSet<ObjRef>, depth: usize) {
    for key in [b"Alt".as_slice(), b"ActualText", b"E", b"T", b"Phoneme"] {
        d.remove(key);
    }
    match d.remove(b"AF") {
        Some(Object::Ref(r)) => _ = files.insert(r),
        Some(Object::Array(a)) => files.extend(a.iter().filter_map(Object::as_ref)),
        _ => {}
    }
    if depth >= MAX_DEPTH {
        return;
    }
    let clean = |o: &mut Object, files: &mut HashSet<ObjRef>| {
        if let Object::Dict(kid) = o
            && kid.contains(b"S")
        {
            silence(kid, files, depth + 1);
        }
    };
    match d.remove(b"K") {
        Some(Object::Array(mut kids)) => {
            kids.iter_mut().for_each(|k| clean(k, files));
            d.set(b"K".to_vec(), Object::Array(kids));
        }
        Some(mut kid) => {
            clean(&mut kid, files);
            d.set(b"K".to_vec(), kid);
        }
        None => {}
    }
}

/// Text that stood in marked content and is now drawn outside any.
struct Redrawn {
    pieces: pdfcraft_content::Pieces,
    /// The bytes to wrap: whole groups of operators.
    span: std::ops::Range<usize>,
    /// The marked content it left, in drawing order; empty when it was decoration.
    from: Vec<i64>,
    next_id: i64,
}

/// Where a page shows less text than before: the marked content, in drawing order, decoration, untagged text.
struct Lost {
    ids: Vec<i64>,
    artifact: bool,
    loose: bool,
}

fn lost(before: (&[Op], &[State]), after: (&[Op], &[State])) -> Lost {
    // (marked content, inside an artifact); the id alone counts where there is one.
    let place = |s: &State| (s.mcid.map(|m| m.0), s.mcid.is_none() && s.artifact.is_some());
    let count = |(ops, state): (&[Op], &[State])| {
        let mut n = HashMap::<_, usize>::new();
        ops.iter().zip(state).filter(|(o, _)| writes(o)).for_each(|(_, s)| *n.entry(place(s)).or_default() += 1);
        n
    };
    let (had, has) = (count(before), count(after));
    let less = |at: (Option<i64>, bool)| has.get(&at).copied().unwrap_or(0) < had.get(&at).copied().unwrap_or(0);
    let mut ids = Vec::new();
    for id in before.1.iter().filter_map(|s| s.mcid).map(|m| m.0) {
        if !ids.contains(&id) && less((Some(id), false)) {
            ids.push(id);
        }
    }
    // The space of an empty line that a paragraph grew over goes with the paragraph's rows, and owns none of them.
    let blank = |id: &i64| before.0.iter().zip(before.1).filter(|(o, s)| writes(o) && s.mcid.is_some_and(|m| m.0 == *id)).all(|(o, _)| spaces(o));
    if !ids.iter().all(blank) {
        ids.retain(|id| !blank(id));
    }
    Lost { ids, artifact: less((None, true)), loose: less((None, false)) }
}

fn redrawn(before: &Document, was: &Page, after: &Document, is: &Page, rewrites: bool) -> Option<Redrawn> {
    let old = page_ops(before, was);
    let pieces = crate::text_edit::pieces(after, is, None).ok()?;
    let new = pieces.parse().ops;
    let (old_state, new_state) = (states(before, was, &old).0, states(after, is, &new).0);
    let loose = |s: &State| s.mcid.is_none() && s.artifact.is_none();
    // The untagged text that was there already, in order; the rest of it is new.
    let mut known = old.iter().zip(&old_state).filter(|(o, s)| writes(o) && loose(s)).map(|(o, _)| o).peekable();
    let mut fresh = Vec::new();
    for (n, (op, _)) in new.iter().zip(&new_state).enumerate().filter(|(_, (o, s))| writes(o) && loose(s)) {
        if known.next_if(|k| k.op == op.op && k.operands == op.operands).is_none() {
            fresh.push(n);
        }
    }
    if fresh.is_empty() || known.next().is_some() {
        return None;
    }
    let Lost { ids: mut from, mut artifact, loose: bare } = lost((&old, &old_state), (&new, &new_state));
    if rewrites && from.is_empty() && !artifact && !bare {
        // Every row stayed as it was and rows were added after them.
        let last = new.iter().zip(&new_state).take(*fresh.first()?).rev().find(|(o, _)| writes(o))?.1;
        from.extend(last.mcid.map(|m| m.0));
        artifact = last.mcid.is_none() && last.artifact.is_some();
    }
    if from.is_empty() != artifact {
        return None;
    }
    // Widened until no group is cut in two.
    // Marks may overlap `q` groups (Word and Acrobat write `q … EMC … Q`), so each kind is paired on its own.
    let (mut open, mut marks) = (Vec::new(), Vec::new());
    let mut pairs = Vec::new();
    for (n, op) in new.iter().enumerate() {
        let at = match op.op.as_slice() {
            b"q" | b"BT" => {
                open.push(n);
                continue;
            }
            b"BMC" | b"BDC" => {
                marks.push(n);
                continue;
            }
            b"Q" => open.pop().filter(|at| new[*at].is("q"))?,
            b"ET" => open.pop().filter(|at| new[*at].is("BT"))?,
            b"EMC" => marks.pop()?,
            _ => continue,
        };
        pairs.push((at, n));
    }
    let (mut first, mut last) = (*fresh.first()?, *fresh.last()?);
    while let Some((a, b)) = pairs.iter().find(|(a, b)| (first..=last).contains(a) != (first..=last).contains(b)) {
        (first, last) = (first.min(*a), last.max(*b));
    }
    // Nothing else may come under the tag: no other text, picture or marked content.
    if (first..=last).any(|n| !loose(&new_state[n]) || writes(&new[n]) && !fresh.contains(&n) || matches!(new[n].op.as_slice(), b"Do" | b"sh" | b"BI")) {
        return None;
    }
    let next_id = free_id(&is.dict.int(b"StructParents").map(|k| parent_array(after, k)).unwrap_or_default(), &new_state);
    let span = new[first].span.start..new[last].span.end;
    Some(Redrawn { pieces, span, from, next_id })
}

/// Marks redrawn text as the content of the element it came from, right after the content it left.
fn rejoin(document: &mut Document, page: &Page, index: usize, owners: &Owners, moved: Redrawn, touched: &mut Touched) -> Result<(), ErrorBody> {
    let mut open = b" /Artifact BMC ".to_vec();
    if let Some(first) = moved.from.first() {
        if page.dict.int(b"StructParents").is_none() {
            return Ok(());
        }
        let mut by = Vec::new();
        for id in &moved.from {
            let Some(owner) = owners.sole(page.obj, *id) else { return Ok(()) };
            by.push(owner);
        }
        let Some((target, child)) = Roles::new(document).and_then(|r| r.common(&by)) else { return Ok(()) };
        let d = document.dict(&Object::Ref(target)).ok_or_else(unsupported_tree)?;
        let own = d.reference(b"Pg");
        let kids = kid_list(document, &d);
        let at = kids.iter().position(|k| holds(document, k, own, child, page.obj, *first));
        let Some(at) = at else { return Ok(()) };
        let id = moved.next_id;
        give(document, page, target, kids, at + 1, id, touched)?;
        open = format!(" /Span <</MCID {id}>> BDC ").into_bytes();
    }
    // The block writer's records are bound to the page's bytes.
    let records = crate::reflow::moved_records(document, index, &[], [0., 0.]);
    let Range { start, end } = moved.span;
    put(document, page, moved.pieces.splice([(start..start, open), (end..end, b" EMC ".to_vec())]))?;
    if let Some(records) = records {
        crate::reflow::save(document, index, records)?;
    }
    touched.insert(page.obj.num);
    Ok(())
}

/// Whether `kid` is `child`, or, without one, the marked content `id` of `page`. `own`: its element's page.
fn holds(document: &Document, kid: &Object, own: Option<ObjRef>, child: Option<ObjRef>, page: ObjRef, id: i64) -> bool {
    match (child, kid) {
        (Some(child), k) => k.as_ref() == Some(child),
        (None, Object::Int(n)) => *n == id && own.is_none_or(|p| p == page),
        (None, k) => document.dict(k).is_some_and(|m| m.name(b"Type") == Some(b"MCR") && m.int(b"MCID") == Some(id) && m.reference(b"Pg").or(own) == Some(page)),
    }
}

/// Makes the new marked content `id` of `page` one of `kids`, the kids of `target`, at place `at`.
fn give(document: &mut Document, page: &Page, target: ObjRef, mut kids: Vec<Object>, at: usize, id: i64, touched: &mut Touched) -> Result<(), ErrorBody> {
    let own = document.dict(&Object::Ref(target)).and_then(|d| d.reference(b"Pg"));
    kids.insert(at, if own == Some(page.obj) {
        Object::Int(id)
    } else {
        let mut m = Dict::new();
        m.set(b"Type".to_vec(), Object::name("MCR"));
        m.set(b"Pg".to_vec(), Object::Ref(page.obj));
        m.set(b"MCID".to_vec(), Object::Int(id));
        Object::Dict(m)
    });
    document.update_dict(target, |d| d.set(b"K".to_vec(), Object::Array(kids))).map_err(|_| unsupported_tree())?;
    touched.insert(target.num);
    let mut array = page.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
    claim(&mut array, id, Object::Ref(target))?;
    put_parents(document, page, array, touched)
}

/// What the rows of a paragraph over several pages belong to, so that rows set on another page stay part of it.
pub(super) enum Owner {
    Untagged,
    Artifact,
    /// The element, its kid that holds the first row, and that row's page and marked content.
    Element { target: ObjRef, child: Option<ObjRef>, first: (ObjRef, i64) },
}

/// The owner of a paragraph, from its pages' content without its rows.
pub(super) fn owner(document: &Document, parts: &[(usize, &[Vec<u8>])]) -> Result<Owner, ErrorBody> {
    if tree(document).is_none() {
        return Ok(Owner::Untagged);
    }
    let refuse = || refused("next_page_tags_unsupported", "This paragraph's tags cannot follow its rows to another page; nothing was changed.");
    let owners = owners(document);
    let (mut by, mut first, mut artifact, mut loose) = (Vec::new(), None, false, false);
    for (index, without) in parts {
        let page = page_at(document, *index)?;
        let mut bare = document.clone();
        put(&mut bare, &page, without.to_vec())?;
        let bare_page = page_at(&bare, *index)?;
        let (old, new) = (page_ops(document, &page), page_ops(&bare, &bare_page));
        let gone = lost((&old, &states(document, &page, &old).0), (&new, &states(&bare, &bare_page, &new).0));
        artifact |= gone.artifact;
        loose |= gone.loose;
        for id in gone.ids {
            let Some(one) = owners.sole(page.obj, id) else { return Err(refuse()) };
            by.push(one);
            first.get_or_insert((page.obj, id));
        }
    }
    match (first, artifact, loose) {
        (None, false, true) => Ok(Owner::Untagged),
        (None, true, false) => Ok(Owner::Artifact),
        (Some(first), false, false) => {
            let (target, child) = Roles::new(document).and_then(|r| r.common(&by)).ok_or_else(refuse)?;
            Ok(Owner::Element { target, child, first })
        }
        _ => Err(refuse()),
    }
}

/// The first page something under a kid of an element stands on. `own`: the page the element names.
fn kid_page(document: &Document, kid: &Object, own: Option<ObjRef>, order: &HashMap<ObjRef, usize>, depth: usize) -> Option<usize> {
    let at = |p: Option<ObjRef>| p.and_then(|p| order.get(&p).copied());
    if matches!(kid, Object::Int(_)) {
        return at(own);
    }
    let d = document.dict(kid)?;
    let own = d.reference(b"Pg").or(own);
    if !d.contains(b"S") {
        return at(own);
    }
    (depth < MAX_DEPTH).then(|| kid_list(document, &d).iter().filter_map(|k| kid_page(document, k, own, order, depth + 1)).min())?
}

/// Content about to be appended to page `index` for a paragraph of `owner`, marked as that owner's: in the tags it
/// follows the paragraph's content on earlier pages and precedes what its element has on this page and later ones.
pub(super) fn attach(document: &mut Document, owner: &Owner, index: usize, content: Vec<u8>, touched: &mut Touched) -> Result<Vec<u8>, ErrorBody> {
    let wrap = |open: &str| [open.as_bytes(), &content, b"\nEMC\n"].concat();
    let (target, child, first) = match owner {
        Owner::Untagged => return Ok(content),
        Owner::Artifact => return Ok(wrap("/Artifact BMC\n")),
        Owner::Element { target, child, first } => (*target, *child, *first),
    };
    let order: HashMap<ObjRef, usize> = pdfcraft_model::pages(document).iter().enumerate().map(|(n, p)| (p.obj, n)).collect();
    let page = page_at(document, index)?;
    let array = page.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
    let id = free_id(&array, &states(document, &page, &page_ops(document, &page)).0);
    let d = document.dict(&Object::Ref(target)).ok_or_else(unsupported_tree)?;
    let own = d.reference(b"Pg");
    let kids = kid_list(document, &d);
    let at = if page.obj == first.0 {
        kids.iter().position(|k| holds(document, k, own, child, first.0, first.1)).ok_or_else(unsupported_tree)? + 1
    } else {
        kids.iter().position(|k| kid_page(document, k, own, &order, 0).is_some_and(|p| p >= index)).unwrap_or(kids.len())
    };
    give(document, &page, target, kids, at, id, touched)?;
    Ok(wrap(&format!("/Span <</MCID {id}>> BDC\n")))
}

/// Replaces the value of `key` in the number tree node `node`, in place.
fn put_number(document: &mut Document, node: &mut Dict, key: i64, value: Object, depth: usize, touched: &mut Touched) -> Result<(), ErrorBody> {
    if let Some(kids) = node.get(b"Kids").cloned() {
        let kids = document.resolve(&kids);
        let Object::Array(kids) = kids.as_ref() else { return Err(unsupported_tree()) };
        let high = |k: &Object| {
            let limits = document.dict(k)?.get(b"Limits").map(|l| document.resolve(l))?;
            limits.as_array()?.get(1)?.as_int()
        };
        let kid = kids.iter().find(|k| high(k).is_some_and(|h| h >= key)).or_else(|| kids.last()).and_then(Object::as_ref).ok_or_else(unsupported_tree)?;
        if depth >= MAX_DEPTH {
            return Err(unsupported_tree());
        }
        let mut child = document.dict(&Object::Ref(kid)).ok_or_else(unsupported_tree)?;
        put_number(document, &mut child, key, value, depth + 1, touched)?;
        document.set(kid, Object::Dict(child));
        touched.insert(kid.num);
    } else {
        let held = node.get(b"Nums").cloned();
        let mut nums = match held.as_ref().map(|n| document.resolve(n)).as_deref() {
            Some(Object::Array(a)) if a.len() % 2 == 0 => a.clone(),
            None => Vec::new(),
            _ => return Err(unsupported_tree()),
        };
        let at = nums.chunks_exact(2).position(|p| p[0].as_int().is_some_and(|k| k >= key)).map_or(nums.len(), |n| 2 * n);
        match nums.get(at).and_then(Object::as_int) {
            // A page's entry may be an array of its own; an annotation's names its element, which is not the entry's to change.
            Some(k) if k == key => match nums[at + 1].as_ref().filter(|r| matches!((document.get(*r).as_ref(), &value), (Object::Array(_), Object::Array(_)))) {
                Some(r) => {
                    document.set(r, value);
                    touched.insert(r.num);
                }
                None => nums[at + 1] = value,
            },
            _ => {
                nums.splice(at..at, [Object::Int(key), value]);
            }
        }
        match held.and_then(|h| h.as_ref()) {
            Some(r) => {
                document.set(r, Object::Array(nums));
                touched.insert(r.num);
            }
            None => node.set(b"Nums".to_vec(), Object::Array(nums)),
        }
    }
    if let Some(Object::Array(limits)) = node.get(b"Limits").cloned()
        && let [Some(low), Some(high)] = [limits.first().and_then(Object::as_int), limits.get(1).and_then(Object::as_int)]
    {
        node.set(b"Limits".to_vec(), Object::Array(vec![Object::Int(low.min(key)), Object::Int(high.max(key))]));
    }
    Ok(())
}

/// Stores the page's element array under its `/StructParents` key, which is given to it when it has none.
fn put_parents(document: &mut Document, page: &Page, array: Vec<Object>, touched: &mut Touched) -> Result<(), ErrorBody> {
    let (root_ref, root) = tree(document).ok_or_else(unsupported_tree)?;
    let key = match page.dict.int(b"StructParents") {
        Some(key) => {
            let shared = pdfcraft_model::pages(document).iter().filter(|p| p.dict.int(b"StructParents") == Some(key)).count();
            if shared != 1 {
                return Err(unsupported_tree());
            }
            key
        }
        None => {
            let mut key = root.int(b"ParentTreeNextKey").unwrap_or(0).max(0);
            for _ in 0..MAX_NODES {
                if parent_entry(document, key).is_none() {
                    break;
                }
                key += 1;
            }
            document.update_dict(page.obj, |d| d.set(b"StructParents".to_vec(), Object::Int(key))).map_err(|_| unsupported_tree())?;
            touched.insert(page.obj.num);
            key
        }
    };
    put_entry(document, root_ref, root, key, Object::Array(array), touched)
}

/// Stores `value` under `key` in the parent tree of the structure root.
fn put_entry(document: &mut Document, root_ref: ObjRef, mut root: Dict, key: i64, value: Object, touched: &mut Touched) -> Result<(), ErrorBody> {
    let node = root.get(b"ParentTree").cloned();
    let held = node.as_ref().and_then(Object::as_ref);
    let mut top = match &node {
        Some(o) => document.dict(o).ok_or_else(unsupported_tree)?,
        None => Dict::new(),
    };
    put_number(document, &mut top, key, value, 0, touched)?;
    match held {
        Some(r) => {
            document.set(r, Object::Dict(top));
            touched.insert(r.num);
        }
        None => root.set(b"ParentTree".to_vec(), Object::Dict(top)),
    }
    if root.int(b"ParentTreeNextKey").is_none_or(|n| n <= key) {
        root.set(b"ParentTreeNextKey".to_vec(), Object::Int(key + 1));
    }
    document.set(root_ref, Object::Dict(root));
    touched.insert(root_ref.num);
    Ok(())
}

/// Puts `element` under `id` in the page's element array.
fn claim(array: &mut Vec<Object>, id: i64, element: Object) -> Result<(), ErrorBody> {
    let at = usize::try_from(id).ok().filter(|n| *n < 100_000).ok_or_else(unsupported_tree)?;
    if array.len() <= at {
        array.resize(at + 1, Object::Null);
    }
    array[at] = element;
    Ok(())
}

/// Where a new element goes: among `parent`'s kids, beside `anchor` (`true`: after it) or at the end.
#[derive(Clone, Copy)]
struct Place {
    parent: ObjRef,
    anchor: Option<(ObjRef, bool)>,
}

fn insert_kid(document: &mut Document, place: Place, kid: ObjRef, touched: &mut Touched) -> Result<(), ErrorBody> {
    let parent = document.dict(&Object::Ref(place.parent)).ok_or_else(unsupported_tree)?;
    let mut kids = kid_list(document, &parent);
    let at = match place.anchor {
        None => kids.len(),
        Some((anchor, after)) => kids.iter().position(|k| k.as_ref() == Some(anchor)).ok_or_else(unsupported_tree)? + usize::from(after),
    };
    kids.insert(at, Object::Ref(kid));
    document.update_dict(place.parent, |d| d.set(b"K".to_vec(), Object::Array(kids))).map_err(|_| unsupported_tree())?;
    touched.insert(place.parent.num);
    Ok(())
}

fn element(document: &mut Document, place: Place, role: &str, page: Option<ObjRef>, kids: Vec<Object>, alt: Option<&str>, touched: &mut Touched) -> Result<ObjRef, ErrorBody> {
    if standard(document, &role_map(document), role.as_bytes()) != role.as_bytes() {
        return Err(unsupported_tree());
    }
    let mut d = Dict::new();
    d.set(b"Type".to_vec(), Object::name("StructElem"));
    d.set(b"S".to_vec(), Object::name(role));
    d.set(b"P".to_vec(), Object::Ref(place.parent));
    if let Some(page) = page {
        d.set(b"Pg".to_vec(), Object::Ref(page));
    }
    if !kids.is_empty() {
        d.set(b"K".to_vec(), match kids.as_slice() {
            [one] => one.clone(),
            _ => Object::Array(kids),
        });
    }
    if let Some(alt) = alt {
        d.set(b"Alt".to_vec(), Object::String(PdfString::text(alt)));
    }
    let new = document.add(Object::Dict(d));
    insert_kid(document, place, new, touched)?;
    Ok(new)
}

/// What an element is, through the role map.
struct Roles<'a> {
    document: &'a Document,
    map: Dict,
    root: ObjRef,
}

impl Roles<'_> {
    fn new(document: &Document) -> Option<Roles<'_>> {
        Some(Roles { document, map: role_map(document), root: tree(document)?.0 })
    }
    fn of(&self, element: ObjRef) -> Vec<u8> {
        let name = self.document.dict(&Object::Ref(element)).and_then(|d| d.name(b"S").map(<[u8]>::to_vec)).unwrap_or_default();
        standard(self.document, &self.map, &name)
    }
    fn parent(&self, element: ObjRef) -> Option<ObjRef> {
        self.document.dict(&Object::Ref(element))?.reference(b"P")
    }
    /// The nearest of `element` and its ancestors with one of `roles`.
    fn up(&self, element: ObjRef, roles: &[&[u8]]) -> Option<ObjRef> {
        let mut at = element;
        for _ in 0..MAX_DEPTH {
            if at == self.root {
                break;
            }
            if roles.contains(&self.of(at).as_slice()) {
                return Some(at);
            }
            at = self.parent(at)?;
        }
        None
    }
    /// The block `element` belongs to: the outermost ancestor below a grouping element.
    fn block(&self, element: ObjRef) -> Option<ObjRef> {
        let mut at = element;
        for _ in 0..MAX_DEPTH {
            let parent = self.parent(at)?;
            if parent == self.root || GROUPING.contains(&self.of(parent).as_slice()) {
                return Some(at);
            }
            at = parent;
        }
        None
    }
    /// The nearest element that holds all of `elements` and may hold text, and its kid on the way to the first of
    /// them (`None`: it is that element). `None` when they share no more than a group, list or table.
    fn common(&self, elements: &[ObjRef]) -> Option<(ObjRef, Option<ObjRef>)> {
        let line = |mut at: ObjRef| {
            let mut out = vec![at];
            while out.len() < MAX_DEPTH
                && let Some(up) = self.parent(at).filter(|p| *p != self.root)
            {
                out.push(up);
                at = up;
            }
            out
        };
        let lines: Vec<_> = elements.iter().map(|e| line(*e)).collect();
        let first = lines.first()?;
        let mut at = first.iter().position(|e| lines.iter().all(|l| l.contains(e)))?;
        // A list item holds its text in its body; Google Docs writes items without one, their text directly in the item.
        if self.of(first[at]) == b"LI" && elements.iter().any(|e| *e != first[at]) {
            at = first[..at].iter().position(|e| self.of(*e) == b"LBody")?;
        }
        let role = self.of(first[at]);
        let holds = !GROUPING.contains(&role.as_slice()) && !matches!(role.as_slice(), b"L" | b"Table" | b"TR" | b"THead" | b"TBody" | b"TFoot" | b"TOC");
        holds.then(|| (first[at], at.checked_sub(1).map(|n| first[n])))
    }
    /// The element new blocks hang from when nothing on the page is tagged.
    fn top(&self) -> Result<ObjRef, ErrorBody> {
        let d = self.document.dict(&Object::Ref(self.root)).ok_or_else(unsupported_tree)?;
        Ok(match kid_list(self.document, &d).as_slice() {
            [Object::Ref(one)] if GROUPING.contains(&self.of(*one).as_slice()) => *one,
            _ => self.root,
        })
    }
}

/// The page's tagged content: each element and where one of its items is drawn.
fn tagged_boxes(document: &Document, page: &Page, items: &[(RangeInclusive<usize>, [f64; 4])], state: &[State]) -> Vec<(ObjRef, [f64; 4])> {
    let owners = owners(document);
    items
        .iter()
        .filter_map(|(ops, b)| {
            let (id, _) = state.get(*ops.start())?.mcid?;
            Some((*owners.marks.get(&(page.obj, id))?.first()?, *b))
        })
        .collect()
}

/// The place in reading order for a block drawn at `at`: after the nearest block before it on the page, else before
/// the nearest after it, else at the end.
// shortcut: "before" is read from the geometry (above, or to the left on the same line), not from a column analysis.
fn place(roles: &Roles<'_>, tagged: &[(ObjRef, [f64; 4])], at: [f64; 4]) -> Result<Place, ErrorBody> {
    let half = (at[3] - at[1]) / 2.;
    let before = |b: &[f64; 4]| b[1] >= at[3] - half || (b[1] < at[3] && b[3] > at[1] && b[2] <= at[0] + 0.5);
    let distance = |b: &[f64; 4]| {
        let across = (b[0] - at[2]).max(at[0] - b[2]).max(0.);
        (across > 0., (b[1] - at[3]).max(at[1] - b[3]).max(0.) + across)
    };
    let near = |wanted: bool| {
        tagged
            .iter()
            .filter(|(_, b)| before(b) == wanted)
            .min_by(|a, b| {
                let (x, y) = (distance(&a.1), distance(&b.1));
                x.0.cmp(&y.0).then(x.1.total_cmp(&y.1))
            })
            .and_then(|(e, _)| roles.block(*e))
    };
    let found = near(true).map(|e| (e, true)).or_else(|| near(false).map(|e| (e, false)));
    Ok(match found {
        Some((e, after)) => Place { parent: roles.parent(e).ok_or_else(unsupported_tree)?, anchor: Some((e, after)) },
        None => Place { parent: roles.top()?, anchor: None },
    })
}

/// The painted items of a page: the operators that draw each, and its box.
struct Drawn {
    pieces: pdfcraft_content::Pieces,
    ops: Vec<Op>,
    state: Vec<State>,
    /// (operators, box, kind).
    items: Vec<((RangeInclusive<usize>, [f64; 4]), Kind)>,
}

fn drawn(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<Drawn, ErrorBody> {
    let scanned = scan(document, page, control).map_err(|_| unsupported_content())?;
    let ops = scanned.pieces.parse().ops;
    let state = states(document, page, &ops).0;
    let mut shows = ops.iter().enumerate().filter(|(_, o)| o.is("Tj") || o.is("TJ")).map(|(i, _)| i);
    let mut items = Vec::new();
    for item in &scanned.items {
        let range = match (item.seg, item.wrap) {
            (Some(_), _) => shows.next().map(|i| i..=i),
            (None, Some((first, last, _))) => Some(first..=last),
            _ => None,
        }
        .ok_or_else(unsupported_content)?;
        if !item.neutral && !item.background {
            items.push(((range, item.bbox), item.kind));
        }
    }
    Ok(Drawn { pieces: scanned.pieces, ops, state, items })
}

/// The tag for a block of text about to be appended to page `index`: a paragraph in reading order. Returns the
/// marked-content id to open around the block, or `None` for a document without tags.
pub(crate) fn adopt(document: &mut Document, index: usize, block: [f64; 4], control: Option<&ExecutionControl>) -> Result<Option<(i64, BTreeSet<u32>)>, ErrorBody> {
    if tree(document).is_none() {
        return Ok(None);
    }
    let page = page_at(document, index)?;
    // A page whose drawing cannot be measured still takes text: its tag then goes last.
    let (items, state) = match drawn(document, &page, control) {
        Ok(d) => (d.items.into_iter().map(|i| i.0).collect(), d.state),
        Err(_) => (Vec::new(), states(document, &page, &page_ops(document, &page)).0),
    };
    let at = {
        let roles = Roles::new(document).ok_or_else(unsupported_tree)?;
        place(&roles, &tagged_boxes(document, &page, &items, &state), block)?
    };
    let mut array = page.dict.int(b"StructParents").map(|k| parent_array(document, k)).unwrap_or_default();
    let id = free_id(&array, &state);
    let mut touched = Touched::new();
    let new = element(document, at, "P", Some(page.obj), vec![Object::Int(id)], None, &mut touched)?;
    claim(&mut array, id, Object::Ref(new))?;
    put_parents(document, &page, array, &mut touched)?;
    Ok(Some((id, touched)))
}

fn free_id(array: &[Object], state: &[State]) -> i64 {
    state.iter().filter_map(|s| s.mcid).map(|m| m.0 + 1).chain([array.len() as i64]).max().unwrap_or(0).max(0)
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Make(&'static str),
    Artifact,
}

/// `tag.make` and `tag.artifact`: the content of a page selected by boxes gets a tag, or is marked as decoration.
pub(crate) struct Tag {
    page: usize,
    /// Displayed page space.
    rects: Vec<Value>,
    action: Action,
    alt: Option<String>,
    confirm: bool,
}

fn confirm_needed(why: &'static str, message: &str) -> ErrorBody {
    refused("tag_confirm_needed", message).detail("why", json!(why))
}

/// Operators that may stand between two shows of one marked-content sequence.
fn passive(op: &Op) -> bool {
    matches!(op.op.as_slice(), b"Td" | b"TD" | b"Tm" | b"T*" | b"Tf" | b"Tc" | b"Tw" | b"TL" | b"Tz" | b"Ts" | b"Tr" | b"g" | b"G" | b"rg" | b"RG" | b"k" | b"K")
}

impl Tag {
    pub(crate) fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let invalid = |m: &str| ErrorBody::new(INVALID_ARGUMENT, m.to_owned());
        let page = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let rects = command.get("rects").and_then(Value::as_array).filter(|r| !r.is_empty() && r.len() <= 512).ok_or_else(|| invalid("Select something on the page first."))?.clone();
        let action = if command.get("kind").and_then(Value::as_str) == Some("tag.artifact") {
            Action::Artifact
        } else {
            let role = command.get("role").and_then(Value::as_str);
            Action::Make(ROLES.iter().find(|r| Some(**r) == role).ok_or_else(|| invalid("A tag is a paragraph, heading, figure, list item or table cell."))?)
        };
        let alt = match command.get("alt") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v.as_str().filter(|s| s.len() <= 4096 && !s.contains('\0')).ok_or_else(|| invalid("A description is a bounded string."))?;
                (!s.trim().is_empty()).then(|| s.trim().to_owned())
            }
        };
        if action == Action::Make("Figure") && alt.is_none() {
            return Err(refused("tag_alt_required", "A figure needs a description; nothing was changed."));
        }
        Ok(Self { page, rects, action, alt, confirm: command.get("confirm").and_then(Value::as_bool).unwrap_or(false) })
    }

    /// The indices of the items the boxes select.
    fn selection(&self, document: &Document, page: &Page, d: &Drawn) -> Result<Vec<usize>, ErrorBody> {
        let rects = self.rects.iter().map(|r| crate::drawing::rect(document, page, r)).collect::<Result<Vec<_>, _>>()?;
        let mut chosen = Vec::new();
        let mut partial = false;
        // A box of a few points is a click: the topmost picture or drawing under it, whatever its size.
        let clicked = match rects.as_slice() {
            [r] if r[2] - r[0] <= 2.5 && r[3] - r[1] <= 2.5 => Some([(r[0] + r[2]) / 2., (r[1] + r[3]) / 2.]),
            _ => None,
        };
        let under = clicked.and_then(|[x, y]| {
            d.items.iter().rposition(|((_, b), kind)| !matches!(kind, Kind::Text | Kind::Tilted | Kind::Unread) && b[0] - 1. <= x && x <= b[2] + 1. && b[1] - 1. <= y && y <= b[3] + 1.)
        });
        for (n, ((_, b), kind)) in d.items.iter().enumerate() {
            let text = matches!(kind, Kind::Text | Kind::Tilted | Kind::Unread);
            let hit = if clicked.is_some() {
                under == Some(n)
            } else if text {
                let (x, y) = ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.);
                let on_line = |r: &[f64; 4]| r[1] - 1. <= y && y <= r[3] + 1.;
                let hit = rects.iter().any(|r| on_line(r) && r[0] - 1. <= x && x <= r[2] + 1.);
                let covered: f64 = rects.iter().filter(|r| on_line(r)).map(|r| (r[2].min(b[2]) - r[0].max(b[0])).max(0.)).sum();
                partial |= (hit || covered > 1.) && covered < 0.8 * (b[2] - b[0]);
                hit || covered > 1.
            } else {
                rects.iter().any(|r| r[0] - 3. <= b[0] && r[1] - 3. <= b[1] && r[2] + 3. >= b[2] && r[3] + 3. >= b[3])
            };
            if hit {
                if *kind == Kind::Form {
                    return Err(refused("tag_form_content", "The selection includes content drawn from a shared block, which may belong elsewhere; nothing was changed."));
                }
                chosen.push(n);
            }
        }
        if chosen.is_empty() {
            return Err(refused("tag_selection_empty", "Nothing that can be tagged is inside the selection; nothing was changed."));
        }
        if partial && !self.confirm {
            return Err(confirm_needed("partial_text", "Part of a piece of text is selected; the whole piece would be tagged."));
        }
        Ok(chosen)
    }
}

impl Mutation for Tag {
    fn label(&self) -> &str {
        if self.action == Action::Artifact { "tag.artifact" } else { "tag.make" }
    }

    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        let page = page_at(document, self.page)?;
        if pdfcraft_model::pages(document).iter().filter(|p| p.obj == page.obj).count() != 1 {
            return Err(unsupported_content());
        }
        let tagged_document = tree(document).is_some();
        if !tagged_document && self.action != Action::Artifact {
            return Err(refused("tag_document_untagged", "This document has no tags to add to; nothing was changed."));
        }
        let d = drawn(document, &page, control)?;
        let chosen = self.selection(document, &page, &d)?;
        let ops_of = |n: usize| d.items[n].0.0.clone();
        let has_text = chosen.iter().any(|n| d.items[*n].0.0.clone().all(|i| d.ops[i].is("Tj") || d.ops[i].is("TJ")));

        // Sequences and artifacts the selection already stands in: only whole ones can change hands.
        let (mut held, mut artifacts) = (BTreeMap::<i64, usize>::new(), BTreeSet::new());
        let mut loose = Vec::new();
        for &n in &chosen {
            let first = *ops_of(n).start();
            let s = d.state[first];
            match (s.mcid, s.artifact) {
                (Some((id, open)), _) => _ = held.insert(id, open),
                (None, Some(open)) => _ = artifacts.insert(open),
                _ => loose.push(n),
            }
        }
        for (n, ((range, _), _)) in d.items.iter().enumerate() {
            let s = d.state[*range.start()];
            let inside = s.mcid.is_some_and(|m| held.contains_key(&m.0)) || s.mcid.is_none() && s.artifact.is_some_and(|a| artifacts.contains(&a));
            if inside && !chosen.contains(&n) {
                return Err(refused("tag_selection_split", "The selection covers only part of something already tagged. Select all of it; nothing was changed."));
            }
        }
        if self.action == Action::Artifact {
            if held.is_empty() && loose.is_empty() {
                return Ok(None);
            }
            if !self.confirm && !held.is_empty() {
                return Err(confirm_needed("already_tagged", "This content has a tag, which would be removed."));
            }
            if !self.confirm && has_text {
                return Err(confirm_needed("hides_text", "Text marked as decoration is not read aloud."));
            }
        } else {
            if !self.confirm && !held.is_empty() {
                return Err(confirm_needed("already_tagged", "This content already has a tag, which would be replaced."));
            }
            if !self.confirm && !artifacts.is_empty() {
                return Err(confirm_needed("already_decoration", "This content is marked as decoration."));
            }
            if !self.confirm && !has_text && !matches!(self.action, Action::Make("Figure" | "TD" | "TH")) {
                return Err(confirm_needed("no_text", "The selection holds no text."));
            }
        }

        // One run per stretch of selected drawing with nothing but positioning between.
        let mut ranges: Vec<RangeInclusive<usize>> = loose.iter().map(|n| ops_of(*n)).collect();
        ranges.sort_by_key(|r| *r.start());
        let mut runs: Vec<RangeInclusive<usize>> = Vec::new();
        for r in ranges {
            match runs.last_mut() {
                Some(last) if d.ops[*last.end() + 1..*r.start()].iter().all(passive) => *last = *last.start()..=*r.end(),
                _ => runs.push(r),
            }
        }
        // A path is one object: nothing but its own operators may be inside its wrapper.
        if runs.iter().any(|r| d.ops[r.clone()].iter().any(|o| matches!(o.op.as_slice(), b"BDC" | b"BMC" | b"EMC" | b"BT" | b"ET" | b"q" | b"Q"))) {
            return Err(unsupported_content());
        }

        let mut touched = Touched::new();
        let key = page.dict.int(b"StructParents");
        let mut array = key.map(|k| parent_array(document, k)).unwrap_or_default();
        let mut next_id = free_id(&array, &d.state);
        let mut ids: Vec<i64> = Vec::new();
        // (joined byte range, replacement).
        let mut edits: Vec<(std::ops::Range<usize>, Vec<u8>)> = Vec::new();
        let role = match self.action {
            Action::Make(role) => role,
            Action::Artifact => "Artifact",
        };
        let open = |id: Option<i64>| match id {
            Some(id) => format!(" /{} <</MCID {id}>> BDC ", if matches!(role, "LI") { "LBody" } else { role }),
            None => " /Artifact BMC ".to_owned(),
        };
        for run in &runs {
            let id = (self.action != Action::Artifact).then(|| {
                next_id += 1;
                next_id - 1
            });
            ids.extend(id);
            let (start, end) = (d.ops[*run.start()].span.start, d.ops[*run.end()].span.end);
            edits.push((start..start, open(id).into_bytes()));
            edits.push((end..end, b" EMC ".to_vec()));
        }
        // A sequence keeps its id when it moves to the new element; as decoration it loses it.
        for (&id, &at) in &held {
            if self.action == Action::Artifact {
                let op = &d.ops[at];
                let resources = page.dict.get(b"Resources").and_then(|r| document.dict(r)).unwrap_or_default();
                if tag_properties(document, &resources, op).is_none_or(|p| p.iter().any(|(k, _)| k.as_slice() != b"MCID")) {
                    return Err(refused("tag_element_kept", "This content carries its own reading text or language, which marking it as decoration would lose; nothing was changed."));
                }
                edits.push((op.span.clone(), open(None).into_bytes()));
            } else {
                ids.push(id);
            }
        }
        if self.action != Action::Artifact {
            for &at in &artifacts {
                let id = next_id;
                next_id += 1;
                ids.push(id);
                edits.push((d.ops[at].span.clone(), open(Some(id)).into_bytes()));
            }
        }

        // Take the old sequences from their elements.
        if tagged_document && !held.is_empty() {
            let owners = owners(document);
            for &id in held.keys() {
                match owners.marks.get(&(page.obj, id)).map(Vec::as_slice).unwrap_or_default() {
                    [] => {}
                    [owner] => release(document, *owner, page.obj, id, &mut touched)?,
                    _ => return Err(unsupported_tree()),
                }
                claim(&mut array, id, Object::Null)?;
            }
        }
        if self.action == Action::Artifact {
            if tagged_document && !held.is_empty() && key.is_some() {
                put_parents(document, &page, array, &mut touched)?;
            }
        } else {
            let new = self.attach(document, &page, &d, &chosen, role, ids.iter().map(|i| Object::Int(*i)).collect(), &mut touched)?;
            for &id in &ids {
                claim(&mut array, id, Object::Ref(new))?;
            }
            // The page may just have been given its key.
            put_parents(document, &page_at(document, self.page)?, array, &mut touched)?;
        }

        edits.sort_by_key(|e| (e.0.start, e.0.end));
        let page = page_at(document, self.page)?;
        put(document, &page, d.pieces.splice(edits))?;
        touched.insert(page.obj.num);
        Ok(Some(Staged {
            allowed: AllowedChanges { objects: touched, new_objects: true, pages: BTreeSet::from([self.page]), ..Default::default() },
            fields: Map::from_iter([("reason".into(), json!(if self.action == Action::Artifact { "Marked as decoration." } else { "Tag added." }))]),
        }))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = || failure("tag_content_readback", "Tagging changed more than the page's tags.");
        let (a, b) = (page_at(before, self.page)?, page_at(after, self.page)?);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for key in [b"Contents".as_slice(), b"StructParents"] {
            ad.remove(key);
            bd.remove(key);
        }
        let painted = |d: &Document, p: &Page| {
            page_ops(d, p).into_iter().filter(|o| !matches!(o.op.as_slice(), b"BDC" | b"BMC" | b"EMC")).map(|o| (o.op, o.operands, o.inline)).collect::<Vec<_>>()
        };
        if !crate::verify::same_dict_as_written(&ad, &bd) || painted(before, &a) != painted(after, &b) {
            return Err(bad());
        }
        let (old, new) = (source_lines(before, self.page)?, source_lines(after, self.page)?);
        if old.len() != new.len() || !old.iter().zip(&new).all(|(x, y)| unchanged_line(x, y)) {
            return Err(bad());
        }
        Ok(())
    }
}

/// Takes marked content `id` of `page` from `owner`; an element left empty leaves its parent.
fn release(document: &mut Document, owner: ObjRef, page: ObjRef, id: i64, touched: &mut Touched) -> Result<(), ErrorBody> {
    let kept_on = || refused("tag_element_kept", "The content belongs to a list, table or other structure that cannot give it up; nothing was changed.");
    let roles = Roles::new(document).ok_or_else(unsupported_tree)?;
    let role = roles.of(owner);
    let d = document.dict(&Object::Ref(owner)).ok_or_else(unsupported_tree)?;
    let own = d.reference(b"Pg");
    let parent = d.reference(b"P").ok_or_else(unsupported_tree)?;
    let mut kids = kid_list(document, &d);
    let before = kids.len();
    kids.retain(|k| match k {
        Object::Int(n) => !(*n == id && own == Some(page)),
        o => !document.dict(o).is_some_and(|m| m.name(b"Type") == Some(b"MCR") && m.int(b"MCID") == Some(id) && m.reference(b"Pg").or(own) == Some(page)),
    });
    if kids.len() + 1 != before {
        return Err(unsupported_tree());
    }
    if kids.is_empty() {
        if !RELEASABLE.contains(&role.as_slice()) || d.contains(b"ID") {
            return Err(kept_on());
        }
        let p = document.dict(&Object::Ref(parent)).ok_or_else(unsupported_tree)?;
        let mut siblings = kid_list(document, &p);
        siblings.retain(|k| k.as_ref() != Some(owner));
        document.update_dict(parent, |p| p.set(b"K".to_vec(), Object::Array(siblings))).map_err(|_| unsupported_tree())?;
        document.update_dict(owner, |d| drop(d.remove(b"K"))).map_err(|_| unsupported_tree())?;
        touched.insert(parent.num);
    } else {
        document.update_dict(owner, |d| d.set(b"K".to_vec(), Object::Array(kids))).map_err(|_| unsupported_tree())?;
    }
    touched.insert(owner.num);
    Ok(())
}

impl Tag {
    /// The new element (for a list item, its body) in its place in the tree.
    #[allow(clippy::too_many_arguments)]
    fn attach(&self, document: &mut Document, page: &Page, d: &Drawn, chosen: &[usize], role: &str, kids: Vec<Object>, touched: &mut Touched) -> Result<ObjRef, ErrorBody> {
        let at = chosen.iter().map(|n| d.items[*n].0.1).reduce(|mut a, b| {
            hull(&mut a, b[0], b[1]);
            hull(&mut a, b[2], b[3]);
            a
        });
        let at = at.ok_or_else(unsupported_content)?;
        let others: Vec<_> = d.items.iter().enumerate().filter(|(n, _)| !chosen.contains(n)).map(|(_, i)| i.0.clone()).collect();
        let tagged = tagged_boxes(document, page, &others, &d.state);
        let alt = self.alt.as_deref();
        let roles = Roles::new(document).ok_or_else(unsupported_tree)?;
        match role {
            "TD" | "TH" => {
                let no_table = || refused("tag_cell_no_table", "A table cell can only be added to a row of an existing table beside it; nothing was changed.");
                let level = |b: &[f64; 4]| b[1] < at[3] && b[3] > at[1];
                let rows: BTreeSet<(u32, u16)> = tagged.iter().filter(|t| level(&t.1)).filter_map(|t| roles.up(t.0, &[b"TR"])).map(|r| (r.num, r.generation)).collect();
                let [(num, generation)] = rows.into_iter().collect::<Vec<_>>()[..] else { return Err(no_table()) };
                let row = ObjRef::new(num, generation);
                let cell = |e: ObjRef| roles.up(e, &[b"TD", b"TH"]).filter(|c| roles.parent(*c) == Some(row));
                let beside = |left: bool| {
                    tagged
                        .iter()
                        .filter(|t| level(&t.1) && (t.1[0] < at[0]) == left)
                        .filter_map(|t| Some((cell(t.0)?, t.1[0])))
                        .min_by(|a, b| (a.1 - at[0]).abs().total_cmp(&(b.1 - at[0]).abs()))
                        .map(|c| (c.0, left))
                };
                let anchor = beside(true).or_else(|| beside(false)).ok_or_else(no_table)?;
                element(document, Place { parent: row, anchor: Some(anchor) }, role, Some(page.obj), kids, alt, touched)
            }
            "LI" => {
                let spot = place(&roles, &tagged, at)?;
                let list = spot.anchor.filter(|(e, after)| *after && roles.of(*e) == b"L").map(|a| a.0);
                let list = match list {
                    Some(list) => list,
                    None => element(document, spot, "L", None, Vec::new(), None, touched)?,
                };
                let item = element(document, Place { parent: list, anchor: None }, "LI", None, Vec::new(), None, touched)?;
                element(document, Place { parent: item, anchor: None }, "LBody", Some(page.obj), kids, alt, touched)
            }
            _ => {
                let spot = place(&roles, &tagged, at)?;
                element(document, spot, role, Some(page.obj), kids, alt, touched)
            }
        }
    }
}

/// The machine checks, as a bounded list. `opened` is the document as it was opened, to tell old findings from new.
pub(crate) fn findings(document: &Document, opened: Option<&Document>, control: Option<&ExecutionControl>) -> Result<(Vec<Value>, bool), ErrorBody> {
    use pdfcraft_a11y::{Options, Rule, Status, check};
    let run = |d: &Document| {
        check(d, &Options::default())
            .results
            .into_iter()
            .filter(|r| r.status == Status::Failed)
            .flat_map(|r| r.findings.into_iter().map(move |f| (r.rule, f)))
    };
    let checkpoint = || control.map_or(Ok(()), ExecutionControl::check);
    checkpoint()?;
    let found: Vec<_> = run(document).collect();
    checkpoint()?;
    let old: Option<HashSet<(Rule, Option<usize>, Option<ObjRef>, String)>> = opened.map(|d| run(d).map(|(r, f)| (r, f.page, f.object, f.message)).collect());
    checkpoint()?;
    let pages = pdfcraft_model::pages(document);
    let tags = pdfcraft_a11y::tags(document);
    let owners = owners(document);
    let mut scans: HashMap<usize, Option<Drawn>> = HashMap::new();
    let total = found.len();
    let out = found
        .into_iter()
        .take(MAX_FINDINGS)
        .enumerate()
        .map(|(n, (rule, f))| {
            let page = f.page.or_else(|| f.object.and_then(|o| tags.iter().find(|t| t.object == o)).and_then(|t| t.page));
            let shown = page.and_then(|i| {
                let p = pages.get(i)?;
                let native = f.bbox.or_else(|| {
                    let element = f.object?;
                    let d = scans.entry(i).or_insert_with(|| drawn(document, p, control).ok()).as_ref()?;
                    d.items
                        .iter()
                        .filter(|((range, _), _)| d.state[*range.start()].mcid.is_some_and(|(id, _)| owners.marks.get(&(p.obj, id)).is_some_and(|o| o.contains(&element))))
                        .map(|i| i.0.1)
                        .reduce(|mut a, b| {
                            hull(&mut a, b[0], b[1]);
                            hull(&mut a, b[2], b[3]);
                            a
                        })
                })?;
                crate::overlay::displayed_box(p, document, native).ok()
            });
            let severity = if matches!(rule, Rule::TaggedPdf | Rule::TaggedContent | Rule::TaggedFormFields | Rule::TaggedAnnotations | Rule::FiguresAltText | Rule::PrimaryLanguage | Rule::Title | Rule::ImageOnly) {
                "error"
            } else {
                "warning"
            };
            let at_open = old.as_ref().map(|o| o.contains(&(rule, f.page, f.object, f.message.clone())));
            json!({"id": format!("{}:{n}", rule.id()), "rule": rule.id(), "severity": severity, "message": f.message,
                "page": page, "box": shown, "element": f.object.map(|o| o.num), "at_open": at_open})
        })
        .collect();
    Ok((out, total > MAX_FINDINGS))
}

#[cfg(test)]
#[path = "tagging_tests.rs"]
mod tests;
