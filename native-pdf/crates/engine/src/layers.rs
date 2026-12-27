//! Optional-content layers: names, initial visibility, lock and order read from `/OCProperties`,
//! and a verified edit of a layer's name and default visibility. Only the layer's own dictionary
//! and the default configuration `/D` change; page content, `/OC` memberships and every other
//! layer stay byte-identical.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND, REFUSED, RESOURCE_LIMIT},
};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};

pub const KINDS: [&str; 1] = ["layer.set"];
/// Layers a read lists; the edit scans every layer up to `HARD_LIMIT`.
const LISTED: usize = 1000;
const HARD_LIMIT: usize = 100_000;
const MAX_NAME: usize = 1024;
const MAX_DEPTH: usize = 32;

fn unsupported() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "The document's optional-content layers are malformed or ambiguous. It was left unchanged.",
    )
    .reason("layer_unsupported")
}

#[derive(Clone, Debug, PartialEq)]
struct Layer {
    obj: ObjRef,
    name: String,
    visible: bool,
    locked: bool,
    order: Option<usize>,
}

struct Layers {
    items: Vec<Layer>,
    base_on: bool,
    /// The default configuration, as stored.
    d: Dict,
    truncated: bool,
}

/// Object references in an array that may be direct or indirect; anything else is malformed.
fn refs(doc: &Document, d: &Dict, key: &[u8]) -> Result<Vec<Object>, ErrorBody> {
    match d.get(key).map(|o| doc.resolve(o)) {
        None => Ok(Vec::new()),
        Some(a) => match a.as_ref() {
            Object::Array(a) if a.len() <= HARD_LIMIT => Ok(a.clone()),
            Object::Null => Ok(Vec::new()),
            _ => Err(unsupported()),
        },
    }
}

/// The groups of an `/Order` array, nested arrays read in place; string labels take no position.
fn order_refs(items: &[Object], depth: usize, out: &mut Vec<ObjRef>) -> Result<(), ErrorBody> {
    if depth > MAX_DEPTH || out.len() > HARD_LIMIT {
        return Err(unsupported());
    }
    for item in items {
        match item {
            Object::Ref(r) => out.push(*r),
            Object::Array(a) => order_refs(a, depth + 1, out)?,
            _ => {}
        }
    }
    Ok(())
}

fn read(doc: &Document, limit: usize) -> Result<Layers, ErrorBody> {
    let root = doc.root().ok_or_else(unsupported)?;
    let catalog = doc.dict(&Object::Ref(root)).ok_or_else(unsupported)?;
    let empty = Layers { items: Vec::new(), base_on: true, d: Dict::new(), truncated: false };
    let Some(ocp) = catalog.get(b"OCProperties") else { return Ok(empty) };
    let ocp = doc.dict(ocp).ok_or_else(unsupported)?;
    let d = match ocp.get(b"D") {
        None => Dict::new(),
        Some(d) => doc.dict(d).ok_or_else(unsupported)?,
    };
    let base_on = d.name(b"BaseState") != Some(b"OFF");
    let set = |key: &[u8]| -> Result<HashSet<ObjRef>, ErrorBody> {
        Ok(refs(doc, &d, key)?.iter().filter_map(Object::as_ref).collect())
    };
    let (on, off, locked) = (set(b"ON")?, set(b"OFF")?, set(b"Locked")?);
    let mut walked = Vec::new();
    order_refs(&refs(doc, &d, b"Order")?, 0, &mut walked)?;
    let mut order = std::collections::HashMap::new();
    for (i, r) in walked.into_iter().enumerate() {
        order.entry(r).or_insert(i);
    }
    let all = refs(doc, &ocp, b"OCGs")?;
    if all.len() > HARD_LIMIT {
        return Err(ErrorBody::new(RESOURCE_LIMIT, "The document has too many layers.").reason("layer_limit"));
    }
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    for entry in &all {
        let Object::Ref(r) = entry else { return Err(unsupported()) };
        let g = doc.dict(entry).ok_or_else(unsupported)?;
        if !seen.insert(*r) || g.name(b"Type").is_some_and(|t| t != b"OCG") {
            return Err(unsupported());
        }
        let name = match g.get(b"Name").map(|n| doc.resolve(n)) {
            Some(n) => n.as_string().map(PdfString::to_text).ok_or_else(unsupported)?,
            None => String::new(),
        };
        let visible = if base_on { !off.contains(r) } else { on.contains(r) };
        items.push(Layer { obj: *r, name, visible, locked: locked.contains(r), order: order.get(r).copied() });
    }
    let truncated = items.len() > limit;
    items.truncate(limit);
    Ok(Layers { items, base_on, d, truncated })
}

/// `list_layers`: every optional-content group with its default visibility, lock and order.
pub fn list(doc: &Document, token: &str, layout: &str, revision: u64) -> Result<Value, ErrorBody> {
    let layers = read(doc, LISTED)?;
    let rows: Vec<Value> = layers
        .items
        .iter()
        .map(|l| json!({"id": l.obj.num, "name": l.name, "visible": l.visible, "locked": l.locked, "order": l.order}))
        .collect();
    Ok(json!({"layers": rows, "base_state": if layers.base_on { "ON" } else { "OFF" },
        "truncated": layers.truncated, "doc": token, "layout": layout, "revision": revision}))
}

/// The object to rewrite and the keys leading from it to the default configuration.
fn d_path(doc: &Document) -> Result<(ObjRef, Vec<&'static [u8]>), ErrorBody> {
    let root = doc.root().ok_or_else(unsupported)?;
    let catalog = doc.dict(&Object::Ref(root)).ok_or_else(unsupported)?;
    let (holder, mut path, ocp) = match catalog.get(b"OCProperties").ok_or_else(unsupported)? {
        Object::Ref(r) => (*r, Vec::new(), doc.dict(&Object::Ref(*r)).ok_or_else(unsupported)?),
        Object::Dict(d) => (root, vec![b"OCProperties".as_slice()], d.clone()),
        _ => return Err(unsupported()),
    };
    match ocp.get(b"D") {
        Some(Object::Ref(d)) => Ok((*d, Vec::new())),
        Some(Object::Dict(_)) => {
            path.push(b"D");
            Ok((holder, path))
        }
        _ => Err(unsupported()),
    }
}

pub struct LayerSet {
    id: u32,
    name: Option<String>,
    visible: Option<bool>,
}

impl LayerSet {
    pub fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let invalid = |m: &str| ErrorBody::new(INVALID_ARGUMENT, m.to_owned());
        let id = command
            .get("id")
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(|| invalid("Give the layer's id."))?;
        let name = match command.get("name") {
            None | Some(Value::Null) => None,
            Some(Value::String(s))
                if !s.is_empty() && s.len() <= MAX_NAME && !s.chars().any(char::is_control) =>
            {
                Some(s.clone())
            }
            _ => return Err(invalid("A layer name is 1 to 1024 printable characters.")),
        };
        let visible = match command.get("visible") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            _ => return Err(invalid("`visible` is true or false.")),
        };
        if name.is_none() && visible.is_none() {
            return Err(invalid("Give a new name or a default visibility."));
        }
        Ok(Self { id, name, visible })
    }
}

impl Mutation for LayerSet {
    fn label(&self) -> &str {
        "layer.set"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let layers = read(doc, HARD_LIMIT)?;
        let layer = layers
            .items
            .iter()
            .find(|l| l.obj.num == self.id)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such layer."))?;
        let rename = self.name.as_ref().filter(|n| **n != layer.name);
        let show = self.visible.filter(|v| *v != layer.visible);
        if show.is_some() && layer.locked {
            return Err(ErrorBody::new(REFUSED, "This layer is locked; its visibility was left unchanged.")
                .reason("layer_locked"));
        }
        if rename.is_none() && show.is_none() {
            return Ok(None);
        }
        let mut allowed = AllowedChanges::default();
        if let Some(name) = rename {
            let name = PdfString::text(name);
            doc.update_dict(layer.obj, |g| g.set(b"Name".to_vec(), Object::String(name)))
                .map_err(|_| unsupported())?;
            allowed.objects.insert(layer.obj.num);
        }
        if let Some(visible) = show {
            let drop_layer = |a: Vec<Object>| -> Vec<Object> {
                a.into_iter().filter(|o| o.as_ref() != Some(layer.obj)).collect()
            };
            let (on, off) = (refs(doc, &layers.d, b"ON")?, refs(doc, &layers.d, b"OFF")?);
            let (mut new_on, mut new_off) = (drop_layer(on.clone()), drop_layer(off.clone()));
            // Only a layer that differs from the base state is listed.
            if layers.base_on && !visible {
                new_off.push(Object::Ref(layer.obj));
            } else if !layers.base_on && visible {
                new_on.push(Object::Ref(layer.obj));
            }
            let (holder, path) = d_path(doc)?;
            doc.update_dict(holder, |top| {
                let mut d = top;
                for key in &path {
                    match d.get_mut(key) {
                        Some(Object::Dict(next)) => d = next,
                        _ => return,
                    }
                }
                if new_on != on {
                    d.set(b"ON".to_vec(), Object::Array(std::mem::take(&mut new_on)));
                }
                if new_off != off {
                    d.set(b"OFF".to_vec(), Object::Array(std::mem::take(&mut new_off)));
                }
            })
            .map_err(|_| unsupported())?;
            allowed.objects.insert(holder.num);
            allowed.pages = (0..pdfcraft_model::pages(doc).len()).collect::<BTreeSet<_>>();
        }
        let mut fields = Map::new();
        fields.insert("layer".into(), json!(self.id));
        Ok(Some(Staged { allowed, fields }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = || failure("layer_readback", "The saved layers did not read back as requested.");
        let (a, b) = (read(before, HARD_LIMIT)?, read(after, HARD_LIMIT)?);
        if a.items.len() != b.items.len() || a.base_on != b.base_on {
            return Err(bad());
        }
        for (old, new) in a.items.iter().zip(&b.items) {
            let mut want = old.clone();
            if old.obj.num == self.id {
                want.name = self.name.clone().unwrap_or(want.name);
                want.visible = self.visible.unwrap_or(want.visible);
            }
            if *new != want {
                return Err(bad());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Page 1 draws content in layer 5 (`/OC /L1 BDC`); layer 6 starts hidden.
    fn pdf(locked: bool) -> Document {
        let content = "/OC /L1 BDC 0 0 10 10 re f EMC";
        let lock = if locked { "/Locked [5 0 R]" } else { "" };
        let objects: Vec<String> = vec![
            format!("<< /Type /Catalog /Pages 2 0 R /OCProperties << /OCGs [5 0 R 6 0 R] /D << /Order [5 0 R [(Group) 6 0 R]] /OFF [6 0 R] {lock} >> >> >>"),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Properties << /L1 5 0 R >> >> /Contents 4 0 R >>".into(),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /OCG /Name (Base) >>".into(),
            "<< /Type /OCG /Name (Notes) >>".into(),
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

    fn run(doc: &Document, command: Value) -> Result<Document, ErrorBody> {
        let m = LayerSet::parse(command.as_object().unwrap())?;
        let mut staged = doc.clone();
        if m.apply(&mut staged, None)?.is_none() {
            return Ok(doc.clone());
        }
        let bytes = pdfcraft_cos::write_incremental(&staged, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(Arc::new(bytes)).unwrap();
        m.check(doc, &after)?;
        Ok(after)
    }

    #[test]
    fn lists_names_visibility_and_order() {
        let l = read(&pdf(true), 10).unwrap();
        let rows: Vec<_> = l.items.iter().map(|l| (l.obj.num, l.name.as_str(), l.visible, l.locked, l.order)).collect();
        assert_eq!(rows, [(5, "Base", true, true, Some(0)), (6, "Notes", false, false, Some(1))]);
        assert!(read(&pdf(true), 1).unwrap().truncated);
    }

    #[test]
    fn sets_name_and_visibility_without_touching_content() {
        let doc = pdf(false);
        let after = run(&doc, json!({"kind": "layer.set", "id": 6, "name": "Comments", "visible": true})).unwrap();
        let l = read(&after, 10).unwrap();
        assert_eq!((l.items[1].name.as_str(), l.items[1].visible), ("Comments", true));
        assert!(l.items[0].visible);
        let page = |d: &Document| pdfcraft_model::pages(d)[0].dict.clone();
        assert_eq!(page(&doc), page(&after));
        let hidden = run(&after, json!({"kind": "layer.set", "id": 5, "visible": false})).unwrap();
        assert!(!read(&hidden, 10).unwrap().items[0].visible);
    }

    #[test]
    fn refuses_locked_unknown_and_empty_requests() {
        let doc = pdf(true);
        assert_eq!(run(&doc, json!({"kind": "layer.set", "id": 5, "visible": false})).err().unwrap().reason, "layer_locked");
        assert!(run(&doc, json!({"kind": "layer.set", "id": 99, "visible": false})).is_err());
        assert!(LayerSet::parse(json!({"kind": "layer.set", "id": 5}).as_object().unwrap()).is_err());
        assert!(run(&doc, json!({"kind": "layer.set", "id": 5, "name": "Base"})).is_ok());
    }
}
