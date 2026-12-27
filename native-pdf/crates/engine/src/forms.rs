//! Existing AcroForm values and widget appearances, committed through the verified revision.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, REFUSED},
};
use pdfcraft_cos::{Document, Object};
use pdfcraft_forms::{self as forms, Field, FieldKind, FieldValue, flags};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

pub const KINDS: [&str; 9] = [
    "form.fill",
    "form.reset",
    "form.create",
    "form.update",
    "form.bulk",
    "form.duplicate",
    "form.delete",
    "form.tab_order",
    "form.flatten",
];

/// The mutation for one `form.*` command.
pub fn parse(doc: &Document, command: &Map<String, Value>) -> Result<Box<dyn Mutation>, ErrorBody> {
    let command = &user_rects(doc, command)?;
    match command["kind"].as_str() {
        Some("form.fill" | "form.reset") => Ok(Box::new(Fill::parse(command)?)),
        _ => crate::forms_author::parse(command),
    }
}

/// The viewer sends `box` in displayed page points (as `list_form_fields` returns); authoring takes user-space `rect`.
fn user_rects(doc: &Document, command: &Map<String, Value>) -> Result<Map<String, Value>, ErrorBody> {
    let bad = || ErrorBody::new(INVALID_ARGUMENT, "Give the field's box on a page that exists.");
    let mut out = command.clone();
    let convert = |page: Option<usize>, shown: &Value| -> Result<Value, ErrorBody> {
        let n: Vec<f64> = shown.as_array().ok_or_else(bad)?.iter().map(Value::as_f64).collect::<Option<_>>().ok_or_else(bad)?;
        let shown: [f64; 4] = n.try_into().map_err(|_| bad())?;
        let pages = pdfcraft_model::pages(doc);
        let page = page.and_then(|p| pages.get(p)).ok_or_else(bad)?;
        Ok(json!(crate::overlay::user_box(page, doc, shown)?))
    };
    if let Some(shown) = out.remove("box") {
        if out.contains_key("rect") { return Err(bad()); }
        let page = out.get("page").and_then(Value::as_u64).and_then(|p| usize::try_from(p).ok());
        out.insert("rect".into(), convert(page, &shown)?);
    }
    if let Some(Value::Object(props)) = out.get_mut("props")
        && let Some(shown) = props.remove("box")
    {
        if props.contains_key("rect") { return Err(bad()); }
        let widget = props.get("widget").and_then(Value::as_u64).and_then(|w| usize::try_from(w).ok()).unwrap_or(0);
        let name = command.get("name").and_then(Value::as_str);
        let page = fields(doc)?.into_iter().find(|f| Some(f.name.as_str()) == name)
            .and_then(|f| f.widgets.get(widget).and_then(|w| w.page));
        props.insert("rect".into(), convert(page, &shown)?);
    }
    Ok(out)
}

pub(crate) fn refused() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "The field, value or appearance is unsupported. The document was left unchanged.",
    )
    .reason("form_unsupported")
}

pub(crate) fn fields(doc: &Document) -> Result<Vec<Field>, ErrorBody> {
    if forms::acroform(doc).is_some_and(|af| af.contains(b"XFA")) {
        return Err(refused());
    }
    let fields = forms::fields_with_adopted(doc);
    if fields.items.len() > 10000 || fields.adopted_page_fields > 0 {
        return Err(refused());
    }
    let mut items = fields.items;
    let mut widgets = HashSet::new();
    for field in &mut items {
        if field.widgets.iter().any(|w| !widgets.insert(w.obj)) {
            return Err(refused());
        }
        if matches!(
            field.kind,
            FieldKind::Text | FieldKind::Combo | FieldKind::List
        ) {
            // The pin interprets a scalar "Off" as an unselected button even for text/choice.
            for (key, values) in [
                (b"V".as_slice(), &mut field.value),
                (b"DV".as_slice(), &mut field.default),
            ] {
                if !values.is_empty() {
                    continue;
                }
                let mut next = Some(field.obj);
                let mut seen = HashSet::new();
                while let Some(r) = next {
                    if seen.len() >= 64 || !seen.insert(r) {
                        return Err(refused());
                    }
                    let obj = doc.get(r);
                    let d = obj.as_dict().ok_or_else(refused)?;
                    if let Some(raw) = d.get(key) {
                        if matches!(&*doc.resolve(raw), Object::String(s) if s.to_text()=="Off") {
                            values.push("Off".into());
                        }
                        break;
                    }
                    next = d.get(b"Parent").and_then(Object::as_ref);
                }
            }
        }
    }
    Ok(items)
}

/// Removing or flattening a widget that the tag tree owns would leave a dangling object
/// reference and ParentTree entry behind.
pub(crate) fn untagged<'a>(doc: &Document, widgets: impl IntoIterator<Item = &'a forms::Widget>) -> Result<(), ErrorBody> {
    let tagged = doc
        .root()
        .and_then(|r| doc.dict(&Object::Ref(r)))
        .is_some_and(|c| c.contains(b"StructTreeRoot"));
    if tagged && widgets.into_iter().any(|w| doc.dict(&Object::Ref(w.obj)).is_some_and(|d| d.contains(b"StructParent"))) {
        return Err(ErrorBody::new(
            REFUSED,
            "This field is part of the document's logical structure; changing it would detach it, so nothing was changed.",
        )
        .reason("structure_unsupported"));
    }
    Ok(())
}

pub(crate) fn bad_readback() -> ErrorBody {
    failure(
        "form_readback",
        "The saved form value or widget appearance did not match.",
    )
}

fn cycle() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "A calculation depends on its own result. The document was left unchanged.",
    )
    .reason("form_cycle")
}

pub(crate) fn calculated(f: &Field) -> bool {
    f.actions.calculate != forms::af::Calculate::None
}

/// Field names a calculation reads: AF built-in operands, or the identifiers of its notation.
fn reads(f: &Field) -> Vec<String> {
    match &f.actions.calculate {
        forms::af::Calculate::Simple { fields, .. } => fields.clone(),
        forms::af::Calculate::Notation(e) => e
            .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '.'))
            .filter(|t| t.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_'))
            .map(str::to_owned)
            .collect(),
        forms::af::Calculate::None => Vec::new(),
    }
}

/// Whether the calculation `reader` reads the field called `name` (or a group containing it).
pub(crate) fn reads_field(reader: &Field, name: &str) -> bool {
    reads(reader)
        .iter()
        .any(|n| name == n || name.strip_prefix(n.as_str()).is_some_and(|r| r.starts_with('.')))
}

/// Refuse calculations that depend on themselves, directly or through other calculated fields.
pub(crate) fn acyclic(all: &[Field]) -> Result<(), ErrorBody> {
    let calc: Vec<&Field> = all.iter().filter(|f| calculated(f)).collect();
    if calc.len() > 1000 {
        return Err(refused());
    }
    let edges: Vec<Vec<usize>> = calc
        .iter()
        .map(|a| (0..calc.len()).filter(|&j| reads_field(a, &calc[j].name)).collect())
        .collect();
    // Kahn: what cannot be ordered lies on or behind a cycle.
    let mut left: Vec<usize> = edges.iter().map(Vec::len).collect();
    let mut ready: Vec<usize> = (0..calc.len()).filter(|&i| left[i] == 0).collect();
    let mut done = 0;
    while let Some(j) = ready.pop() {
        done += 1;
        for (i, e) in edges.iter().enumerate() {
            if e.contains(&j) {
                left[i] -= 1;
                if left[i] == 0 {
                    ready.push(i);
                }
            }
        }
    }
    if done == calc.len() { Ok(()) } else { Err(cycle()) }
}

/// The form as every `form.*` edit may touch it: no XFA, no encryption permissions, no signed
/// content, only declarative AF scripts, and calculations that terminate.
pub(crate) fn guarded(doc: &Document) -> Result<Vec<Field>, ErrorBody> {
    let all = fields(doc)?;
    if doc.permissions().is_some()
        || forms::acroform(doc).is_some_and(|af| af.int(b"SigFlags").unwrap_or(0) != 0)
        || all.iter().any(|f| {
            f.kind == FieldKind::Signature
                && doc
                    .get(f.obj)
                    .as_dict()
                    .is_some_and(|d| d.get(b"V").is_some_and(|v| !matches!(v, Object::Null)))
        })
        // Anything beyond the AF built-ins would need a JavaScript engine, which never runs.
        || all
            .iter()
            .any(|f| inherited_actions(doc, f) || f.actions.scripts != Default::default() || !f.actions.unsupported.is_empty())
    {
        return Err(refused());
    }
    acyclic(&all)?;
    Ok(all)
}

/// Declarative form scripts only: an event handler that is not an AF built-in is never run.
pub(crate) struct Declarative;

impl forms::Scripts for Declarative {
    fn run(
        &mut self,
        _: forms::FieldEvent,
        _: &str,
        _: &Field,
        value: &str,
        _: &[Field],
    ) -> forms::ScriptResult {
        forms::ScriptResult {
            rc: false,
            value: value.to_owned(),
            changes: Vec::new(),
            message: Some("Document scripts are not run.".into()),
        }
    }
}

/// A field as compared across an edit: tab ranks shift when other fields come and go, and a
/// calculated field's value follows its inputs.
fn stable(f: &Field) -> Field {
    let mut f = f.clone();
    let calc = calculated(&f);
    if calc {
        f.value.clear();
    }
    for w in &mut f.widgets {
        w.tab = 0;
        if calc {
            w.state = None;
        }
    }
    f
}

/// The widget's normal appearance exists as a form stream (for the state, on buttons).
pub(crate) fn drawn(
    after: &Document,
    kind: FieldKind,
    w: &forms::Widget,
    state: &str,
) -> Result<(), ErrorBody> {
    let obj = after.get(w.obj);
    let d = obj.as_dict().ok_or_else(bad_readback)?;
    if d.contains(pdfcraft_fonts::UNDRAWN_MARK) {
        return Err(refused());
    }
    let ap = after.resolve(d.get(b"AP").ok_or_else(bad_readback)?);
    let normal = after.resolve(
        ap.as_dict()
            .and_then(|d| d.get(b"N"))
            .ok_or_else(bad_readback)?,
    );
    let stream = if matches!(kind, FieldKind::Radio | FieldKind::CheckBox) {
        after.resolve(
            normal
                .as_dict()
                .and_then(|d| d.get(&forms::name_bytes(state)))
                .ok_or_else(bad_readback)?,
        )
    } else {
        normal
    };
    if matches!(&*stream, Object::Stream(s) if s.dict.name(b"Subtype") == Some(b"Form")) {
        Ok(())
    } else {
        Err(bad_readback())
    }
}

/// Every field outside `touched` reads back as it was; a calculated field may follow its inputs
/// but must then show a drawn appearance.
pub(crate) fn rest_same(
    before: &[Field],
    after: &Document,
    now: &[Field],
    touched: &[&str],
) -> Result<(), ErrorBody> {
    let by_obj: std::collections::HashMap<_, _> = now.iter().map(|f| (f.obj, f)).collect();
    for old in before.iter().filter(|f| !touched.contains(&f.name.as_str())) {
        let new = by_obj.get(&old.obj).ok_or_else(bad_readback)?;
        if stable(old) != stable(new) {
            return Err(bad_readback());
        }
        if old.value != new.value {
            for w in &new.widgets {
                drawn(after, new.kind, w, "Off")?;
            }
        }
    }
    Ok(())
}

/// Ancestor action dictionaries are outside the pin's terminal-field AF parser.
fn inherited_actions(doc: &Document, field: &Field) -> bool {
    let mut parent = doc.get(field.obj).as_dict().and_then(|d| d.reference(b"Parent"));
    for _ in 0..64 {
        let Some(r) = parent else { return false };
        let o = doc.get(r);
        let Some(d) = o.as_dict() else { return true };
        if d.contains(b"A") || d.contains(b"AA") { return true; }
        parent = d.reference(b"Parent");
    }
    parent.is_some()
}

fn inspector(doc: &Document, f: &Field) -> Value {
    use forms::af::{Calculate, CalcOp, Format, Validate};
    let format = match &f.actions.format {
        Format::None => Value::Null,
        Format::Number { decimals, sep, neg, currency, prepend } => json!({"type":"number","decimals":decimals,"separator":sep,"negative":neg,"currency":currency,"prepend":prepend}),
        Format::Percent { decimals, sep } => json!({"type":"percent","decimals":decimals,"separator":sep}),
        Format::Date(p) => json!({"type":"date","pattern":p}),
        Format::Time(p) => json!({"type":"time","pattern":p}),
        Format::Mask(p) => json!({"type":"mask","pattern":p}),
        Format::Special(n) => json!({"type":"special","n":n}),
    };
    let validate = match &f.actions.validate {
        Validate::None => Value::Null,
        Validate::Range { min, max } => json!({"min":min,"max":max}),
    };
    let calculate = match &f.actions.calculate {
        Calculate::None => Value::Null,
        Calculate::Notation(_) => json!({"op":"notation","fields":reads(f)}),
        Calculate::Simple { op, fields } => {
            let op = match op { CalcOp::Sum=>"sum", CalcOp::Product=>"product", CalcOp::Average=>"average", CalcOp::Minimum=>"min", CalcOp::Maximum=>"max" };
            json!({"op":op,"fields":fields})
        }
    };
    let look = forms::look(doc, f);
    json!({"tooltip":f.tooltip,"format":format,"validate":validate,"calculate":calculate,
        "unsupported_actions":inherited_actions(doc,f) || !f.actions.unsupported.is_empty() || f.actions.scripts != Default::default(),
        "font":look.font.label().to_ascii_lowercase(),"font_size":forms::appearance::parse_da(&f.da).size,
        "text_color":look.text,"quadding":f.quadding})
}

pub fn list(doc: &Document, token: &str, layout: &str, revision: u64) -> Result<Value, ErrorBody> {
    let pages = pdfcraft_model::pages(doc);
    let rows = fields(doc)?.into_iter().map(|f| {
        let private = f.kind == FieldKind::Text && f.has(flags::PASSWORD);
        let widgets = f.widgets.iter().enumerate().map(|(i,w)| json!({
            // `box` is in displayed page points (top-left origin, /Rotate and box origin applied), like object.edit rects.
            "box": w.page.and_then(|n| pages.get(n)).and_then(|p| crate::overlay::displayed_box(p, doc, w.rect).ok()),
            "page": w.page, "rect": w.rect, "tab": w.tab, "hidden": w.hidden,
            "tab_order": w.page.and_then(|i| pages.get(i)).map(|p| match p.dict.name(b"Tabs") { Some(b"R")=>"row",Some(b"C")=>"column",Some(b"S")=>"structure",None|Some(b"A")=>"annotations",_=>"other" }),
            "state": w.state, "on_state": w.on_state, "export": f.export_of(i)
        })).collect::<Vec<_>>();
        let kind = match f.kind { FieldKind::Text => "text", FieldKind::Combo => "combo",
            FieldKind::List => "list", FieldKind::Radio => "radio", FieldKind::CheckBox => "checkbox",
            FieldKind::PushButton => "button", FieldKind::Signature => "signature" };
        json!({"properties":inspector(doc,&f),"name":f.name, "kind":kind, "flags": f.flags, "read_only":f.read_only(),
            "required": f.has(flags::REQUIRED), "max_length":f.max_len, "options":f.options,
            "values":(!private).then_some(&f.value), "defaults":(!private).then_some(&f.default), "widgets":widgets})
    }).collect::<Vec<_>>();
    Ok(json!({"fields":rows, "doc":token, "layout":layout, "revision":revision}))
}

pub struct Fill {
    name: String,
    values: Option<Vec<String>>,
}

impl Fill {
    pub fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let invalid = || {
            ErrorBody::new(
                INVALID_ARGUMENT,
                "Choose a named field and supply a bounded string list for form.fill.",
            )
        };
        let name = command
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 4096)
            .ok_or_else(invalid)?
            .to_owned();
        let values = if command["kind"] == "form.fill" {
            let items = command
                .get("values")
                .and_then(Value::as_array)
                .filter(|a| a.len() <= 1024)
                .ok_or_else(invalid)?;
            let mut size = 0;
            Some(
                items
                    .iter()
                    .map(|v| {
                        let s = v.as_str().ok_or_else(invalid)?;
                        size += s.len();
                        if size > 65536 || s.contains('\0') {
                            return Err(invalid());
                        }
                        Ok(s.to_owned())
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            )
        } else {
            None
        };
        Ok(Self { name, values })
    }

    fn desired(&self, f: &Field) -> Result<(FieldValue, Vec<String>), ErrorBody> {
        let mut v = self.values.as_ref().unwrap_or(&f.default).clone();
        if v.len() == 1 && v[0].is_empty() && f.kind == FieldKind::Text {
            v.clear();
        }
        if f.read_only()
            || f.widgets.is_empty()
            || f.widgets.iter().any(|w| {
                w.page.is_none()
                    || w.hidden
                    || !w.rect.iter().all(|n| n.is_finite())
                    || w.rect[0] >= w.rect[2]
                    || w.rect[1] >= w.rect[3]
            })
            || (f.has(flags::REQUIRED) && v.iter().all(String::is_empty))
        {
            return Err(refused());
        }
        let value = match f.kind {
            FieldKind::Text
                if v.len() <= 1
                    && !f.has(flags::PASSWORD | flags::FILE_SELECT | flags::RICH_TEXT) =>
            {
                let s = v.first().cloned().unwrap_or_default();
                if (!f.has(flags::MULTILINE) && s.contains(['\n', '\r']))
                    || f.max_len.is_some_and(|n| s.chars().count() > n)
                {
                    return Err(refused());
                }
                FieldValue::Text(s)
            }
            FieldKind::CheckBox | FieldKind::Radio if v.len() <= 1 => {
                if f.widgets.iter().any(|w| w.on_state.is_none()) {
                    return Err(refused());
                }
                if f.kind == FieldKind::Radio
                    && !f.has(flags::RADIOS_IN_UNISON)
                    && f.widgets
                        .iter()
                        .filter_map(|w| w.on_state.as_ref())
                        .collect::<HashSet<_>>()
                        .len()
                        != f.widgets.len()
                {
                    return Err(refused());
                }
                if let Some(input) = v.first_mut() {
                    let states: HashSet<_> = f
                        .widgets
                        .iter()
                        .enumerate()
                        .filter(|(i, w)| {
                            w.on_state.as_ref() == Some(input)
                                || (self.values.is_some()
                                    && f.export_of(*i) == Some(input.as_str()))
                        })
                        .filter_map(|(_, w)| w.on_state.as_deref())
                        .collect();
                    if states.len() != 1 {
                        return Err(refused());
                    }
                    *input = states.into_iter().next().unwrap().to_owned();
                }
                if f.kind == FieldKind::CheckBox {
                    if f.widgets
                        .iter()
                        .any(|w| w.on_state != f.widgets[0].on_state)
                    {
                        return Err(refused());
                    }
                    FieldValue::Check(!v.is_empty())
                } else {
                    FieldValue::Radio(v.first().cloned())
                }
            }
            FieldKind::Combo | FieldKind::List => {
                if (v.len() > 1 && !(f.kind == FieldKind::List && f.has(flags::MULTI_SELECT)))
                    || v.iter().collect::<HashSet<_>>().len() != v.len()
                {
                    return Err(refused());
                }
                for s in &v {
                    let mut matches = f.options.iter().filter(|(e, d)| e == s || d == s);
                    match matches.next() {
                        Some((e, _)) if e == s && matches.next().is_none() => (),
                        None if f.kind == FieldKind::Combo && f.has(flags::EDIT) => (),
                        _ => return Err(refused()),
                    }
                }
                FieldValue::Choice(v.clone())
            }
            _ => return Err(refused()),
        };
        Ok((value, v))
    }
}

impl Mutation for Fill {
    fn label(&self) -> &str {
        if self.values.is_some() {
            "form.fill"
        } else {
            "form.reset"
        }
    }
    fn apply(
        &self,
        doc: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let all = guarded(doc)?;
        let mut allowed = AllowedChanges::default();
        let mut desired = None;
        let mut changed = false;
        for f in all.iter().filter(|f| f.name == self.name) {
            let (value, expected) = self.desired(f)?;
            if desired
                .as_ref()
                .is_some_and(|(v, e)| v != &value || e != &expected)
            {
                return Err(refused());
            }
            changed |= f.value != expected;
            desired = Some((value, expected));
            allowed.objects.insert(f.obj.num);
            for w in &f.widgets {
                allowed.objects.insert(w.obj.num);
                allowed.pages.extend(w.page);
            }
        }
        // A declared calculation may rewrite any calculated field.
        for f in all.iter().filter(|f| calculated(f)) {
            allowed.objects.insert(f.obj.num);
            for w in &f.widgets {
                allowed.objects.insert(w.obj.num);
                allowed.pages.extend(w.page);
            }
        }
        let (value, _) = desired.ok_or_else(refused)?;
        if !changed {
            return Ok(None);
        }
        if self.values.is_some() {
            forms::set_value_with(doc, &self.name, &value, &mut Declarative)
                .map_err(|_| refused())?;
        } else {
            forms::reset(doc, Some(std::slice::from_ref(&self.name))).map_err(|_| refused())?;
        }
        if let Some(c) = control {
            c.check()?;
        }
        allowed.new_objects = true;
        Ok(Some(Staged {
            allowed,
            fields: Map::new(),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let a = fields(before)?;
        let b = fields(after)?;
        if a.len() != b.len() {
            return Err(bad_readback());
        }
        rest_same(&a, after, &b, &[&self.name])?;
        for (old, new) in a.iter().zip(b.iter()).filter(|(f, _)| f.name == self.name) {
            let (_, expected) = self.desired(old)?;
            if old.obj != new.obj
                || old.name != new.name
                || new.value != expected
                || old.widgets.len() != new.widgets.len()
            {
                return Err(bad_readback());
            }
            for (ow, w) in old.widgets.iter().zip(&new.widgets) {
                if ow.obj != w.obj || ow.rect != w.rect || ow.page != w.page {
                    return Err(bad_readback());
                }
                let state = expected
                    .first()
                    .filter(|s| Some(*s) == ow.on_state.as_ref())
                    .map_or("Off", String::as_str);
                if matches!(old.kind, FieldKind::Radio | FieldKind::CheckBox)
                    && w.state.as_deref() != Some(state)
                {
                    return Err(bad_readback());
                }
                drawn(after, old.kind, w, state)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula_tests::pdf_custom;
    use forms::{NewField, add_field};
    use std::sync::Arc;

    fn reopen(doc: &Document) -> Document {
        let bytes = pdfcraft_cos::write_incremental(doc, &Default::default()).unwrap();
        Document::open(Arc::new(bytes)).unwrap()
    }

    #[test]
    fn text_choice_and_checkbox_fill_and_reset_reopen() {
        for (kind, values) in [
            (NewField::Text { multiline: true }, vec!["first\nsecond"]),
            (
                NewField::Combo {
                    options: vec!["one".into(), "two".into()],
                    editable: false,
                },
                vec!["two"],
            ),
            (
                NewField::List {
                    options: vec!["one".into(), "two".into()],
                    multi: true,
                },
                vec!["one", "two"],
            ),
            (NewField::CheckBox, vec!["Yes"]),
            (
                NewField::Radio {
                    group: None,
                    export: "Selected".into(),
                },
                vec!["Selected"],
            ),
        ] {
            let bytes = pdf_custom("", "<< >>", "");
            let mut doc = Document::open(Arc::new(bytes)).unwrap();
            add_field(&mut doc, 0, [10., 20., 150., 70.], &kind, Some("answer")).unwrap();
            let original = reopen(&doc);
            let mut staged = reopen(&doc);
            let fill = Fill::parse(
                json!({"kind":"form.fill","name":"answer","values":values})
                    .as_object()
                    .unwrap(),
            )
            .unwrap();
            fill.apply(&mut staged, None).unwrap().unwrap();
            let saved = reopen(&staged);
            fill.check(&original, &saved).unwrap();
            assert_eq!(forms::fields(&saved)[0].value, values);
            let reset = Fill {
                name: "answer".into(),
                values: None,
            };
            let mut restored = saved;
            reset.apply(&mut restored, None).unwrap().unwrap();
            reset.check(&staged, &reopen(&restored)).unwrap();
        }
    }

    #[test]
    fn required_and_read_only_constraints_block_writes() {
        let mut doc = Document::open(Arc::new(pdf_custom("", "<< >>", ""))).unwrap();
        add_field(
            &mut doc,
            0,
            [10., 20., 150., 70.],
            &NewField::Text { multiline: false },
            Some("answer"),
        )
        .unwrap();
        let mut field = forms::fields(&doc).remove(0);
        field.flags |= flags::REQUIRED;
        let mut command = Fill {
            name: field.name.clone(),
            values: Some(vec![]),
        };
        assert!(command.desired(&field).is_err());
        field.flags |= flags::READ_ONLY;
        command.values = Some(vec!["x".into()]);
        assert!(command.desired(&field).is_err());
    }
}
