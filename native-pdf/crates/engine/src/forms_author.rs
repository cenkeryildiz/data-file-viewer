//! AcroForm authoring, declarative behaviour and completed copies, committed through the verified
//! revision. Only the AF built-ins (format, range, sum/product/average/min/max) are written or
//! evaluated; document JavaScript is never run, and signatures are never edited.
use crate::forms::{
    acyclic, bad_readback, calculated, drawn, fields, guarded, reads_field, refused, rest_same,
};
use crate::transaction::{Mutation, Staged};
use crate::verify::AllowedChanges;
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, REFUSED},
};
use pdfcraft_cos::{Document, ObjRef, Object, PdfString};
use pdfcraft_forms::{
    self as forms, Field, FieldKind, FieldProps, FormError, LookPatch, NewField, TabOrder, af,
    flags,
};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};

#[path = "forms_author_bulk.rs"]
mod bulk;

type Pairs = Vec<(String, String)>;

fn invalid(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}

fn why(e: FormError) -> ErrorBody {
    refused().detail("why", json!(e.to_string()))
}

fn text(v: &Value, max: usize) -> Option<String> {
    v.as_str()
        .filter(|s| s.len() <= max && !s.contains('\0'))
        .map(str::to_owned)
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().filter(|n| n.is_finite())
}

fn rect(v: &Value) -> Option<[f64; 4]> {
    let a = v.as_array().filter(|a| a.len() == 4)?;
    let mut r = [0.; 4];
    for (o, x) in r.iter_mut().zip(a) {
        *o = num(x)?;
    }
    Some(r)
}

fn rgb(v: &Value) -> Option<[f64; 3]> {
    let a = v.as_array().filter(|a| a.len() == 3)?;
    let mut c = [0.; 3];
    for (o, x) in c.iter_mut().zip(a) {
        *o = num(x).filter(|n| (0.0..=1.0).contains(n))?;
    }
    Some(c)
}

fn normal(r: [f64; 4]) -> [f64; 4] {
    [r[0].min(r[2]), r[1].min(r[3]), r[0].max(r[2]), r[1].max(r[3])]
}

fn near(a: [f64; 4], b: [f64; 4]) -> bool {
    a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 1e-3)
}

fn pages_arg(command: &Map<String, Value>) -> Result<Option<Vec<usize>>, ErrorBody> {
    match command.get("pages") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_array()
            .filter(|a| a.len() <= 10_000)
            .and_then(|a| {
                a.iter()
                    .map(|n| n.as_u64().and_then(|n| usize::try_from(n).ok()))
                    .collect()
            })
            .map(Some)
            .ok_or_else(|| invalid("pages must be a list of zero-based page numbers.")),
    }
}

fn name_arg(command: &Map<String, Value>) -> Result<String, ErrorBody> {
    command
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.len() <= 4096)
        .map(str::to_owned)
        .ok_or_else(|| invalid("Choose a named field."))
}

// ---- properties -------------------------------------------------------------------------

const PROP_KEYS: [&str; 22] = [
    "name", "tooltip", "read_only", "required", "multiline", "max_length", "options", "default",
    "align", "font_size", "font", "text_color", "border_color", "fill_color", "border_width",
    "radio_exports", "widget", "rect", "format", "validate", "calculate", "check_style",
];

/// `FieldProps` as the pin defines them, plus the options' separate export values.
struct Props {
    fp: FieldProps,
    radio_exports: Option<Vec<String>>,
    exports: Option<Pairs>,
}

fn only(m: &Map<String, Value>, keys: &[&str]) -> Option<()> {
    m.keys().all(|k| keys.contains(&k.as_str())).then_some(())
}

fn parse_format(v: &Value) -> Option<af::Format> {
    if v.is_null() {
        return Some(af::Format::None);
    }
    let m = v.as_object()?;
    let int = |k: &str, max: u64| m.get(k).and_then(Value::as_u64).filter(|n| *n <= max);
    let pattern = |presets: &[&str]| {
        m.get("pattern")
            .and_then(Value::as_str)
            .filter(|p| presets.contains(p))
            .map(str::to_owned)
    };
    Some(match m.get("type")?.as_str()? {
        "number" => {
            only(m, &["type", "decimals", "currency", "prepend"])?;
            af::Format::Number {
                decimals: u8::try_from(int("decimals", 12)?).ok()?,
                sep: 0,
                neg: 0,
                currency: m.get("currency").map_or(Some(String::new()), |c| text(c, 8))?,
                prepend: m.get("prepend").map_or(Some(true), Value::as_bool)?,
            }
        }
        "percent" => {
            only(m, &["type", "decimals"])?;
            af::Format::Percent {
                decimals: u8::try_from(int("decimals", 12)?).ok()?,
                sep: 0,
            }
        }
        "date" => {
            only(m, &["type", "pattern"])?;
            af::Format::Date(pattern(&af::DATE_PRESETS)?)
        }
        "time" => {
            only(m, &["type", "pattern"])?;
            af::Format::Time(pattern(&af::TIME_PRESETS)?)
        }
        "special" => {
            only(m, &["type", "n"])?;
            af::Format::Special(u8::try_from(int("n", 3)?).ok()?)
        }
        "mask" => {
            only(m, &["type", "pattern"])?;
            let p = m.get("pattern")?.as_str()?;
            if p.is_empty() || p.len() > 64 || !p.chars().all(|c| c.is_ascii_graphic() || c == ' ')
            {
                return None;
            }
            af::Format::Mask(p.to_owned())
        }
        _ => return None,
    })
}

fn parse_validate(v: &Value) -> Option<af::Validate> {
    if v.is_null() {
        return Some(af::Validate::None);
    }
    let m = v.as_object()?;
    only(m, &["min", "max"])?;
    let bound = |k: &str| match m.get(k) {
        None | Some(Value::Null) => Some(None),
        Some(n) => num(n).map(Some),
    };
    let (min, max) = (bound("min")?, bound("max")?);
    if min.is_none() && max.is_none() || min.zip(max).is_some_and(|(a, b)| a > b) {
        return None;
    }
    Some(af::Validate::Range { min, max })
}

fn parse_calculate(v: &Value) -> Option<af::Calculate> {
    if v.is_null() {
        return Some(af::Calculate::None);
    }
    let m = v.as_object()?;
    only(m, &["op", "fields"])?;
    let op = match m.get("op")?.as_str()? {
        "sum" => af::CalcOp::Sum,
        "product" => af::CalcOp::Product,
        "average" => af::CalcOp::Average,
        "min" => af::CalcOp::Minimum,
        "max" => af::CalcOp::Maximum,
        _ => return None,
    };
    let names = m
        .get("fields")?
        .as_array()
        .filter(|a| (1..=256).contains(&a.len()))?
        .iter()
        .map(|n| text(n, 4096).filter(|s| !s.is_empty()))
        .collect::<Option<Vec<_>>>()?;
    Some(af::Calculate::Simple { op, fields: names })
}

fn option(v: &Value) -> Option<(String, String)> {
    match v {
        Value::String(s) if s.len() <= 4096 && !s.contains('\0') => Some((s.clone(), s.clone())),
        Value::Array(p) if p.len() == 2 => Some((text(&p[0], 4096)?, text(&p[1], 4096)?)),
        _ => None,
    }
}

fn parse_options(v: &Value) -> Option<Pairs> {
    let pairs: Pairs = v
        .as_array()
        .filter(|a| (1..=1024).contains(&a.len()))?
        .iter()
        .map(option)
        .collect::<Option<_>>()?;
    let unique: HashSet<_> = pairs.iter().map(|(e, _)| e).collect();
    (unique.len() == pairs.len()
        && pairs.iter().all(|(e, _)| !e.is_empty())
        && pairs.iter().map(|(e, d)| e.len() + d.len()).sum::<usize>() <= 262_144)
        .then_some(pairs)
}

fn parse_props(m: &Map<String, Value>) -> Result<Props, ErrorBody> {
    let bad = || {
        invalid(
            "The field properties are not valid. Check each property name and value.",
        )
    };
    if m.keys().any(|k| !PROP_KEYS.contains(&k.as_str())) {
        return Err(bad());
    }
    let mut fp = FieldProps::default();
    let mut exports = None;
    let mut radio_exports = None;
    let (mut patch, mut look) = (LookPatch::default(), false);
    let (mut widget, mut at) = (None, None);
    for (k, v) in m {
        let flag = || v.as_bool().ok_or_else(bad);
        match k.as_str() {
            "name" => {
                fp.name = Some(
                    text(v, 256)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty() && !s.contains('.'))
                        .ok_or_else(bad)?,
                )
            }
            "tooltip" => fp.tooltip = Some(text(v, 4096).ok_or_else(bad)?),
            "read_only" => fp.read_only = Some(flag()?),
            "required" => fp.required = Some(flag()?),
            "multiline" => fp.multiline = Some(flag()?),
            "max_length" => {
                fp.max_len = Some(if v.is_null() {
                    None
                } else {
                    let n = v.as_u64().filter(|n| (1..=1_000_000).contains(n));
                    Some(usize::try_from(n.ok_or_else(bad)?).map_err(|_| bad())?)
                })
            }
            "radio_exports" => {
                let pairs = parse_options(v).ok_or_else(bad)?;
                if pairs.iter().any(|(e,d)| e != d || e == "Off") { return Err(bad()); }
                radio_exports = Some(pairs.into_iter().map(|(e,_)| e).collect());
            }
            "options" => {
                let pairs = parse_options(v).ok_or_else(bad)?;
                fp.options = Some(pairs.iter().map(|(_, d)| d.clone()).collect());
                exports = Some(pairs);
            }
            "default" => {
                fp.default_value = Some(if v.is_null() {
                    None
                } else {
                    Some(text(v, 65_536).ok_or_else(bad)?)
                })
            }
            "align" => {
                fp.quadding = Some(match v.as_str() {
                    Some("left") => 0,
                    Some("center") => 1,
                    Some("right") => 2,
                    _ => return Err(bad()),
                })
            }
            "font_size" => fp.font_size = Some(num(v).filter(|n| (0.0..=200.0).contains(n)).ok_or_else(bad)?),
            "font" => {
                patch.font = Some(match v.as_str() {
                    Some("helvetica") => forms::FieldFont::Helvetica,
                    Some("times") => forms::FieldFont::Times,
                    Some("courier") => forms::FieldFont::Courier,
                    _ => return Err(bad()),
                });
                look = true;
            }
            "text_color" => {
                patch.text = Some(rgb(v).ok_or_else(bad)?);
                look = true;
            }
            "border_color" | "fill_color" => {
                let c = if v.is_null() { None } else { Some(rgb(v).ok_or_else(bad)?) };
                if k == "border_color" {
                    patch.border = Some(c);
                } else {
                    patch.fill = Some(c);
                }
                look = true;
            }
            "border_width" => {
                patch.width = Some(num(v).filter(|n| (0.0..=12.0).contains(n)).ok_or_else(bad)?);
                look = true;
            }
            "check_style" => {
                fp.check_style = Some(
                    forms::CheckStyle::ALL
                        .into_iter()
                        .find(|s| v.as_str().is_some_and(|t| t.eq_ignore_ascii_case(s.label())))
                        .ok_or_else(bad)?,
                )
            }
            "widget" => widget = Some(v.as_u64().and_then(|n| usize::try_from(n).ok()).ok_or_else(bad)?),
            "rect" => at = Some(rect(v).ok_or_else(bad)?),
            "format" => fp.format = Some(parse_format(v).ok_or_else(bad)?),
            "validate" => fp.validate = Some(parse_validate(v).ok_or_else(bad)?),
            "calculate" => fp.calculate = Some(parse_calculate(v).ok_or_else(bad)?),
            _ => return Err(bad()),
        }
    }
    if widget.is_some() && at.is_none() {
        return Err(bad());
    }
    fp.rect = at.map(|r| (widget.unwrap_or(0), r));
    fp.appearance = look.then_some(patch);
    Ok(Props { fp, exports, radio_exports })
}

/// Choice export values that differ from their display text, written after the pin's setter
/// (which stores display texts only).
fn write_exports(doc: &mut Document, f: &Field, name: &str, pairs: &Pairs) -> Result<(), ErrorBody> {
    if pairs.iter().all(|(e, d)| e == d) {
        return Ok(());
    }
    let s = |t: &String| Object::String(PdfString::text(t));
    let opt = pairs
        .iter()
        .map(|(e, d)| if e == d { s(e) } else { Object::Array(vec![s(e), s(d)]) })
        .collect();
    doc.update_dict(f.obj, |d| d.set(b"Opt".to_vec(), Object::Array(opt)))
        .map_err(|_| refused())?;
    forms::redraw_field(doc, name).map_err(why)
}

fn unique<'a>(all: &'a [Field], name: &str) -> Result<&'a Field, ErrorBody> {
    let mut named = all.iter().filter(|f| f.name == name);
    match (named.next(), named.next()) {
        (Some(f), None) if f.kind != FieldKind::Signature && !f.locked() => Ok(f),
        _ => Err(refused()),
    }
}

fn set_radio_exports(doc: &mut Document, field: ObjRef, exports: &[String]) -> Result<(), ErrorBody> {
    let list = exports.iter().map(|e| Object::String(PdfString::text(e))).collect();
    doc.update_dict(field, |d| d.set(b"Opt".to_vec(), Object::Array(list))).map_err(|_| refused())
}

/// Applies `props` to field `name` after checking them against its kind, value and dependants.
fn apply_props(doc: &mut Document, name: &str, props: &Props) -> Result<String, ErrorBody> {
    let all = fields(doc)?;
    let f = unique(&all, name)?.clone();
    let fp = &props.fp;
    let text_like = matches!(f.kind, FieldKind::Text | FieldKind::Combo);
    let choice = matches!(f.kind, FieldKind::Combo | FieldKind::List);
    if (fp.options.is_some() && !choice)
        || ((fp.max_len.is_some() || fp.multiline.is_some()) && f.kind != FieldKind::Text)
        || (fp.default_value.is_some() && !(text_like || choice))
        || ((fp.format.is_some() || fp.validate.is_some() || fp.calculate.is_some()) && !text_like)
        || (fp.check_style.is_some() && !matches!(f.kind, FieldKind::CheckBox | FieldKind::Radio))
    {
        return Err(refused());
    }
    if let Some(pairs) = &props.exports {
        let editable = f.kind == FieldKind::Combo && f.has(flags::EDIT);
        if !editable && !f.value.iter().all(|v| pairs.iter().any(|(e, _)| e == v)) {
            return Err(refused());
        }
    }
    if let Some(n) = &fp.name {
        let prefix = f.name.rsplit_once('.').map(|(p,_)| format!("{p}.")).unwrap_or_default();
        let qualified = format!("{prefix}{n}");
        if qualified != f.name && all.iter().any(|g| g.name == qualified || g.name.starts_with(&format!("{qualified}.")) || (calculated(g) && reads_field(g,&qualified))) {
            return Err(dependency());
        }
    }
    if fp.name.as_deref().is_some_and(|n| n != f.name)
        && all.iter().any(|g| g.obj != f.obj && calculated(g) && reads_field(g, &f.name))
    {
        return Err(dependency());
    }
    if let Some(af::Calculate::Simple { fields: names, .. }) = &fp.calculate {
        let known = |n: &str| {
            all.iter().any(|g| g.obj != f.obj && (g.name == n || g.name.starts_with(&format!("{n}."))))
        };
        let own = |n: &str| f.name == n || f.name.starts_with(&format!("{n}."));
        if names.iter().any(|n| own(n) || !known(n)) {
            return Err(refused());
        }
    }
    if let Some(exports) = &props.radio_exports {
        if f.kind != FieldKind::Radio || exports.len() != f.widgets.len()
            || exports.iter().enumerate().any(|(i,e)| f.widgets.iter().enumerate().any(|(j,w)| i != j && w.on_state.as_ref() == Some(e))) { return Err(refused()); }
        set_radio_exports(doc, f.obj, exports)?;
    }
    let name = forms::set_props(doc, name, fp).map_err(why)?;
    if let Some(pairs) = &props.exports {
        write_exports(doc, &f, &name, pairs)?;
    }
    acyclic(&fields(doc)?)?;
    Ok(name)
}

fn dependency() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "Another field's calculation reads this field. The document was left unchanged.",
    )
    .reason("form_dependency")
}

/// What the properties asked for, read back from the reopened field.
fn verify_props(after: &Document, new: &Field, p: &Props) -> Result<(), ErrorBody> {
    let fp = &p.fp;
    let bad = bad_readback;
    if fp.tooltip.as_ref().is_some_and(|t| new.tooltip.as_deref().unwrap_or("") != t)
        || fp.read_only.is_some_and(|v| new.read_only() != v)
        || fp.required.is_some_and(|v| new.has(flags::REQUIRED) != v)
        || fp.multiline.is_some_and(|v| new.has(flags::MULTILINE) != v)
        || fp.max_len.is_some_and(|m| new.max_len != m)
        || p.exports.as_ref().is_some_and(|x| &new.options != x)
        || p.radio_exports.as_ref().is_some_and(|v| v.iter().enumerate().any(|(i,e)| new.export_of(i) != Some(e)))
        || fp.quadding.is_some_and(|q| new.quadding != q)
    {
        return Err(bad());
    }
    match &fp.default_value {
        Some(Some(v)) if new.default != [v.clone()] => return Err(bad()),
        Some(None) if !new.default.is_empty() => return Err(bad()),
        _ => {}
    }
    if let Some((i, r)) = fp.rect
        && !new.widgets.get(i).is_some_and(|w| near(w.rect, normal(r)))
    {
        return Err(bad());
    }
    if fp.format.as_ref().is_some_and(|f| af::format_js(&new.actions.format) != af::format_js(f))
        || fp.validate.as_ref().is_some_and(|v| af::validate_js(&new.actions.validate) != af::validate_js(v))
        || fp.calculate.as_ref().is_some_and(|c| af::calculate_js(&new.actions.calculate) != af::calculate_js(c))
    {
        return Err(bad());
    }
    for w in &new.widgets {
        drawn(after, new.kind, w, w.state.as_deref().unwrap_or("Off"))?;
    }
    Ok(())
}

// ---- the objects an edit may touch -----------------------------------------------------------

/// The field objects, the form and page structures and every calculated field an edit may rewrite.
fn scope(doc: &Document, now: &[Field], touched: &[&Field], pages: BTreeSet<usize>) -> AllowedChanges {
    let mut a = AllowedChanges { new_objects: true, pages, ..Default::default() };
    if let Some(root) = doc.root() {
        a.objects.insert(root.num);
        let form = doc.get(root).as_dict().and_then(|d| d.get(b"AcroForm")).and_then(Object::as_ref);
        if let Some(r) = form {
            a.objects.insert(r.num);
            let list = doc.get(r).as_dict().and_then(|d| d.get(b"Fields")).and_then(Object::as_ref);
            a.objects.extend(list.map(|l| l.num));
        }
    }
    for f in touched.iter().copied().chain(now.iter().filter(|f| calculated(f))) {
        a.objects.insert(f.obj.num);
        let mut up = doc.get(f.obj).as_dict().and_then(|d| d.reference(b"Parent"));
        for _ in 0..64 {
            let Some(r) = up else { break };
            a.objects.insert(r.num);
            up = doc.get(r).as_dict().and_then(|d| d.reference(b"Parent"));
        }
        a.objects.extend(f.widgets.iter().map(|w| w.obj.num));
        a.pages.extend(f.widgets.iter().filter_map(|w| w.page));
    }
    let all = pdfcraft_model::pages(doc);
    for &i in &a.pages.clone() {
        if let Some(p) = all.get(i) {
            a.objects.insert(p.obj.num);
            a.objects.extend(p.dict.get(b"Annots").and_then(Object::as_ref).map(|r| r.num));
        }
    }
    a
}

fn widget_pages(f: &Field) -> BTreeSet<usize> {
    f.widgets.iter().filter_map(|w| w.page).collect()
}

/// Every widget on any page, to see which an edit removed.
fn on_pages(doc: &Document) -> HashSet<ObjRef> {
    pdfcraft_model::pages(doc)
        .iter()
        .filter_map(|p| p.dict.get(b"Annots").map(|a| doc.resolve(a)))
        .filter_map(|a| a.as_array().cloned())
        .flatten()
        .filter_map(|o| o.as_ref())
        .collect()
}

// ---- form.create ------------------------------------------------------------------------------

struct Create {
    page: usize,
    rect: [f64; 4],
    kind: &'static str,
    field: NewField,
    name: Option<String>,
    props: Option<Props>,
    exports: Option<Pairs>,
}

impl Create {
    fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let bad = || invalid("Choose a page, a rectangle and a supported field type for form.create.");
        let page = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad)?;
        let rect = command.get("rect").and_then(rect).ok_or_else(bad)?;
        let name = match command.get("name") {
            None | Some(Value::Null) => None,
            Some(v) => Some(text(v, 256).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty() && !s.contains('.')).ok_or_else(bad)?),
        };
        let str_arg = |k: &str, max| match command.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => text(v, max).filter(|s| !s.is_empty()).map(Some).ok_or_else(bad),
        };
        let flag = |k: &str| match command.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(v) => v.as_bool().ok_or_else(bad),
        };
        let exports = match command.get("options") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse_options(v).ok_or_else(bad)?),
        };
        let displays = || exports.iter().flatten().map(|(_, d)| d.clone()).collect::<Vec<_>>();
        let ty = command.get("type").and_then(Value::as_str).ok_or_else(bad)?;
        let (kind, field): (&'static str, NewField) = match ty {
            "text" => ("text", NewField::Text { multiline: false }),
            "multiline" => ("multiline", NewField::Text { multiline: true }),
            "date" => ("date", NewField::Date),
            "checkbox" => ("checkbox", NewField::CheckBox),
            "radio" => {
                let export = str_arg("export", 4096)?.filter(|e| e != "Off").ok_or_else(bad)?;
                let group = str_arg("group", 256)?;
                if name.is_some() == group.is_some() {
                    return Err(bad());
                }
                ("radio", NewField::Radio { group: group.or_else(|| name.clone()), export })
            }
            "combo" | "list" if exports.is_some() => {
                let flag = flag(if ty == "combo" { "editable" } else { "multi" })?;
                if ty == "combo" {
                    ("combo", NewField::Combo { options: displays(), editable: flag })
                } else {
                    ("list", NewField::List { options: displays(), multi: flag })
                }
            }
            "button" => ("button", NewField::Button { caption: str_arg("caption", 256)?.unwrap_or_else(|| "Button".into()) }),
            _ => return Err(bad()),
        };
        let props = match command.get("props") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let p = parse_props(v.as_object().ok_or_else(bad)?)?;
                // The position and name are the command's own.
                if p.fp.name.is_some() || p.fp.rect.is_some() {
                    return Err(bad());
                }
                Some(p)
            }
        };
        Ok(Self { page, rect, kind, field, name: if kind == "radio" { None } else { name }, props, exports })
    }

    fn group<'a>(&self, all: &'a [Field]) -> Option<&'a Field> {
        match &self.field {
            NewField::Radio { group: Some(g), .. } => all.iter().find(|f| f.kind == FieldKind::Radio && &f.name == g),
            _ => None,
        }
    }
}

impl Mutation for Create {
    fn label(&self) -> &str {
        "form.create"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let before = guarded(doc)?;
        if self.page >= pdfcraft_model::pages(doc).len() {
            return Err(invalid("The page does not exist."));
        }
        let group = self.group(&before).cloned();
        if let (Some(g), NewField::Radio { export, .. }) = (&group, &self.field) {
            if g.state_for(export).is_some() {
                return Err(invalid("Choose an unused radio export value."));
            }
            if !g.options.is_empty() {
                if g.options.len() != g.widgets.len() {
                    return Err(refused());
                }
                let mut exports = (0..g.widgets.len())
                    .map(|i| g.export_of(i).map(str::to_owned).ok_or_else(refused))
                    .collect::<Result<Vec<_>, _>>()?;
                exports.push(export.clone());
                set_radio_exports(doc, g.obj, &exports)?;
            }
        }
        let name = forms::add_field(doc, self.page, self.rect, &self.field, self.name.as_deref()).map_err(why)?;
        if let Some(pairs) = &self.exports {
            let f = fields(doc)?.into_iter().find(|f| f.name == name).ok_or_else(refused)?;
            write_exports(doc, &f, &name, pairs)?;
        }
        if let Some(p) = &self.props {
            apply_props(doc, &name, p)?;
        }
        if let Some(c) = control {
            c.check()?;
        }
        let now = fields(doc)?;
        acyclic(&now)?;
        let touched: Vec<&Field> = now.iter().filter(|f| f.name == name).collect();
        let allowed = scope(doc, &now, &touched, [self.page].into());
        let mut out = Map::new();
        out.insert("name".into(), json!(name));
        out.insert("extended_group".into(), json!(group.is_some()));
        Ok(Some(Staged { allowed, fields: out }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        let old = self.group(&a);
        let known: HashSet<&str> = a.iter().map(|f| f.name.as_str()).collect();
        let mut added = b.iter().filter(|f| !known.contains(f.name.as_str()));
        let new = match (old, added.next(), added.next()) {
            (Some(g), None, _) if b.len() == a.len() => b.iter().find(|f| f.name == g.name),
            (None, Some(f), None) if b.len() == a.len() + 1 => Some(f),
            _ => None,
        }
        .ok_or_else(bad_readback)?;
        rest_same(&a, after, &b, &[new.name.as_str()])?;
        let had: HashSet<ObjRef> = old.iter().flat_map(|g| g.widgets.iter().map(|w| w.obj)).collect();
        let mut fresh = new.widgets.iter().filter(|w| !had.contains(&w.obj));
        let w = fresh.next().filter(|_| fresh.next().is_none()).ok_or_else(bad_readback)?;
        let kind = match self.kind {
            "text" | "multiline" | "date" => FieldKind::Text,
            "checkbox" => FieldKind::CheckBox,
            "radio" => FieldKind::Radio,
            "combo" => FieldKind::Combo,
            "list" => FieldKind::List,
            _ => FieldKind::PushButton,
        };
        let export = match &self.field {
            NewField::Radio { export, .. } => Some(export),
            _ => None,
        };
        if new.kind != kind
            || self.name.as_ref().is_some_and(|n| &new.name != n)
            || w.page != Some(self.page)
            || !near(w.rect, normal(self.rect))
            || export.is_some_and(|e| w.on_state.as_ref() != Some(e))
            || new.widgets.len() != had.len() + 1
        {
            return Err(bad_readback());
        }
        if let Some(g) = old {
            if (0..g.widgets.len()).any(|i| g.export_of(i) != new.export_of(i))
                || new.export_of(g.widgets.len()) != export.map(String::as_str)
            {
                return Err(bad_readback());
            }
        }
        // The group's earlier members are as they were.
        for (o, n) in old.iter().flat_map(|g| &g.widgets).zip(new.widgets.iter().filter(|w| had.contains(&w.obj))) {
            if o.obj != n.obj || o.rect != n.rect || o.page != n.page {
                return Err(bad_readback());
            }
        }
        if let Some(p) = &self.props {
            return verify_props(after, new, p);
        }
        drawn(after, kind, w, w.state.as_deref().unwrap_or("Off"))
    }
}

// ---- form.update ------------------------------------------------------------------------------

struct Update {
    name: String,
    props: Props,
}

impl Mutation for Update {
    fn label(&self) -> &str {
        "form.update"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let before = guarded(doc)?;
        let f = unique(&before, &self.name)?;
        let pages = widget_pages(f);
        let allowed = scope(doc, &before, &[f], pages);
        let name = apply_props(doc, &self.name, &self.props)?;
        if let Some(c) = control {
            c.check()?;
        }
        let mut out = Map::new();
        out.insert("name".into(), json!(name));
        Ok(Some(Staged { allowed, fields: out }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        let old = unique(&a, &self.name)?;
        let prefix = old.name.rsplit_once('.').map(|(p, _)| format!("{p}.")).unwrap_or_default();
        let new_name = match &self.props.fp.name {
            Some(n) => format!("{prefix}{n}"),
            None => old.name.clone(),
        };
        let new = b.iter().find(|f| f.obj == old.obj).ok_or_else(bad_readback)?;
        if a.len() != b.len() || new.name != new_name || new.kind != old.kind || new.widgets.len() != old.widgets.len() {
            return Err(bad_readback());
        }
        rest_same(&a, after, &b, &[old.name.as_str()])?;
        for (i, (o, n)) in old.widgets.iter().zip(&new.widgets).enumerate() {
            let moved = self.props.fp.rect.is_some_and(|(w, _)| w == i);
            if o.obj != n.obj || o.page != n.page || (!moved && o.rect != n.rect) {
                return Err(bad_readback());
            }
        }
        verify_props(after, new, &self.props)
    }
}

// ---- form.delete ------------------------------------------------------------------------------

struct Delete {
    name: String,
}

impl Mutation for Delete {
    fn label(&self) -> &str {
        "form.delete"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let before = guarded(doc)?;
        let f = unique(&before, &self.name)?;
        if before.iter().any(|g| g.obj != f.obj && calculated(g) && reads_field(g, &f.name)) {
            return Err(dependency());
        }
        crate::forms::untagged(doc, &f.widgets)?;
        let allowed = scope(doc, &before, &[f], widget_pages(f));
        forms::delete_field(doc, &self.name).map_err(why)?;
        if let Some(c) = control {
            c.check()?;
        }
        Ok(Some(Staged { allowed, fields: Map::new() }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        let old = unique(&a, &self.name)?;
        let on = on_pages(after);
        if b.len() + 1 != a.len()
            || b.iter().any(|f| f.obj == old.obj || f.name == self.name)
            || old.widgets.iter().any(|w| on.contains(&w.obj))
        {
            return Err(bad_readback());
        }
        rest_same(&a, after, &b, &[self.name.as_str()])
    }
}

// ---- form.tab_order ---------------------------------------------------------------------------

struct Tabs {
    pages: Option<Vec<usize>>,
    order: Option<(TabOrder, Option<&'static [u8]>)>,
    name: Option<String>,
    earlier: bool,
}

fn tab_signature(doc: &Document) -> Result<(Vec<Vec<usize>>, Vec<Option<Vec<u8>>>), ErrorBody> {
    let ranks = fields(doc)?.iter().map(|f| f.widgets.iter().map(|w| w.tab).collect()).collect();
    let tabs = pdfcraft_model::pages(doc).iter().map(|p| p.dict.name(b"Tabs").map(<[u8]>::to_vec)).collect();
    Ok((ranks, tabs))
}

/// A page's fields in tab order, each by name at its first widget there.
fn page_order(all: &[Field], page: usize) -> Vec<String> {
    let mut on: Vec<(usize, &str)> = all
        .iter()
        .filter_map(|f| f.widgets.iter().filter(|w| w.page == Some(page)).map(|w| w.tab).min().map(|t| (t, f.name.as_str())))
        .collect();
    on.sort();
    on.into_iter().map(|(_, n)| n.to_owned()).collect()
}

fn annots(doc: &Document) -> Vec<Vec<ObjRef>> {
    pdfcraft_model::pages(doc)
        .iter()
        .map(|p| {
            let mut l: Vec<ObjRef> = p
                .dict
                .get(b"Annots")
                .map(|a| doc.resolve(a))
                .and_then(|a| a.as_array().cloned())
                .unwrap_or_default()
                .iter()
                .filter_map(Object::as_ref)
                .collect();
            l.sort();
            l
        })
        .collect()
}

impl Tabs {
    fn page_of(&self, all: &[Field]) -> Result<usize, ErrorBody> {
        let f = unique(all, self.name.as_deref().ok_or_else(refused)?)?;
        let on = widget_pages(f);
        match &self.pages {
            None => on.into_iter().next().ok_or_else(refused),
            Some(p) if p.len()==1 && on.contains(&p[0]) => Ok(p[0]),
            _ => Err(refused()),
        }
    }
    fn move_on_page(&self,doc:&mut Document,all:&[Field],page:usize,name:&str) -> Result<(),ErrorBody> {
        let mut order=page_order(all,page);
        let at=order.iter().position(|n| n==name).ok_or_else(refused)?;
        let Some(next)=(if self.earlier { at.checked_sub(1) } else { at.checked_add(1).filter(|i| *i<order.len()) }) else {return Ok(());};
        order.swap(at,next);
        let groups: std::collections::HashMap<_,_> = all.iter().map(|f|(f.name.as_str(),f)).collect();
        if groups.len()!=all.len() {return Err(refused());}
        let mut ordered=Vec::new();
        for n in order {
            let mut widgets:Vec<_>=groups[n.as_str()].widgets.iter().filter(|w|w.page==Some(page)).collect();
            widgets.sort_by_key(|w|w.tab);
            ordered.extend(widgets.iter().map(|w|w.obj));
        }
        let set:HashSet<_>=ordered.iter().copied().collect();
        let pages=pdfcraft_model::pages(doc);
        let p=pages.get(page).ok_or_else(refused)?;
        let a=doc.resolve(p.dict.get(b"Annots").ok_or_else(refused)?);
        let mut list=a.as_array().cloned().ok_or_else(refused)?;
        let mut widgets=ordered.into_iter();
        for item in &mut list {
            if item.as_ref().is_some_and(|r|set.contains(&r)) { *item=Object::Ref(widgets.next().ok_or_else(refused)?); }
        }
        if widgets.next().is_some() {return Err(refused());}
        doc.update_dict(p.obj,|d|{d.set(b"Annots".to_vec(),Object::Array(list));d.remove(b"Tabs");}).map_err(|_|refused())
    }

}

impl Mutation for Tabs {
    fn label(&self) -> &str {
        "form.tab_order"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let before = guarded(doc)?;
        let count = pdfcraft_model::pages(doc).len();
        let pages: Vec<usize> = match (&self.order, &self.name) {
            (Some(_), _) => self.pages.clone().unwrap_or_else(|| (0..count).collect()),
            _ => vec![self.page_of(&before)?],
        };
        if pages.iter().any(|p| *p >= count) {
            return Err(invalid("The page does not exist."));
        }
        let signature = tab_signature(doc)?;
        let allowed = scope(doc, &before, &[], pages.iter().copied().collect());
        let allowed = AllowedChanges { new_objects: false, pages: BTreeSet::new(), ..allowed };
        match (&self.order, &self.name) {
            (Some((order, _)), _) => forms::set_tab_order(doc, &pages, *order).map_err(why)?,
            (None, Some(n)) => self.move_on_page(doc, &before, pages[0], n)?,
            _ => return Err(refused()),
        };

        if tab_signature(doc)? == signature {
            return Ok(None);
        }
        Ok(Some(Staged { allowed, fields: Map::new() }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let (a, b) = (fields(before)?, fields(after)?);
        if a.len() != b.len() || annots(before) != annots(after) {
            return Err(bad_readback());
        }
        rest_same(&a, after, &b, &[])?;
        if let Some((_, code)) = &self.order {
            let tabs = pdfcraft_model::pages(after);
            let was = pdfcraft_model::pages(before);
            let count = tabs.len();
            let chosen = self.pages.clone().unwrap_or_else(|| (0..count).collect());
            for (i, (n, o)) in tabs.iter().zip(&was).enumerate() {
                let want = if chosen.contains(&i) { code.map(<[u8]>::to_vec) } else { o.dict.name(b"Tabs").map(<[u8]>::to_vec) };
                if n.dict.name(b"Tabs").map(<[u8]>::to_vec) != want {
                    return Err(bad_readback());
                }
            }
            return Ok(());
        }
        let page = self.page_of(&a)?;
        let (mut x, mut y) = (page_order(&a, page), page_order(&b, page));
        let moved = self.name.as_deref().ok_or_else(refused)?;
        let (i, j) = (x.iter().position(|n| n == moved), y.iter().position(|n| n == moved));
        let step = i.zip(j).is_some_and(|(i,j)| if self.earlier { j+1==i } else { i+1==j });
        x.retain(|n| n != moved);
        y.retain(|n| n != moved);
        if step && x == y { Ok(()) } else { Err(bad_readback()) }
    }
}

// ---- form.flatten -----------------------------------------------------------------------------

struct Flatten {
    pages: Option<Vec<usize>>,
}

fn xobjects(doc: &Document, page: usize) -> usize {
    pdfcraft_model::pages(doc)
        .get(page)
        .and_then(|p| p.dict.get(b"Resources").map(|r| doc.resolve(r)))
        .and_then(|r| r.as_dict().and_then(|d| d.get(b"XObject")).map(|x| doc.resolve(x)))
        .and_then(|x| x.as_dict().map(|d| d.iter().filter(|(k, _)| k.starts_with(b"PCFl")).count()))
        .unwrap_or(0)
}

fn state_of(w: &forms::Widget) -> &str {
    w.state.as_deref().unwrap_or("Off")
}

impl Flatten {
    fn pages(&self, count: usize) -> Result<Vec<usize>, ErrorBody> {
        let pages = self.pages.clone().unwrap_or_else(|| (0..count).collect());
        if pages.iter().any(|p| *p >= count) {
            return Err(invalid("The page does not exist."));
        }
        Ok(pages)
    }
}

impl Mutation for Flatten {
    fn label(&self) -> &str {
        "form.flatten"
    }
    fn apply(&self, doc: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if let Some(c) = control {
            c.check()?;
        }
        let mut all = guarded(doc)?;
        let pages = self.pages(pdfcraft_model::pages(doc).len())?;
        let on = |w: &forms::Widget| !w.hidden && w.page.is_some_and(|p| pages.contains(&p));
        // A visible widget without a drawable appearance would stay behind: redraw it first.
        let missing: Vec<String> = all
            .iter()
            .filter(|f| f.widgets.iter().any(|w| on(w) && drawn(doc, f.kind, w, state_of(w)).is_err()))
            .map(|f| f.name.clone())
            .collect();
        for name in &missing {
            forms::redraw_field(doc, name).map_err(why)?;
        }
        if !missing.is_empty() {
            all = fields(doc)?;
        }
        let mut expected = 0;
        for f in &all {
            for w in f.widgets.iter().filter(|w| on(w)) {
                drawn(doc, f.kind, w, state_of(w))?;
                expected += 1;
            }
        }
        if expected == 0 {
            return Ok(None);
        }
        let touched: Vec<&Field> = all.iter().filter(|f| f.widgets.iter().any(|w| on(w))).collect();
        crate::forms::untagged(doc, touched.iter().flat_map(|f| f.widgets.iter().filter(|w| on(w))))?;
        let allowed = scope(doc, &all, &touched, pages.iter().copied().collect());
        let flat = pdfcraft_edit::flatten(doc, &pages, false, true).map_err(|e| {
            refused().detail("why", json!(e.to_string()))
        })?;
        if flat != expected {
            return Err(refused());
        }
        if let Some(c) = control {
            c.check()?;
        }
        let mut out = Map::new();
        out.insert("flattened".into(), json!(flat));
        Ok(Some(Staged { allowed, fields: out }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let a = fields(before)?;
        let b = fields(after)?;
        let count = pdfcraft_model::pages(before).len();
        let pages = self.pages(count)?;
        if pdfcraft_model::pages(after).len() != count {
            return Err(bad_readback());
        }
        let on = |w: &forms::Widget| !w.hidden && w.page.is_some_and(|p| pages.contains(&p));
        // No widget of the flattened pages is left, and each page gained one drawn form per widget.
        for f in &b {
            if f.widgets.iter().any(|w| on(w)) {
                return Err(bad_readback());
            }
        }
        for &p in &pages {
            let flat = a.iter().flat_map(|f| &f.widgets).filter(|w| w.page == Some(p) && !w.hidden).count();
            if xobjects(after, p) != xobjects(before, p) + flat {
                return Err(bad_readback());
            }
        }
        // Fields with no widget on those pages are exactly as they were.
        let kept: Vec<Field> = a.iter().filter(|f| !f.widgets.iter().any(|w| on(w))).cloned().collect();
        rest_same(&kept, after, &b, &[])
    }
}

// ---- wire -------------------------------------------------------------------------------------

pub fn parse(command: &Map<String, Value>) -> Result<Box<dyn Mutation>, ErrorBody> {
    let bad = || invalid("The form command's parameters are not valid.");
    Ok(match command["kind"].as_str() {
        Some("form.create") => Box::new(Create::parse(command)?),
        Some("form.update") => {
            let props = command.get("props").and_then(Value::as_object).ok_or_else(bad)?;
            Box::new(Update { name: name_arg(command)?, props: parse_props(props)? })
        }
        Some("form.bulk") => Box::new(bulk::Bulk::parse(command)?),
        Some("form.duplicate") => Box::new(bulk::Duplicate(name_arg(command)?)),
        Some("form.delete") => Box::new(Delete { name: name_arg(command)? }),
        Some("form.tab_order") => {
            let order = match command.get("order") {
                None | Some(Value::Null) => None,
                Some(v) => Some(match v.as_str() {
                    Some("row") => (TabOrder::Row, Some(&b"R"[..])),
                    Some("column") => (TabOrder::Column, Some(&b"C"[..])),
                    Some("structure") => (TabOrder::Structure, Some(&b"S"[..])),
                    Some("annotations") => (TabOrder::Annotations, None),
                    _ => return Err(bad()),
                }),
            };
            let name = match command.get("name") {
                None | Some(Value::Null) => None,
                Some(_) => Some(name_arg(command)?),
            };
            let earlier = match command.get("earlier") {
                None | Some(Value::Null) => false,
                Some(v) => v.as_bool().ok_or_else(bad)?,
            };
            // Either a page order for pages, or one field moved one place.
            if order.is_some() == name.is_some() {
                return Err(bad());
            }
            Box::new(Tabs { pages: pages_arg(command)?, order, name, earlier })
        }
        Some("form.flatten") => Box::new(Flatten { pages: pages_arg(command)? }),
        _ => return Err(bad()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formula_tests::pdf_custom;
    use std::sync::Arc;

    fn reopen(doc: &Document) -> Document {
        let bytes = pdfcraft_cos::write_incremental(doc, &Default::default()).unwrap();
        Document::open(Arc::new(bytes)).unwrap()
    }

    fn command(value: Value) -> Box<dyn Mutation> {
        parse(value.as_object().unwrap()).unwrap()
    }

    /// Applies, saves, reopens and runs the edit's own check.
    fn commit(doc: &Document, edit: &dyn Mutation) -> Document {
        let before = reopen(doc);
        let mut staged = reopen(doc);
        edit.apply(&mut staged, None).unwrap().unwrap();
        let saved = reopen(&staged);
        edit.check(&before, &saved).unwrap();
        saved
    }

    fn blank() -> Document {
        Document::open(Arc::new(pdf_custom("", "<< >>", ""))).unwrap()
    }

    #[test]
    fn bulk_edit_and_independent_radio_copy_round_trip() {
        let mut doc = blank();
        for (i,n) in ["a","b"].into_iter().enumerate() {
            doc = commit(&doc,&*command(json!({"kind":"form.create","page":0,"type":"text","name":n,"rect":[10+i*20,20,90+i*20,45]})));
        }
        doc=commit(&doc,&*command(json!({"kind":"form.bulk","names":["a","b"],"props":{"required":true},"alignment":"left"})));
        let fields_now=fields(&doc).unwrap();
        assert!(fields_now.iter().all(|f| f.has(flags::REQUIRED) && f.widgets[0].rect[0]==10.));
        for (i,e) in ["yes","no"].into_iter().enumerate() {
            let group=if i==0 {"name"} else {"group"};
            doc=commit(&doc,&*command(json!({"kind":"form.create","page":0,"type":"radio",(group):"r","export":e,"rect":[10+i*20,70,25+i*20,85]})));
        }
        doc=commit(&doc,&*command(json!({"kind":"form.update","name":"r","props":{"radio_exports":["A","B"]}})));
        doc=commit(&doc,&*command(json!({"kind":"form.create","page":0,"type":"radio","group":"r","export":"C","rect":[70,70,85,85]})));
        doc=commit(&doc,&*command(json!({"kind":"form.duplicate","name":"r"})));
        let edit_field = |doc: &Document, cmd: Value| {
            let edit = crate::forms::parse(doc, cmd.as_object().unwrap()).unwrap();
            commit(doc, &*edit)
        };
        doc = edit_field(&doc, json!({"kind":"form.fill", "name":"r", "values":["A"]}));
        doc = edit_field(&doc, json!({"kind":"form.fill", "name":"r copy 1", "values":["B"]}));
        let all = fields(&doc).unwrap();
        let original = unique(&all, "r").unwrap();
        let copy = unique(&all, "r copy 1").unwrap();
        assert_eq!(original.value, ["yes"]);
        assert_eq!(copy.value, ["no"]);
        assert_eq!(copy.widgets[1].state.as_deref(), Some("no"));
        assert_ne!(original.widgets[1].state, copy.widgets[1].state);
        doc = edit_field(&doc, json!({"kind":"form.reset", "name":"r copy 1"}));
        let all = fields(&doc).unwrap();
        assert_eq!(unique(&all, "r").unwrap().value, ["yes"]);
        assert!(unique(&all, "r copy 1").unwrap().value.is_empty());
        doc = commit(&doc, &*command(json!({"kind":"form.flatten"})));
        assert!(fields(&doc).unwrap().is_empty());
    }

    #[test]
    fn displayed_boxes_round_trip_through_create_and_update() {
        let doc = blank();
        let edit = crate::forms::parse(&doc, json!({"kind":"form.create","page":0,"box":[10,20,110,50],"type":"text","name":"b"}).as_object().unwrap()).unwrap();
        let doc = commit(&doc, &*edit);
        let edit = crate::forms::parse(&doc, json!({"kind":"form.update","name":"b","props":{"box":[30,40,130,70]}}).as_object().unwrap()).unwrap();
        let doc = commit(&doc, &*edit);
        let listed = crate::forms::list(&doc, "d", "l", 0).unwrap();
        let shown: Vec<f64> = listed["fields"][0]["widgets"][0]["box"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        for (got, want) in shown.iter().zip([30., 40., 130., 70.]) {
            assert!((got - want).abs() < 1e-6, "{shown:?}");
        }
    }

    #[test]
    fn create_update_move_and_delete_keep_the_field_tree_in_step() {
        let doc = commit(
            &blank(),
            &*command(json!({"kind":"form.create","page":0,"rect":[10,20,110,50],"type":"text","name":"price"})),
        );
        let doc = commit(
            &doc,
            &*command(json!({"kind":"form.create","page":0,"rect":[10,60,110,90],"type":"combo",
                "options":[["a","Alpha"],"Beta"],"name":"pick","props":{"tooltip":"Choose","required":true}})),
        );
        let doc = commit(
            &doc,
            &*command(json!({"kind":"form.update","name":"price","props":{
                "rect":[20,30,140,60],"tooltip":"Unit price","validate":{"min":0,"max":100},
                "format":{"type":"number","decimals":2}}})),
        );
        let doc = commit(&doc, &*command(json!({"kind":"form.delete","name":"pick"})));
        assert_eq!(forms::fields(&doc).len(), 1);
        assert_eq!(forms::fields(&doc)[0].widgets[0].rect, [20., 30., 140., 60.]);
    }

    #[test]
    fn radio_group_gains_a_member_and_a_calculation_is_declared() {
        let mut doc = blank();
        for (export, rect) in [("A", [10, 10, 30, 30]), ("B", [40, 10, 60, 30])] {
            doc = commit(
                &doc,
                &*command(json!({"kind":"form.create","page":0,"rect":rect,"type":"radio","group":"choice","export":export})),
            );
        }
        assert_eq!(forms::fields(&doc)[0].widgets.len(), 2);
        for n in ["a", "b", "total"] {
            doc = commit(&doc, &*command(json!({"kind":"form.create","page":0,"rect":[10,100,90,120],"type":"text","name":n})));
        }
        doc = commit(
            &doc,
            &*command(json!({"kind":"form.update","name":"total","props":{"calculate":{"op":"sum","fields":["a","b"]}}})),
        );
        let fill = crate::forms::parse(&doc, json!({"kind":"form.fill","name":"a","values":["3"]}).as_object().unwrap()).unwrap();
        let doc = commit(&doc, &*fill);
        assert_eq!(forms::fields(&doc).iter().find(|f| f.name == "total").unwrap().value, ["3"]);
    }

    #[test]
    fn calculation_cycles_and_dangling_dependencies_are_refused() {
        let mut doc = blank();
        for n in ["a", "b"] {
            doc = commit(&doc, &*command(json!({"kind":"form.create","page":0,"rect":[10,10,90,30],"type":"text","name":n})));
        }
        let sum = |name: &str, of: &str| json!({"kind":"form.update","name":name,"props":{"calculate":{"op":"sum","fields":[of]}}});
        let doc = commit(&doc, &*command(sum("a", "b")));
        let mut staged = reopen(&doc);
        assert!(command(sum("b", "a")).apply(&mut staged, None).is_err());
        assert!(command(json!({"kind":"form.delete","name":"b"})).apply(&mut reopen(&doc), None).is_err());
        assert!(command(json!({"kind":"form.update","name":"b","props":{"name":"c"}})).apply(&mut reopen(&doc), None).is_err());
    }

    #[test]
    fn tab_order_and_flatten_produce_verified_results() {
        let mut doc = blank();
        for (n, y) in [("a", 150), ("b", 100), ("c", 50)] {
            doc = commit(&doc, &*command(json!({"kind":"form.create","page":0,"rect":[10,y,90,y+20],"type":"text","name":n})));
        }
        let doc = commit(&doc, &*command(json!({"kind":"form.tab_order","order":"row"})));
        let doc = commit(&doc, &*command(json!({"kind":"form.tab_order","name":"a","earlier":false})));
        let flat = commit(&doc, &*command(json!({"kind":"form.flatten"})));
        assert!(forms::fields(&flat).is_empty());
        assert!(forms::fields(&doc).len() == 3);
    }

    #[test]
    fn unknown_properties_and_signatures_are_refused() {
        assert!(parse(json!({"kind":"form.update","name":"x","props":{"onclick":"app.alert(1)"}}).as_object().unwrap()).is_err());
        assert!(parse(json!({"kind":"form.create","page":0,"rect":[0,0,50,50],"type":"signature"}).as_object().unwrap()).is_err());
        assert!(parse(json!({"kind":"form.update","name":"x","props":{"calculate":{"op":"js","fields":["a"]}}}).as_object().unwrap()).is_err());
    }
}
