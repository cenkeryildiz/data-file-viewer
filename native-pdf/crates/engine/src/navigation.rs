//! Bounded read-only adapters over the pinned COS/model/organize APIs. PDF actions
//! are classified as data only; this module never executes actions or opens URIs.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, NOT_FOUND, RESOURCE_LIMIT};
use pdfcraft_cos::{Dict, Document, ObjRef, Object};
use pdfcraft_model::Page;
use pdfcraft_organize::{LabelStyle, PageLabels, page_label_ranges};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const OUTLINE_LIMIT: usize = 10_000;
const LINK_LIMIT: usize = 500;
const ANNOT_LIMIT: usize = 10_000;
const TREE_WORK: usize = 20_000;
const OUTLINE_DEPTH: usize = 128;
const TEXT_BYTES: usize = 4 << 20;
const TITLE_BYTES: usize = 8192;

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "The document exceeds the native navigation budget.",
    )
    .reason("navigation_limit")
}
fn broken(reason: &str) -> Value {
    json!({"kind":"broken","reason":reason})
}
fn resolve(doc: &Document, raw: &Object) -> Arc<Object> {
    let mut object = doc.resolve(raw);
    let mut seen = HashSet::new();
    for _ in 0..8 {
        let Object::Ref(r) = object.as_ref() else {
            return object;
        };
        if !seen.insert(*r) {
            return Arc::new(Object::Null);
        }
        object = doc.get(*r);
    }
    Arc::new(Object::Null)
}
fn dictionary(doc: &Document, raw: &Object) -> Option<Dict> {
    resolve(doc, raw).as_dict().cloned()
}
fn catalog(doc: &Document) -> Option<Dict> {
    doc.root().and_then(|r| doc.get(r).as_dict().cloned())
}
fn numeric(doc: &Document, raw: Option<&Object>) -> Option<f64> {
    raw.and_then(|o| resolve(doc, o).as_f64())
        .filter(|v| v.is_finite())
}
fn raw_key(object: &Object) -> Option<&[u8]> {
    match object {
        Object::Name(n) => Some(n),
        Object::String(s) => Some(&s.bytes),
        _ => None,
    }
}
fn safe_uri(uri: &str) -> bool {
    !uri.is_empty()
        && uri.len() <= 16_384
        && uri.chars().count() <= 4096
        && uri.trim() == uri
        && !uri.chars().any(|c| c < '\u{20}')
        && ["http://", "https://", "mailto:"].iter().any(|scheme| {
            uri.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        })
}

struct Resolver<'a> {
    doc: &'a Document,
    pages: Vec<Page>,
    page_indices: HashMap<ObjRef, usize>,
    names: Option<HashMap<Vec<u8>, Object>>,
    control: Option<&'a ExecutionControl>,
}
impl<'a> Resolver<'a> {
    fn new(doc: &'a Document, control: Option<&'a ExecutionControl>) -> Result<Self, ErrorBody> {
        checkpoint(control)?;
        let pages = pdfcraft_model::pages(doc);
        if pages.len() > 10_000 {
            return Err(limit());
        }
        let page_indices = pages.iter().enumerate().map(|(i, p)| (p.obj, i)).collect();
        Ok(Self {
            doc,
            pages,
            page_indices,
            names: None,
            control,
        })
    }
    fn point(&self, page: usize, x: f64, y: f64) -> Option<[f64; 2]> {
        let p = self.pages.get(page)?;
        let [a, b, c, d, e, f] = p.view_matrix(self.doc);
        let det = a * d - b * c;
        let (width, height) = p.display_size(self.doc);
        if !det.is_finite()
            || det == 0.0
            || !width.is_finite()
            || !height.is_finite()
            || width <= 0.0
            || height <= 0.0
        {
            return None;
        }
        let dx = x - e;
        let dy = y - f;
        let vx = (d * dx - c * dy) / det;
        let vy = height - (-b * dx + a * dy) / det;
        if !vx.is_finite() || !vy.is_finite() {
            return None;
        }
        Some([vx.clamp(0.0, width), vy.clamp(0.0, height)])
    }
    fn rect(&self, page: usize, raw: &Object) -> Option<[f64; 4]> {
        let array = resolve(self.doc, raw);
        let a = array.as_array()?;
        if a.len() != 4 {
            return None;
        }
        let x0 = numeric(self.doc, a.first())?;
        let y0 = numeric(self.doc, a.get(1))?;
        let x1 = numeric(self.doc, a.get(2))?;
        let y1 = numeric(self.doc, a.get(3))?;
        let p = self.point(page, x0, y0)?;
        let q = self.point(page, x1, y1)?;
        Some([
            p[0].min(q[0]),
            p[1].min(q[1]),
            p[0].max(q[0]),
            p[1].max(q[1]),
        ])
    }
    fn names(&mut self) -> Result<&HashMap<Vec<u8>, Object>, ErrorBody> {
        if self.names.is_none() {
            let mut names = HashMap::new();
            let mut remaining = TREE_WORK;
            let mut bytes = 0usize;
            if let Some(cat) = catalog(self.doc) {
                if let Some(old) = cat.get(b"Dests").and_then(|o| dictionary(self.doc, o)) {
                    for (k, v) in old.iter() {
                        checkpoint(self.control)?;
                        remaining = remaining.checked_sub(1).ok_or_else(limit)?;
                        bytes = bytes.saturating_add(k.len());
                        if bytes > TEXT_BYTES {
                            return Err(limit());
                        }
                        names.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
                let tree = cat
                    .get(b"Names")
                    .and_then(|o| dictionary(self.doc, o))
                    .and_then(|d| d.get(b"Dests").cloned());
                let mut stack = tree.into_iter().map(|o| (o, 0usize)).collect::<Vec<_>>();
                let mut seen = HashSet::new();
                while let Some((raw, depth)) = stack.pop() {
                    checkpoint(self.control)?;
                    remaining = remaining.checked_sub(1).ok_or_else(limit)?;
                    if depth > 32 {
                        return Err(limit());
                    }
                    if let Object::Ref(r) = &raw
                        && !seen.insert(*r)
                    {
                        continue;
                    }
                    let node = resolve(self.doc, &raw);
                    let Some(d) = node.as_dict() else { continue };
                    if let Some(entries) = d.get(b"Names") {
                        let entries = resolve(self.doc, entries);
                        if let Some(entries) = entries.as_array() {
                            if entries.len() / 2 > remaining {
                                return Err(limit());
                            }
                            for pair in entries.as_chunks::<2>().0 {
                                remaining = remaining.checked_sub(1).ok_or_else(limit)?;
                                let Some(k) = pair.first().map(|o| resolve(self.doc, o)) else {
                                    continue;
                                };
                                let Some(key) = raw_key(&k) else { continue };
                                bytes = bytes.saturating_add(key.len());
                                if bytes > TEXT_BYTES {
                                    return Err(limit());
                                }
                                if let Some(value) = pair.get(1) {
                                    // PDF 1.2 name-tree entries take precedence over legacy /Dests.
                                    names.insert(key.to_vec(), value.clone());
                                }
                            }
                        }
                    }
                    if let Some(kids) = d.get(b"Kids") {
                        let kids = resolve(self.doc, kids);
                        if let Some(kids) = kids.as_array() {
                            if kids.len().saturating_add(stack.len()) > remaining {
                                return Err(limit());
                            }
                            stack.extend(kids.iter().rev().cloned().map(|o| (o, depth + 1)));
                        }
                    }
                }
            }
            self.names = Some(names);
        }
        self.names.as_ref().ok_or_else(limit)
    }
    fn destination(&mut self, raw: &Object, depth: usize) -> Result<Value, ErrorBody> {
        checkpoint(self.control)?;
        if depth >= 8 {
            return Ok(broken("malformed destination"));
        }
        let value = resolve(self.doc, raw);
        match value.as_ref() {
            Object::Name(_) | Object::String(_) => {
                let key = raw_key(&value).unwrap_or_default();
                let named = self.names()?.get(key).cloned();
                match named {
                    Some(o) => self.destination(&o, depth + 1),
                    None => Ok(broken("named destination not found")),
                }
            }
            Object::Dict(d) => match d.get(b"D") {
                Some(o) => self.destination(o, depth + 1),
                None => Ok(broken("destination missing")),
            },
            Object::Array(a) => {
                if a.len() < 2 {
                    return Ok(broken("malformed destination"));
                }
                let page = match a.first() {
                    Some(Object::Ref(r)) => self.page_indices.get(r).copied(),
                    Some(o) => o
                        .as_int()
                        .and_then(|n| usize::try_from(n).ok())
                        .filter(|p| *p < self.pages.len()),
                    _ => None,
                };
                let Some(page) = page else {
                    return Ok(broken("target page is not in this document"));
                };
                let view_object = a.get(1).map(|o| resolve(self.doc, o));
                let Some(view) = view_object.as_deref().and_then(Object::as_name) else {
                    return Ok(broken("unknown destination view"));
                };
                if ![
                    b"XYZ".as_slice(),
                    b"Fit",
                    b"FitH",
                    b"FitV",
                    b"FitR",
                    b"FitB",
                    b"FitBH",
                    b"FitBV",
                ]
                .contains(&view)
                {
                    return Ok(broken("unknown destination view"));
                }
                let n = |i| numeric(self.doc, a.get(i));
                let (left, top, zoom) = match view {
                    b"XYZ" => (n(2), n(3), n(4).filter(|z| *z > 0.0)),
                    b"FitH" | b"FitBH" => (None, n(2), None),
                    b"FitV" | b"FitBV" => (n(2), None, None),
                    b"FitR" => (n(2), n(5), None),
                    _ => (None, None, None),
                };
                let point = if left.is_some() || top.is_some() {
                    let Some(p) = self.pages.get(page) else {
                        return Ok(broken("target page is not in this document"));
                    };
                    let crop = p.crop(self.doc);
                    let Some(point) =
                        self.point(page, left.unwrap_or(crop[0]), top.unwrap_or(crop[3]))
                    else {
                        return Ok(broken("invalid page geometry"));
                    };
                    Some(point)
                } else {
                    None
                };
                Ok(
                    json!({"kind":"page","page":page,"view":String::from_utf8_lossy(view),"point":point,"zoom":zoom}),
                )
            }
            _ => Ok(broken("destination missing")),
        }
    }
    fn target(&mut self, d: &Dict) -> Result<Value, ErrorBody> {
        if let Some(dest) = d.get(b"Dest")
            && !matches!(resolve(self.doc, dest).as_ref(), Object::Null)
        {
            return self.destination(dest, 0);
        }
        let Some(action) = d.get(b"A").and_then(|o| dictionary(self.doc, o)) else {
            return Ok(json!({"kind":"none"}));
        };
        let kind = action.get(b"S").map(|o| resolve(self.doc, o));
        let kind = kind
            .as_deref()
            .and_then(Object::as_name)
            .unwrap_or_default();
        match kind {
            b"GoTo" => match action.get(b"D") {
                Some(d) => self.destination(d, 0),
                None => Ok(broken("destination missing")),
            },
            b"URI" => {
                let uri = action.get(b"URI").map(|o| resolve(self.doc, o));
                // Bound encoded strings before decoding; UTF-16 can use two bytes/scalar.
                let uri = uri
                    .as_deref()
                    .and_then(Object::as_string)
                    .filter(|s| s.bytes.len() <= 16_384)
                    .map(|s| s.to_text());
                Ok(match uri.filter(|s| safe_uri(s)) {
                    Some(uri) => json!({"kind":"uri","uri":uri}),
                    None => json!({"kind":"unsupported","action":"URI"}),
                })
            }
            _ => {
                let clean: String = kind
                    .iter()
                    .copied()
                    .filter(u8::is_ascii_alphanumeric)
                    .take(32)
                    .map(char::from)
                    .collect();
                Ok(
                    json!({"kind":"unsupported","action":if clean.is_empty() { "unknown" } else { &clean }}),
                )
            }
        }
    }
}

/// Labels remain empty where the document defines no custom label, as on the Python wire.
pub fn labels(
    doc: &Document,
    control: Option<&ExecutionControl>,
) -> Result<Vec<String>, ErrorBody> {
    checkpoint(control)?;
    let count = pdfcraft_model::pages(doc).len();
    if count > 10_000 {
        return Err(limit());
    }
    let ranges = page_label_ranges(doc);
    if ranges.is_empty() {
        return Ok(vec![String::new(); count]);
    }
    let labels = PageLabels::new(doc).map_err(|_| limit())?;
    let mut total = 0usize;
    let mut result = Vec::with_capacity(count);
    for page in 0..count {
        checkpoint(control)?;
        let covering = ranges.partition_point(|r| r.start <= page);
        let range = covering.checked_sub(1).and_then(|i| ranges.get(i));
        let value = match range {
            None => String::new(),
            Some(r) if r.style == LabelStyle::None && r.prefix.is_empty() => String::new(),
            Some(_) => labels.label(page).map_err(|_| limit())?,
        };
        total = total.saturating_add(serde_json::to_vec(&value).map_err(|_| limit())?.len());
        if total > TEXT_BYTES {
            return Err(limit());
        }
        result.push(value);
    }
    Ok(result)
}

pub fn document_navigation(
    doc: &Document,
    layout: &str,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let mut resolver = Resolver::new(doc, control)?;
    let labels = labels(doc, control)?;
    let mut outline: Vec<Value> = Vec::new();
    let mut siblings: HashMap<Option<usize>, usize> = HashMap::new();
    let mut truncated = false;
    let first = catalog(doc)
        .and_then(|c| c.get(b"Outlines").and_then(|o| dictionary(doc, o)))
        .and_then(|d| d.reference(b"First"));
    let mut stack = first
        .into_iter()
        .map(|r| (r, 1usize, None::<usize>))
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut bytes = serde_json::to_vec(&labels).map_err(|_| limit())?.len();
    if bytes > TEXT_BYTES {
        return Err(limit());
    }
    while let Some((r, level, parent)) = stack.pop() {
        checkpoint(control)?;
        if !seen.insert(r) {
            truncated = true;
            continue;
        }
        if outline.len() >= OUTLINE_LIMIT {
            truncated = true;
            break;
        }
        let object = doc.get(r);
        let Some(d) = object.as_dict() else {
            truncated = true;
            continue;
        };
        let title = d.get(b"Title").map(|o| resolve(doc, o));
        let title = match title.as_deref() {
            Some(Object::String(s)) if s.bytes.len() <= 2 * TITLE_BYTES + 2 => s.to_text(),
            Some(Object::Name(n)) if n.len() <= TITLE_BYTES => {
                String::from_utf8_lossy(n).into_owned()
            }
            None | Some(Object::Null) => String::new(),
            _ => return Err(limit()),
        };
        if title.len() > TITLE_BYTES {
            return Err(limit());
        }
        let dest = resolver.target(d)?;
        let ordinal = siblings.entry(parent).or_default();
        let mut path = parent
            .and_then(|i| outline[i]["path"].as_array().cloned())
            .unwrap_or_default();
        path.push(json!(*ordinal));
        *ordinal += 1;
        let item = json!({"level":level,"title":title,"parent":parent,"dest":dest,"path":path,"xref":r.num,
            "open":numeric(doc,d.get(b"Count")).is_some_and(|n| n > 0.0)});
        bytes = bytes.saturating_add(serde_json::to_vec(&item).map_err(|_| limit())?.len());
        if bytes > TEXT_BYTES {
            return Err(limit());
        }
        let index = outline.len();
        outline.push(item);
        if let Some(next) = d.reference(b"Next") {
            stack.push((next, level, parent));
        }
        if let Some(child) = d.reference(b"First") {
            if level >= OUTLINE_DEPTH {
                truncated = true;
            } else {
                stack.push((child, level + 1, Some(index)));
            }
        }
    }
    checkpoint(control)?;
    Ok(json!({"layout":layout,"labels":labels,"outline":outline,"truncated":truncated}))
}

pub fn page_links(
    doc: &Document,
    page: usize,
    geo: &str,
    layout: &str,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let mut resolver = Resolver::new(doc, control)?;
    let p = resolver
        .pages
        .get(page)
        .ok_or_else(|| ErrorBody::new(NOT_FOUND, "The page does not exist."))?;
    let annots = p.dict.get(b"Annots").map(|o| resolve(doc, o));
    let mut links = Vec::new();
    let mut found = 0usize;
    let mut truncated = false;
    if let Some(annots) = annots.as_deref().and_then(Object::as_array) {
        truncated = annots.len() > ANNOT_LIMIT;
        for raw in annots.iter().take(ANNOT_LIMIT) {
            checkpoint(control)?;
            let object = resolve(doc, raw);
            let Some(d) = object.as_dict() else { continue };
            if d.get(b"Subtype")
                .map(|o| resolve(doc, o))
                .as_deref()
                .and_then(Object::as_name)
                != Some(b"Link".as_slice())
            {
                continue;
            }
            found = found.saturating_add(1);
            if found > LINK_LIMIT {
                truncated = true;
                continue;
            }
            let Some(rect) = d.get(b"Rect").and_then(|o| resolver.rect(page, o)) else {
                continue;
            };
            links.push(json!({"rect":rect,"dest":resolver.target(d)?,"xref":raw.as_ref().map(|r|r.num)}));
        }
    }
    checkpoint(control)?;
    Ok(json!({"page":page,"geo":geo,"layout":layout,"links":links,"truncated":truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::PdfString;

    fn record(entries: &[(&[u8], Object)]) -> Dict {
        entries
            .iter()
            .map(|(k, v)| (k.to_vec(), v.clone()))
            .collect()
    }
    fn document() -> (Document, ObjRef) {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 400.0, 500.0).unwrap();
        (doc, page)
    }
    fn explicit(page: ObjRef, view: &str, arguments: &[Object]) -> Object {
        let mut values = vec![Object::Ref(page), Object::name(view)];
        values.extend_from_slice(arguments);
        Object::Array(values)
    }
    fn action(kind: &str, key: &[u8], value: Object) -> Dict {
        record(&[(
            b"A",
            Object::Dict(record(&[(b"S", Object::name(kind)), (key, value)])),
        )])
    }
    fn attach_outline(doc: &mut Document, first: ObjRef) {
        let outlines = doc.add(Object::Dict(record(&[(b"First", Object::Ref(first))])));
        doc.update_dict(doc.root().unwrap(), |d| {
            d.set(b"Outlines".to_vec(), Object::Ref(outlines))
        })
        .unwrap();
    }

    #[test]
    fn destinations_preserve_failures_and_never_promote_external_actions() {
        let (doc, page) = document();
        let mut r = Resolver::new(&doc, None).unwrap();
        for kind in ["JavaScript", "Launch", "GoToR", "Named", "GoToE"] {
            let target = r
                .target(&action(kind, b"D", explicit(page, "Fit", &[])))
                .unwrap();
            assert_eq!(target, json!({"kind":"unsupported","action":kind}));
        }
        let missing = explicit(ObjRef::new(99999, 0), "Fit", &[]);
        assert_eq!(
            r.destination(&missing, 0).unwrap()["reason"],
            "target page is not in this document"
        );
        let unknown = explicit(page, "Bad", &[]);
        assert_eq!(
            r.destination(&unknown, 0).unwrap()["reason"],
            "unknown destination view"
        );
        assert_eq!(r.target(&Dict::new()).unwrap(), json!({"kind":"none"}));
        for uri in [
            "https://example.com",
            "HTTP://example.com",
            "mailto:a@example.com",
        ] {
            assert_eq!(
                r.target(&action("URI", b"URI", Object::String(PdfString::text(uri))))
                    .unwrap()["uri"],
                uri
            );
        }
        for uri in [
            "javascript:evil()",
            "file:///tmp/x",
            " https://example.com",
            "https://a\n",
            "https://a\u{1f}",
        ] {
            assert_eq!(
                r.target(&action("URI", b"URI", Object::String(PdfString::text(uri))))
                    .unwrap()["kind"],
                "unsupported"
            );
        }
        assert!(!safe_uri(&format!("https://{}", "a".repeat(4096))));
    }

    #[test]
    fn model_coordinates_include_crop_rotation_user_unit_and_clamping() {
        let (mut doc, page) = document();
        for (rotation, expected) in [
            (0, [120.0, 400.0]),
            (90, [420.0, 120.0]),
            (180, [520.0, 420.0]),
            (270, [400.0, 520.0]),
        ] {
            doc.update_dict(page, |d| {
                d.set(
                    b"MediaBox".to_vec(),
                    Object::Array(vec![(-50).into(), (-60).into(), 350.into(), 440.into()]),
                );
                d.set(
                    b"CropBox".to_vec(),
                    Object::Array(vec![(-20).into(), (-10).into(), 300.into(), 400.into()]),
                );
                d.set(b"Rotate".to_vec(), Object::Int(rotation));
                d.set(b"UserUnit".to_vec(), Object::Int(2));
            })
            .unwrap();
            let mut r = Resolver::new(&doc, None).unwrap();
            // x=40,y=200 lies 60 units from left,200 from top of the crop.
            assert_eq!(r.point(0, 40.0, 200.0).unwrap(), expected);
            let target = r
                .destination(
                    &explicit(page, "XYZ", &[40.into(), 200.into(), 2.into()]),
                    0,
                )
                .unwrap();
            assert_eq!(target["point"], json!(expected));
            assert_eq!(target["zoom"].as_f64(), Some(2.0));
            let p = r.point(0, -10000.0, 10000.0).unwrap();
            let (w, h) = r.pages[0].display_size(&doc);
            assert!((0.0..=w).contains(&p[0]) && (0.0..=h).contains(&p[1]));
        }
    }

    #[test]
    fn views_and_null_coordinates_are_retained() {
        let (doc, page) = document();
        let mut r = Resolver::new(&doc, None).unwrap();
        for view in [
            "XYZ", "Fit", "FitH", "FitV", "FitR", "FitB", "FitBH", "FitBV",
        ] {
            let result = r.destination(&explicit(page, view, &[]), 0).unwrap();
            assert_eq!(result["view"], view);
            assert_eq!(result["point"], Value::Null);
        }
        let xyz = r
            .destination(
                &explicit(page, "XYZ", &[Object::Null, 200.into(), 0.into()]),
                0,
            )
            .unwrap();
        assert_eq!(xyz["point"], json!([0.0, 300.0]));
        assert_eq!(xyz["zoom"], Value::Null);
    }

    #[test]
    fn named_destinations_resolve_nested_dictionary_and_cycles_stop() {
        let (mut doc, page) = document();
        let dest = Object::Dict(record(&[(b"D", explicit(page, "Fit", &[]))]));
        let tree = doc.add(Object::Dict(record(&[(
            b"Names",
            Object::Array(vec![Object::String(PdfString::text("chapter")), dest]),
        )])));
        doc.update_dict(doc.root().unwrap(), |d| {
            d.set(
                b"Names".to_vec(),
                Object::Dict(record(&[(b"Dests", Object::Ref(tree))])),
            )
        })
        .unwrap();
        let mut r = Resolver::new(&doc, None).unwrap();
        assert_eq!(
            r.destination(&Object::name("chapter"), 0).unwrap()["page"],
            0
        );
        assert_eq!(
            r.destination(&Object::name("absent"), 0).unwrap()["reason"],
            "named destination not found"
        );
        doc.update_dict(tree, |d| {
            d.set(
                b"Names".to_vec(),
                Object::Array(vec![
                    Object::String(PdfString::text("loop")),
                    Object::name("loop"),
                ]),
            );
            d.set(b"Kids".to_vec(), Object::Array(vec![Object::Ref(tree)]));
        })
        .unwrap();
        assert_eq!(
            Resolver::new(&doc, None)
                .unwrap()
                .destination(&Object::name("loop"), 0)
                .unwrap()["kind"],
            "broken"
        );
    }

    #[test]
    fn outline_keeps_original_titles_parents_open_and_cycle_marker() {
        let (mut doc, page) = document();
        let child = doc.add(Object::Dict(record(&[
            (b"Title", Object::String(PdfString::text("Child"))),
            (b"Dest", explicit(page, "Fit", &[])),
        ])));
        let parent = doc.add(Object::Dict(record(&[
            (b"Title", Object::String(PdfString::text("  Part I  "))),
            (b"Count", Object::Int(-1)),
            (b"First", Object::Ref(child)),
        ])));
        doc.update_dict(child, |d| d.set(b"Next".to_vec(), Object::Ref(child)))
            .unwrap();
        attach_outline(&mut doc, parent);
        let result = document_navigation(&doc, "layout", None).unwrap();
        assert_eq!(result["labels"], json!([""]));
        assert_eq!(result["outline"][0]["title"], "  Part I  ");
        assert_eq!(result["outline"][0]["open"], false);
        assert_eq!(result["outline"][1]["parent"], 0);
        assert_eq!(result["outline"][1]["level"], 2);
        assert_eq!(result["truncated"], true);
        assert_eq!(document_navigation(&doc, "layout", None).unwrap(), result);
    }

    #[test]
    fn link_scan_supports_direct_and_indirect_annotations_and_bounds_results() {
        let (mut doc, page) = document();
        let link = Object::Dict(record(&[
            (b"Subtype", Object::name("Link")),
            (
                b"Rect",
                Object::Array(vec![10.into(), 10.into(), 50.into(), 30.into()]),
            ),
            (b"Dest", explicit(page, "Fit", &[])),
        ]));
        let indirect = doc.add(link.clone());
        doc.update_dict(page, |d| {
            d.set(
                b"Annots".to_vec(),
                Object::Array(vec![link.clone(), Object::Ref(indirect)]),
            )
        })
        .unwrap();
        let result = page_links(&doc, 0, "geo", "layout", None).unwrap();
        assert_eq!(result["links"].as_array().unwrap().len(), 2);
        assert_eq!(
            result["links"][0]["rect"],
            json!([10.0, 470.0, 50.0, 490.0])
        );
        doc.update_dict(page, |d| {
            d.set(
                b"Annots".to_vec(),
                Object::Array(vec![Object::Ref(indirect); LINK_LIMIT + 1]),
            )
        })
        .unwrap();
        let result = page_links(&doc, 0, "geo", "layout", None).unwrap();
        assert_eq!(result["links"].as_array().unwrap().len(), LINK_LIMIT);
        assert_eq!(result["truncated"], true);
        assert!(page_links(&doc, 1, "geo", "layout", None).is_err());
    }

    #[test]
    fn label_ranges_preserve_empty_pages_and_restarts() {
        let (mut doc, _) = document();
        for p in 1..5 {
            pdfcraft_organize::insert_blank_page(&mut doc, p, 400.0, 500.0).unwrap();
        }
        pdfcraft_organize::set_page_label_ranges(
            &mut doc,
            &[
                pdfcraft_organize::LabelRange {
                    start: 0,
                    style: LabelStyle::LowerRoman,
                    prefix: String::new(),
                    first: 1,
                },
                pdfcraft_organize::LabelRange {
                    start: 2,
                    style: LabelStyle::Decimal,
                    prefix: String::new(),
                    first: 1,
                },
                pdfcraft_organize::LabelRange {
                    start: 3,
                    style: LabelStyle::Decimal,
                    prefix: String::new(),
                    first: 1,
                },
            ],
        )
        .unwrap();
        assert_eq!(labels(&doc, None).unwrap(), ["i", "ii", "1", "1", "2"]);
    }

    #[test]
    fn deep_outlines_and_oversized_titles_have_bounded_outcomes() {
        let (mut doc, _) = document();
        let mut first = None;
        for _ in 0..OUTLINE_DEPTH + 1 {
            let mut item = record(&[(b"Title", Object::String(PdfString::text("Heading")))]);
            if let Some(child) = first {
                item.set(b"First".to_vec(), Object::Ref(child));
            }
            first = Some(doc.add(Object::Dict(item)));
        }
        let first = first.unwrap();
        attach_outline(&mut doc, first);
        let result = document_navigation(&doc, "layout", None).unwrap();
        assert_eq!(result["outline"].as_array().unwrap().len(), OUTLINE_DEPTH);
        assert_eq!(result["truncated"], true);
        doc.update_dict(first, |d| {
            d.set(
                b"Title".to_vec(),
                Object::String(PdfString::text(&"a".repeat(TITLE_BYTES + 1))),
            );
        })
        .unwrap();
        assert!(document_navigation(&doc, "layout", None).is_err());
    }

    #[test]
    fn cancelled_reads_publish_no_navigation_or_links() {
        let (doc, _) = document();
        let control = ExecutionControl::default();
        control.cancel();
        assert!(document_navigation(&doc, "layout", Some(&control)).is_err());
        assert!(page_links(&doc, 0, "geo", "layout", Some(&control)).is_err());
        assert!(labels(&doc, Some(&control)).is_err());
    }
}
