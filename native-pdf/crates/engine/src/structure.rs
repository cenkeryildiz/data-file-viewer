//! The logical structure (tag tree): a bounded read in reading order, and verified edits of one
//! element's text properties, its heading level, or its place among its siblings. The tag
//! listing, property setter and sibling move come from the pinned `pdfcraft-a11y`; this module
//! adds the linkage checks, the role-map guard and the readback. `/K`, `/P`, `/Pg`, `/A`,
//! `/ID`, the ParentTree and all page content are never rewritten by these edits.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, REFUSED},
};
use pdfcraft_a11y::{TagError, TagInfo, TagPlacement, TagProperty, move_tag, set_tag_property, tags};
use pdfcraft_cos::{Dict, Document, ObjRef, Object};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub const KINDS: [&str; 4] = ["tag.update", "tag.move", "tag.make", "tag.artifact"];
const DEFAULT_LIMIT: usize = 200;
const MAX_LIMIT: usize = 500;
const MAX_CHILDREN: usize = 100;
const MAX_TEXT: usize = 65_536;
/// The roles a `tag.update` may switch between: the heading levels and a paragraph.
const ROLES: [&str; 7] = ["H1", "H2", "H3", "H4", "H5", "H6", "P"];

fn unsupported() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "The tag tree is malformed or ambiguous around this element. The document was left unchanged.",
    )
    .reason("structure_unsupported")
}

fn tree_root(doc: &Document) -> Option<(ObjRef, Dict)> {
    let catalog = doc.dict(&Object::Ref(doc.root()?))?;
    let r = catalog.reference(b"StructTreeRoot")?;
    Some((r, doc.dict(&Object::Ref(r))?))
}

pub(crate) fn role_map(doc: &Document) -> Dict {
    tree_root(doc)
        .and_then(|(_, root)| root.get(b"RoleMap").and_then(|m| doc.dict(m)))
        .unwrap_or_default()
}

/// A role followed through the role map to the name the map ends at.
pub(crate) fn standard(doc: &Document, map: &Dict, role: &[u8]) -> Vec<u8> {
    let mut role = role.to_vec();
    for _ in 0..12 {
        match map.get(&role).map(|o| doc.resolve(o)).and_then(|o| o.as_name().map(<[u8]>::to_vec)) {
            Some(next) if next != role => role = next,
            _ => break,
        }
    }
    role
}

pub(crate) fn children(doc: &Document, d: &Dict, page: Option<usize>, index: &HashMap<ObjRef, usize>) -> (Vec<Value>, bool) {
    let at = |m: &Dict| m.reference(b"Pg").and_then(|p| index.get(&p).copied()).or(page);
    let content = |m: &Dict| match m.name(b"Type") {
        Some(b"MCR") => Some(json!({"page": at(m), "mcid": m.int(b"MCID")})),
        Some(b"OBJR") => Some(json!({"page": at(m), "obj": m.reference(b"Obj").map(|r| r.num)})),
        _ => None,
    };
    let items = match d.get(b"K") {
        Some(Object::Array(a)) => a.clone(),
        Some(o) => vec![o.clone()],
        None => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items.iter().take(MAX_CHILDREN) {
        let node = match item {
            Object::Int(n) => Some(json!({"page": page, "mcid": n})),
            Object::Dict(m) if m.contains(b"S") => Some(json!({"inline": String::from_utf8_lossy(m.name(b"S").unwrap_or(b""))})),
            Object::Dict(m) => content(m),
            Object::Ref(r) => doc.dict(item).and_then(|m| if m.contains(b"S") { Some(json!({"element": r.num})) } else { content(&m) }),
            _ => None,
        };
        out.extend(node);
    }
    (out, items.len() > MAX_CHILDREN)
}

/// `get_structure`: tag-tree elements in reading order, `limit` per call from `cursor`.
pub fn read(doc: &Document, params: &Map<String, Value>, token: &str, layout: &str, revision: u64) -> Result<Value, ErrorBody> {
    let number = |key: &str| params.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
    let (cursor, limit) = (number("cursor").unwrap_or(0), number("limit").unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT));
    let all = tags(doc);
    let map = role_map(doc);
    let index: HashMap<ObjRef, usize> = pdfcraft_model::pages(doc).iter().enumerate().map(|(i, p)| (p.obj, i)).collect();
    let nodes: Vec<Value> = all
        .iter()
        .enumerate()
        .skip(cursor)
        .take(limit)
        .map(|(order, t)| {
            let d = doc.dict(&Object::Ref(t.object)).unwrap_or_default();
            let role = standard(doc, &map, t.kind.as_bytes());
            let level = match role.as_slice() {
                [b'H', n @ b'1'..=b'6'] => Some(n - b'0'),
                _ => None,
            };
            let (kids, more) = children(doc, &d, t.page, &index);
            json!({"id": t.object.num, "parent": t.parent.map(|p| p.num), "depth": t.depth, "order": order,
                "role": t.kind, "standard_role": String::from_utf8_lossy(&role), "level": level,
                "title": t.title, "actual_text": t.actual_text, "alt": t.alt, "lang": t.language, "page": t.page,
                "children": kids, "children_truncated": more})
        })
        .collect();
    let next = (cursor + nodes.len() < all.len()).then_some(cursor + nodes.len());
    let marked = doc
        .root()
        .and_then(|r| doc.dict(&Object::Ref(r)))
        .and_then(|c| c.get(b"MarkInfo").and_then(|m| doc.dict(m)))
        .is_some_and(|m| matches!(m.get(b"Marked"), Some(Object::Bool(true))));
    Ok(json!({"nodes": nodes, "total": all.len(), "cursor": cursor, "next_cursor": next, "truncated": next.is_some(),
        "has_tree": tree_root(doc).is_some(), "marked": marked, "doc": token, "layout": layout, "revision": revision}))
}

/// The element `num` in the tree, which must be listed once and be linked both ways: its `/P`
/// is the parent that reaches it, and that parent's `/K` lists it exactly once.
fn locate(doc: &Document, all: &[TagInfo], num: u32) -> Result<TagInfo, ErrorBody> {
    let mut hits = all.iter().filter(|t| t.object.num == num);
    let info = hits.next().filter(|_| hits.next().is_none()).ok_or_else(unsupported)?;
    let d = doc.dict(&Object::Ref(info.object)).ok_or_else(unsupported)?;
    let parent = d.reference(b"P").ok_or_else(unsupported)?;
    if info.parent.or_else(|| tree_root(doc).map(|(r, _)| r)) != Some(parent) {
        return Err(unsupported());
    }
    let owner = doc.dict(&Object::Ref(parent)).ok_or_else(unsupported)?;
    let listed = match owner.get(b"K") {
        Some(Object::Array(a)) => a.iter().filter(|o| o.as_ref() == Some(info.object)).count(),
        Some(Object::Ref(r)) => usize::from(*r == info.object),
        _ => 0,
    };
    if listed == 1 { Ok(info.clone()) } else { Err(unsupported()) }
}

fn id_arg(command: &Map<String, Value>, key: &str) -> Result<u32, ErrorBody> {
    command
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
        .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, format!("Give the tag's `{key}`.")))
}

pub struct Update {
    id: u32,
    /// New values; an empty text removes the property.
    props: Vec<(TagProperty, String)>,
}

impl Update {
    pub fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let invalid = |m: &str| ErrorBody::new(INVALID_ARGUMENT, m.to_owned());
        let mut props = Vec::new();
        for (key, prop) in [
            ("alt", TagProperty::AlternateText),
            ("actual_text", TagProperty::ActualText),
            ("title", TagProperty::Title),
            ("lang", TagProperty::Language),
            ("role", TagProperty::Type),
        ] {
            let Some(value) = command.get(key).filter(|v| !v.is_null()) else { continue };
            let s = value.as_str().filter(|s| s.len() <= MAX_TEXT && !s.contains('\0')).ok_or_else(|| invalid("A tag property is a bounded string."))?;
            let ok = match prop {
                // A language tag: letters, digits and hyphens, starting with a letter.
                TagProperty::Language => s.is_empty() || (s.len() <= 35 && s.starts_with(|c: char| c.is_ascii_alphabetic()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')),
                TagProperty::Type => ROLES.contains(&s),
                _ => true,
            };
            if !ok {
                return Err(invalid(if prop == TagProperty::Type { "A role change is between H1 to H6 and P." } else { "Not a language tag." }));
            }
            props.push((prop, s.to_owned()));
        }
        if props.is_empty() {
            return Err(invalid("Give alt, actual_text, title, lang or role."));
        }
        Ok(Self { id: id_arg(command, "id")?, props })
    }
}

/// The property as `tags` reports it after `value` was stored.
fn stored(info: &mut TagInfo, prop: TagProperty, value: &str) {
    let text = (!value.is_empty()).then(|| value.to_owned());
    match prop {
        TagProperty::AlternateText => info.alt = text,
        TagProperty::ActualText => info.actual_text = text,
        TagProperty::Title => info.title = text,
        TagProperty::Language => info.language = text,
        TagProperty::Type => info.kind = value.to_owned(),
    }
}

fn without(d: &Dict, keys: &[&[u8]]) -> Dict {
    let mut d = d.clone();
    keys.iter().for_each(|k| drop(d.remove(k)));
    d
}

impl Mutation for Update {
    fn label(&self) -> &str {
        "tag.update"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let info = locate(doc, &tags(doc), self.id)?;
        let mut want = info.clone();
        self.props.iter().for_each(|(p, v)| stored(&mut want, *p, v));
        if want == info {
            return Ok(None);
        }
        if let Some((_, role)) = self.props.iter().find(|(p, v)| *p == TagProperty::Type && *v != info.kind) {
            // Only a heading or paragraph that the role map leaves alone changes level.
            let map = role_map(doc);
            if !ROLES.contains(&info.kind.as_str()) || map.contains(info.kind.as_bytes()) || map.contains(role.as_bytes()) {
                return Err(unsupported());
            }
        }
        for (prop, value) in &self.props {
            set_tag_property(doc, info.object, *prop, Some(value)).map_err(|_| unsupported())?;
        }
        let mut allowed = AllowedChanges::default();
        allowed.objects.insert(info.object.num);
        let mut fields = Map::new();
        fields.insert("tag".into(), json!(self.id));
        Ok(Some(Staged { allowed, fields }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = || failure("structure_readback", "The saved tag tree did not read back as requested.");
        let (a, b) = (tags(before), tags(after));
        let target = locate(before, &a, self.id)?.object;
        if a.len() != b.len() {
            return Err(bad());
        }
        for (old, new) in a.iter().zip(&b) {
            let mut want = old.clone();
            if old.object == target {
                self.props.iter().for_each(|(p, v)| stored(&mut want, *p, v));
            }
            if *new != want {
                return Err(bad());
            }
        }
        const TOUCHED: [&[u8]; 5] = [b"S", b"T", b"ActualText", b"Alt", b"Lang"];
        let dict = |d: &Document| d.dict(&Object::Ref(target)).map(|d| without(&d, &TOUCHED));
        if dict(before) != dict(after) || locate(after, &b, self.id).is_err() {
            return Err(bad());
        }
        Ok(())
    }
}

pub struct Move {
    id: u32,
    anchor: u32,
    placement: TagPlacement,
}

impl Move {
    pub fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let placement = match command.get("placement").and_then(Value::as_str) {
            Some("before") => TagPlacement::Before,
            Some("after") => TagPlacement::After,
            _ => return Err(ErrorBody::new(INVALID_ARGUMENT, "`placement` is before or after.")),
        };
        let (id, anchor) = (id_arg(command, "id")?, id_arg(command, "anchor")?);
        if id == anchor {
            return Err(ErrorBody::new(INVALID_ARGUMENT, "A tag cannot be placed beside itself."));
        }
        Ok(Self { id, anchor, placement })
    }
}

fn kids(doc: &Document, parent: ObjRef) -> Option<(Vec<Object>, Dict)> {
    let d = doc.dict(&Object::Ref(parent))?;
    match d.get(b"K")? {
        Object::Array(a) => Some((a.clone(), without(&d, &[b"K"]))),
        _ => None,
    }
}

impl Mutation for Move {
    fn label(&self) -> &str {
        "tag.move"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let all = tags(doc);
        let (tag, anchor) = (locate(doc, &all, self.id)?, locate(doc, &all, self.anchor)?);
        let parent = doc_parent(doc, tag.object).ok_or_else(unsupported)?;
        if doc_parent(doc, anchor.object) != Some(parent) {
            return Err(unsupported());
        }
        match move_tag(doc, tag.object, anchor.object, self.placement) {
            Ok(()) => {}
            // Already beside the anchor in the requested order: nothing to save.
            Err(TagError::AlreadyThere) => return Ok(None),
            Err(_) => return Err(unsupported()),
        }
        let mut allowed = AllowedChanges::default();
        allowed.objects.insert(parent.num);
        let mut fields = Map::new();
        fields.insert("parent".into(), json!(parent.num));
        Ok(Some(Staged { allowed, fields }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = || failure("structure_readback", "The saved reading order did not read back as requested.");
        let all = tags(before);
        let tag = locate(before, &all, self.id)?;
        let anchor = locate(before, &all, self.anchor)?.object;
        let parent = doc_parent(before, tag.object).ok_or_else(bad)?;
        let ((old, old_rest), (new, new_rest)) = (kids(before, parent).ok_or_else(bad)?, kids(after, parent).ok_or_else(bad)?);
        let at = |k: &[Object], r: ObjRef| k.iter().position(|o| o.as_ref() == Some(r));
        let (Some(t), Some(a)) = (at(&new, tag.object), at(&new, anchor)) else { return Err(bad()) };
        let placed = match self.placement {
            TagPlacement::Before => t + 1 == a,
            TagPlacement::After => a + 1 == t,
        };
        let rest = |k: &[Object]| k.iter().filter(|o| o.as_ref() != Some(tag.object)).cloned().collect::<Vec<_>>();
        // Same parent properties and the same siblings in the same relative order.
        if !placed || old_rest != new_rest || rest(&old) != rest(&new) || old.len() != new.len() || tags(after).len() != all.len() {
            return Err(bad());
        }
        Ok(())
    }
}

fn doc_parent(doc: &Document, obj: ObjRef) -> Option<ObjRef> {
    doc.dict(&Object::Ref(obj))?.reference(b"P")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A tagged page: Document (6) holding H1 (7), P (8), P (9); the root is object 5.
    fn pdf(role_map: &str) -> Document {
        let content = "/H1 <</MCID 0>> BDC BT 0 0 Td ET EMC /P <</MCID 1>> BDC BT 0 0 Td ET EMC /P <</MCID 2>> BDC BT 0 0 Td ET EMC";
        let objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /StructParents 0 /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            format!("<< /Type /StructTreeRoot /K 6 0 R {role_map} /ParentTree << /Nums [0 [7 0 R 8 0 R 9 0 R]] >> >>"),
            "<< /Type /StructElem /S /Document /P 5 0 R /K [7 0 R 8 0 R 9 0 R] >>".into(),
            "<< /Type /StructElem /S /H1 /P 6 0 R /Pg 3 0 R /K 0 >>".into(),
            "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 1 >>".into(),
            "<< /Type /StructElem /S /P /P 6 0 R /Pg 3 0 R /K 2 /Alt (old) >>".into(),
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
        Document::open(Arc::new(out)).unwrap()
    }

    fn run(doc: &Document, m: &dyn Mutation) -> Result<Document, ErrorBody> {
        let mut staged = doc.clone();
        if m.apply(&mut staged, None)?.is_none() {
            return Ok(doc.clone());
        }
        let bytes = pdfcraft_cos::write_incremental(&staged, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(Arc::new(bytes)).unwrap();
        m.check(doc, &after)?;
        Ok(after)
    }

    fn update(doc: &Document, command: Value) -> Result<Document, ErrorBody> {
        run(doc, &Update::parse(command.as_object().unwrap())?)
    }

    #[test]
    fn reads_reading_order_levels_and_content_links() {
        let v = read(&pdf(""), &json!({"limit": 2}).as_object().unwrap().clone(), "d", "l", 1).unwrap();
        assert_eq!((v["total"].as_u64(), v["truncated"].as_bool(), v["next_cursor"].as_u64()), (Some(4), Some(true), Some(2)));
        assert_eq!(v["nodes"][1]["level"], 1);
        assert_eq!(v["nodes"][1]["children"], json!([{"page": 0, "mcid": 0}]));
        assert_eq!(v["nodes"][0]["children"], json!([{"element": 7}, {"element": 8}, {"element": 9}]));
    }

    #[test]
    fn updates_text_and_heading_level_and_leaves_links_alone() {
        let doc = pdf("");
        let after = update(&doc, json!({"kind": "tag.update", "id": 9, "alt": "", "title": "Intro", "lang": "en-GB"})).unwrap();
        let t = tags(&after);
        assert_eq!((t[3].alt.clone(), t[3].title.clone(), t[3].language.clone()), (None, Some("Intro".into()), Some("en-GB".into())));
        let after = update(&doc, json!({"kind": "tag.update", "id": 7, "role": "H2"})).unwrap();
        assert_eq!(tags(&after)[1].kind, "H2");
        assert_eq!(doc.dict(&Object::Ref(ObjRef::new(5, 0))), after.dict(&Object::Ref(ObjRef::new(5, 0))));
    }

    #[test]
    fn refuses_other_roles_role_map_clashes_and_unknown_tags() {
        let doc = pdf("");
        assert!(update(&doc, json!({"kind": "tag.update", "id": 6, "role": "H1"})).is_err());
        assert!(update(&doc, json!({"kind": "tag.update", "id": 99, "alt": "x"})).is_err());
        assert!(Update::parse(json!({"kind": "tag.update", "id": 7, "role": "Table"}).as_object().unwrap()).is_err());
        let mapped = pdf("/RoleMap << /H2 /P >>");
        assert_eq!(update(&mapped, json!({"kind": "tag.update", "id": 7, "role": "H2"})).err().unwrap().reason, "structure_unsupported");
    }

    #[test]
    fn moves_a_tag_among_its_siblings_only() {
        let doc = pdf("");
        let after = run(&doc, &Move::parse(json!({"kind": "tag.move", "id": 9, "anchor": 7, "placement": "before"}).as_object().unwrap()).unwrap()).unwrap();
        let order: Vec<u32> = tags(&after).iter().map(|t| t.object.num).collect();
        assert_eq!(order, [6, 9, 7, 8]);
        let same = Move::parse(json!({"kind": "tag.move", "id": 7, "anchor": 8, "placement": "before"}).as_object().unwrap()).unwrap();
        assert!(run(&doc, &same).is_ok());
        let across = Move::parse(json!({"kind": "tag.move", "id": 7, "anchor": 6, "placement": "after"}).as_object().unwrap()).unwrap();
        assert_eq!(run(&doc, &across).err().unwrap().reason, "structure_unsupported");
    }
}
