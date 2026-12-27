//! Multi-field authoring within the same verified mutation as single-field edits.
use super::*;

pub(super) struct Bulk {
    names: Vec<String>,
    props: Map<String, Value>,
    align: Option<String>,
}

impl Bulk {
    pub(super) fn parse(cmd: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let bad =
            || invalid("Choose two to 128 distinct fields and shared settings or an alignment.");
        let names = cmd
            .get("names")
            .and_then(Value::as_array)
            .filter(|v| (2..=128).contains(&v.len()))
            .ok_or_else(bad)?
            .iter()
            .map(|n| text(n, 4096).filter(|s| !s.is_empty()))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(bad)?;
        if names.iter().collect::<HashSet<_>>().len() != names.len() {
            return Err(bad());
        }
        let props = match cmd.get("props") {
            None => Map::new(),
            Some(v) => v.as_object().cloned().ok_or_else(bad)?,
        };
        if props.keys().any(|k| {
            !matches!(
                k.as_str(),
                "required"
                    | "read_only"
                    | "tooltip"
                    | "font"
                    | "font_size"
                    | "text_color"
                    | "border_color"
                    | "fill_color"
                    | "border_width"
                    | "align"
                    | "check_style"
            )
        }) {
            return Err(bad());
        }
        parse_props(&props)?;
        let align = match cmd.get("alignment") {
            None => None,
            Some(v) => Some(
                v.as_str()
                    .filter(|s| ["left", "right", "top", "bottom"].contains(s))
                    .ok_or_else(bad)?
                    .to_owned(),
            ),
        };
        if props.is_empty() && align.is_none() {
            return Err(bad());
        }
        Ok(Self {
            names,
            props,
            align,
        })
    }

    fn edits(&self, doc: &Document, all: &[Field]) -> Result<Vec<Props>, ErrorBody> {
        let first = unique(all, &self.names[0])?;
        let pages = pdfcraft_model::pages(doc);
        let mut anchor = None;
        self.names
            .iter()
            .map(|name| {
                let f = unique(all, name)?;
                if f.kind != first.kind {
                    return Err(refused());
                }
                let mut props = parse_props(&self.props)?;
                if let Some(axis) = &self.align {
                    let [w] = f.widgets.as_slice() else {
                        return Err(refused());
                    };
                    let page = w.page.and_then(|i| pages.get(i)).ok_or_else(refused)?;
                    if first.widgets[0].page != w.page {
                        return Err(refused());
                    }
                    let mut r = crate::overlay::displayed_box(page, doc, w.rect)?;
                    let k = match axis.as_str() {
                        "left" => 0,
                        "top" => 1,
                        "right" => 2,
                        _ => 3,
                    };
                    let delta = *anchor.get_or_insert(r[k]) - r[k];
                    r[k % 2] += delta;
                    r[k % 2 + 2] += delta;
                    let (width, height) = page.display_size(doc);
                    if r[0] < 0.0 || r[1] < 0.0 || r[2] > width || r[3] > height {
                        return Err(refused());
                    }
                    props.fp.rect = Some((0, crate::overlay::user_box(page, doc, r)?));
                }
                Ok(props)
            })
            .collect()
    }
}

impl Mutation for Bulk {
    fn label(&self) -> &str {
        "form.bulk"
    }
    fn apply(
        &self,
        doc: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let all = guarded(doc)?;
        let edits = self.edits(doc, &all)?;
        let touched = self
            .names
            .iter()
            .map(|n| unique(&all, n))
            .collect::<Result<Vec<_>, _>>()?;
        let allowed = scope(doc, &all, &touched, BTreeSet::new());
        for (f, p) in touched.iter().zip(edits) {
            if let Some(c) = control {
                c.check()?;
            }
            apply_props(doc, &f.name, &p)?;
        }
        Ok(Some(Staged {
            allowed,
            fields: Map::new(),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        if a.len() != b.len() {
            return Err(bad_readback());
        }
        let names = self.names.iter().map(String::as_str).collect::<Vec<_>>();
        rest_same(&a, after, &b, &names)?;
        for (name, p) in names.into_iter().zip(self.edits(before, &a)?) {
            let old = unique(&a, name)?;
            let new = unique(&b, name)?;
            if old.obj != new.obj
                || old.kind != new.kind
                || old.value != new.value
                || old.widgets.len() != new.widgets.len()
                || old.widgets.iter().zip(&new.widgets).any(|(x, y)| {
                    x.obj != y.obj || x.page != y.page || (p.fp.rect.is_none() && x.rect != y.rect)
                })
            {
                return Err(bad_readback());
            }
            verify_props(after, new, &p)?;
        }
        Ok(())
    }
}

pub(super) struct Duplicate(pub(super) String);

// Replace the owner's array so an indirect array shared with another owner stays untouched.
fn append(
    doc: &mut Document,
    owner: ObjRef,
    key: &[u8],
    old: ObjRef,
    new: ObjRef,
) -> Result<(), ErrorBody> {
    let o = doc.get(owner);
    let list = doc.resolve(o.as_dict().and_then(|d| d.get(key)).ok_or_else(refused)?);
    let mut list = list.as_array().cloned().ok_or_else(refused)?;
    if list.iter().filter(|x| x.as_ref() == Some(old)).count() != 1 {
        return Err(refused());
    }
    list.push(Object::Ref(new));
    doc.update_dict(owner, |d| d.set(key.to_vec(), Object::Array(list)))
        .map_err(|_| refused())
}

fn plain(o: &Object, depth: usize) -> bool {
    if depth > 16 {
        return false;
    }
    match o {
        Object::Array(v) => v.iter().all(|x| plain(x, depth + 1)),
        Object::Dict(d) => d.iter().all(|(_, v)| plain(v, depth + 1)),
        Object::Ref(_) | Object::Stream(_) => false,
        _ => true,
    }
}

fn copy_dict(doc: &Document, r: ObjRef) -> Result<pdfcraft_cos::Dict, ErrorBody> {
    let o = doc.get(r);
    let d = o.as_dict().ok_or_else(refused)?;
    for (k, v) in d.iter() {
        match k.as_slice() {
            b"AP" | b"Parent" | b"Kids" | b"P" => (),
            b"Type" | b"Subtype" | b"FT" | b"T" | b"F" | b"Ff" | b"Rect" | b"V" | b"DV"
            | b"Opt" | b"I" | b"TI" | b"MaxLen" | b"Q" | b"DA" | b"TU" | b"AS" | b"BS"
            | b"Border" | b"MK" | b"C" | b"H"
                if plain(v, 0) =>
            {
                ()
            }
            _ => return Err(refused()),
        }
    }
    Ok(d.clone())
}

fn copy_name(all: &[Field], f: &Field) -> Result<String, ErrorBody> {
    (1..=all.len() + 1)
        .map(|i| format!("{} copy {i}", f.name))
        .find(|n| {
            n.len() <= 256
                && !all.iter().any(|g| {
                    g.name == *n || g.name.starts_with(&format!("{n}.")) || reads_field(g, n)
                })
        })
        .ok_or_else(refused)
}

impl Mutation for Duplicate {
    fn label(&self) -> &str {
        "form.duplicate"
    }
    fn apply(
        &self,
        doc: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let all = guarded(doc)?;
        let f = unique(&all, &self.0)?;
        crate::forms::untagged(doc, &f.widgets)?;
        let mut root = copy_dict(doc, f.obj)?;
        if root.contains(b"Parent")
            || f.name.contains('.')
            || f.widgets.is_empty()
            || f.widgets.len() > 128
            || f.kind != FieldKind::Radio && f.widgets.len() != 1
            || f.has(flags::PASSWORD)
        {
            return Err(refused());
        }
        let merged = f.widgets[0].obj == f.obj;
        if merged && (f.widgets.len() != 1 || root.contains(b"Kids")) {
            return Err(refused());
        }
        if !merged {
            let kids = doc.resolve(root.get(b"Kids").ok_or_else(refused)?);
            if !kids.as_array().is_some_and(|kids| {
                kids.len() == f.widgets.len()
                    && kids
                        .iter()
                        .zip(&f.widgets)
                        .all(|(k, w)| k.as_ref() == Some(w.obj))
            }) {
                return Err(refused());
            }
        }
        let af = doc
            .root()
            .and_then(|r| doc.get(r).as_dict()?.reference(b"AcroForm"))
            .ok_or_else(refused)?;
        let name = copy_name(&all, f)?;
        root.set(b"T".to_vec(), PdfString::text(&name));
        let new = doc.add(Object::Dict(root));
        let pages = pdfcraft_model::pages(doc);
        let mut kids = Vec::new();
        // Keep all widgets at a common offset; fall back to the original location near a page edge.
        let shift = f
            .widgets
            .iter()
            .map(|w| {
                let p = w.page.and_then(|i| pages.get(i)).ok_or_else(refused)?;
                let r = crate::overlay::displayed_box(p, doc, w.rect)?;
                let (width, height) = p.display_size(doc);
                Ok((width - r[2]).min(height - r[3]))
            })
            .collect::<Result<Vec<f64>, ErrorBody>>()?
            .into_iter()
            .fold(12.0, f64::min)
            .max(0.0);
        for w in &f.widgets {
            if let Some(c) = control {
                c.check()?;
            }
            let p = w.page.and_then(|i| pages.get(i)).ok_or_else(refused)?;
            let wr = if merged {
                new
            } else {
                let mut d = copy_dict(doc, w.obj)?;
                if d.reference(b"Parent") != Some(f.obj) {
                    return Err(refused());
                }
                d.set(b"Parent".to_vec(), Object::Ref(new));
                doc.add(Object::Dict(d))
            };
            let shown = crate::overlay::displayed_box(p, doc, w.rect)?.map(|v| v + shift);
            let r = crate::overlay::user_box(p, doc, shown)?;
            doc.update_dict(wr, |d| {
                d.set(
                    b"Rect".to_vec(),
                    Object::Array(r.into_iter().map(Object::Real).collect()),
                )
            })
            .map_err(|_| refused())?;
            append(doc, p.obj, b"Annots", w.obj, wr)?;
            kids.push(Object::Ref(wr));
        }
        if !merged {
            doc.update_dict(new, |d| d.set(b"Kids".to_vec(), Object::Array(kids)))
                .map_err(|_| refused())?;
        }
        append(doc, af, b"Fields", f.obj, new)?;
        let allowed = scope(doc, &all, &[], widget_pages(f));
        Ok(Some(Staged {
            allowed,
            fields: Map::from_iter([("name".into(), json!(name))]),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        let old = unique(&a, &self.0)?;
        let new = unique(&b, &copy_name(&a, old)?)?;
        rest_same(&a, after, &b, &[])?;
        if a.len() + 1 != b.len()
            || new.obj == old.obj
            || new.kind != old.kind
            || new.value != old.value
            || new.default != old.default
            || new.options != old.options
            || new.flags != old.flags
            || new.da != old.da
            || new.tooltip != old.tooltip
            || new.widgets.len() != old.widgets.len()
        {
            return Err(bad_readback());
        }
        let pages = pdfcraft_model::pages(after);
        let mut delta = None;
        for (o, n) in old.widgets.iter().zip(&new.widgets) {
            if o.obj == n.obj || o.page != n.page || o.on_state != n.on_state || o.state != n.state
            {
                return Err(bad_readback());
            }
            let p = n.page.and_then(|i| pages.get(i)).ok_or_else(bad_readback)?;
            let (orig, copy) = (
                crate::overlay::displayed_box(p, before, o.rect)?,
                crate::overlay::displayed_box(p, after, n.rect)?,
            );
            let offset = *delta.get_or_insert(copy[0] - orig[0]);
            if !near(orig.map(|v| v + offset), copy) {
                return Err(bad_readback());
            }
            drawn(after, new.kind, n, n.state.as_deref().unwrap_or("Off"))?;
            if let Some(on) = &n.on_state {
                drawn(after, new.kind, n, on)?;
            }
        }
        Ok(())
    }
}
