//! Native formula editing (MATH-2). A formula is one isolated Form XObject drawn with paths and a single
//! fill colour (no text, fonts, images or strokes), placed on the page by `q 1 0 0 1 x y cm /DfvF… Do Q`,
//! plus a bounded JSON record of its exact source in the form's `/PieceInfo /DFV /Private` stream.
//!
//! The record is trusted only after it is validated against the form it describes (schema, size bounds and the
//! SHA-256 of the form's decoded content); a record that fails leaves the vectors on the page and the formula
//! is not offered for editing. Replacing a formula rewrites only its form and record objects in place, so the
//! page content and the placement are untouched. Insertion appends to the page contents (the original content
//! streams stay byte-identical) inside an isolating `q … Q`.
use crate::transaction::{Mutation, Staged, random_hex};
use crate::verify::{AllowedChanges, digest};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND, REFUSED};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub const KINDS: [&str; 3] = [
    "formula.insert",
    "formula.replace",
    "formula.replace_pdftex",
];
/// Equals the renderer's own per-expression limit (16 KiB); it also refuses oversize sources itself.
pub const MAX_SOURCE: usize = 16 * 1024;
const SCHEMA: &str = "dfv.formula";
const VERSION: u64 = 1;
const PIECE: &[u8] = b"DFV";
const PREFIX: &str = "DfvF";
const MAX_RECORD: usize = 64 << 10;
const MAX_CONTENT: usize = 8 << 20;
const MAX_XOBJECTS: usize = 4096;
const MAX_COORD: f64 = 1.0e6;

fn refused(reason: &'static str, message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason(reason)
}
fn invalid(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn missing() -> ErrorBody {
    ErrorBody::new(NOT_FOUND, "No such formula. It may already be gone.")
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

/// Map a renderer refusal to a stable product reason.
fn math_refusal(error: dfv_math::FormulaError) -> ErrorBody {
    let reason = match error.code.as_str() {
        "invalid_syntax" => "invalid_syntax",
        "unsupported_syntax" => "unsupported_syntax",
        "missing_glyph" => "missing_glyph",
        "source_too_large" => "source_too_large",
        "renderer_output_limit" | "output_too_large" | "resource_limit" => "renderer_output_limit",
        "bad_request" => "bad_request",
        _ => "renderer_failed",
    };
    refused(reason, &error.message)
}

/// One trusted formula found in a document.
#[derive(Debug, Clone, PartialEq)]
pub struct Formula {
    pub source_bounds: Option<[f64; 4]>,
    pub page: usize,
    pub xref: u32,
    pub record: u32,
    pub name: String,
    pub id: String,
    pub source: String,
    pub display: bool,
    pub size: f64,
    /// Baseline origin on the page, user space.
    pub x: f64,
    pub y: f64,
    /// Linear part `[a b c d]` of the placement (identity on an upright page; turns the formula upright
    /// on a rotated one).
    pub matrix: [f64; 4],
    pub bbox: [f64; 4],
    pub advance: f64,
    pub ascent: f64,
    pub descent: f64,
}

impl Formula {
    /// Where the formula is drawn as the page is displayed: `[x0, y0, x1, y1]`, origin top-left, rotation applied.
    pub fn display_rect(&self, document: &Document) -> Option<[f64; 4]> {
        let page = pdfcraft_model::pages(document).into_iter().nth(self.page)?;
        let [a, b, c, d] = self.matrix;
        let place = pdfcraft_content::Matrix([a, b, c, d, self.x, self.y]);
        let view = pdfcraft_content::Matrix(page.view_matrix(document)).invert()?;
        let r = view.bbox(place.bbox(self.bbox));
        let h = page.display_size(document).1;
        Some([r[0], h - r[3], r[2], h - r[1]])
    }

    pub fn to_json(&self, document: &Document) -> Value {
        json!({"page":self.page,"xref":self.xref,"id":self.id,"source":self.source,"display":self.display,
            "size":self.size,"x":self.x,"y":self.y,"bbox":self.bbox,"rect":self.display_rect(document),
            "metrics":{"advance":self.advance,"ascent":self.ascent,"descent":self.descent}})
    }
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|v| v.is_finite())
}

fn array4(value: &Value) -> Option<[f64; 4]> {
    let a = value.as_array()?;
    if a.len() != 4 {
        return None;
    }
    Some([
        number(&a[0])?,
        number(&a[1])?,
        number(&a[2])?,
        number(&a[3])?,
    ])
}

/// Read one form and validate its record against it. `None` means untrusted (not offered for editing).
fn read(document: &Document, page: usize, name: &str, object: &Object) -> Option<Formula> {
    let reference = object.as_ref()?;
    let form = document.resolve(object);
    let Object::Stream(form) = &*form else {
        return None;
    };
    if form.dict.name(b"Subtype") != Some(b"Form") {
        return None;
    }
    let piece = document.dict(form.dict.get(b"PieceInfo")?)?;
    let private = document.dict(piece.get(PIECE)?)?;
    let record = private.get(b"Private")?.as_ref()?;
    let Object::Stream(record_stream) = &*document.get(record) else {
        return None;
    };
    let record_bytes = record_stream.decoded_within(MAX_RECORD).ok()?;
    let json: Value = serde_json::from_slice(&record_bytes).ok()?;
    if json["schema"] != SCHEMA || json["v"] != VERSION {
        return None;
    }
    let content = form.decoded_within(MAX_CONTENT).ok()?;
    if json["content"]["sha256"].as_str()? != digest(&content) {
        return None;
    }
    let source = json["source"].as_str()?.to_owned();
    if source.len() > MAX_SOURCE || !name.starts_with(PREFIX) {
        return None;
    }
    let bbox = array4(&json["bbox"])?;
    Some(Formula {
        source_bounds: match json.get("source_bounds") {
            None | Some(Value::Null) => None,
            Some(v) => Some(array4(v)?),
        },
        page,
        xref: reference.num,
        record: record.num,
        name: name.to_owned(),
        id: json["id"].as_str()?.to_owned(),
        source,
        display: json["display"].as_bool()?,
        size: number(&json["size"])?,
        x: number(&json["placement"]["x"])?,
        y: number(&json["placement"]["y"])?,
        matrix: match json["placement"].get("matrix") {
            None => [1.0, 0.0, 0.0, 1.0],
            Some(v) => array4(v)?,
        },
        bbox,
        advance: number(&json["metrics"]["advance"])?,
        ascent: number(&json["metrics"]["ascent"])?,
        descent: number(&json["metrics"]["descent"])?,
    })
}

/// Every trusted formula, in page order. Bounded; untrusted records are skipped.
pub fn list(document: &Document) -> Vec<Formula> {
    let mut found = Vec::new();
    let mut scanned = 0;
    for (index, page) in pdfcraft_model::pages(document).iter().enumerate() {
        let Some(resources) = page.dict.get(b"Resources").and_then(|v| document.dict(v)) else {
            continue;
        };
        let Some(xobjects) = resources.get(b"XObject").and_then(|v| document.dict(v)) else {
            continue;
        };
        for (name, object) in xobjects.iter() {
            scanned += 1;
            if scanned > MAX_XOBJECTS {
                return found;
            }
            if let Ok(name) = std::str::from_utf8(name)
                && let Some(formula) = read(document, index, name, object)
            {
                found.push(formula);
            }
        }
    }
    found
}

#[derive(Debug)]
pub struct FormulaMutation {
    kind: String,
    page: usize,
    x: f64,
    y: f64,
    matrix: [f64; 4],
    source: String,
    display: bool,
    size: f64,
    id: String,
    /// `formula.replace`: the formula being rewritten in place.
    target: Option<Formula>,
    source_target: Option<crate::source_formula::SourceFormula>,
    source_bounds: Option<[f64; 4]>,
}

impl FormulaMutation {
    pub fn parse(document: &Document, command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let kind = command["kind"].as_str().unwrap_or("").to_owned();
        let source = command
            .get("source")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("source must be a string."))?
            .to_owned();
        if source.len() > MAX_SOURCE {
            return Err(refused(
                "source_too_large",
                "That formula is too long; it was left unchanged.",
            ));
        }
        if source.trim().is_empty() {
            return Err(refused("invalid_syntax", "Type a formula to place."));
        }
        let size = match command.get("size") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                number(v)
                    .filter(|s| (1.0..=400.0).contains(s))
                    .ok_or_else(|| invalid("size must be between 1 and 400 points."))?,
            ),
        };
        let display = match command.get("display") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_bool()
                    .ok_or_else(|| invalid("display must be true or false."))?,
            ),
        };
        if kind == "formula.replace" {
            let xref = command
                .get("xref")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(missing)?;
            let target = list(document)
                .into_iter()
                .find(|f| f.xref == xref)
                .ok_or_else(missing)?;
            return Ok(Self {
                kind,
                page: target.page,
                x: target.x,
                y: target.y,
                matrix: target.matrix,
                source,
                display: display.unwrap_or(target.display),
                size: size.unwrap_or(target.size),
                id: target.id.clone(),
                source_bounds: target.source_bounds,
                source_target: None,
                target: Some(target),
            });
        }
        let page = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|p| *p < pdfcraft_model::pages(document).len())
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let coordinate = |key: &str| {
            command
                .get(key)
                .and_then(number)
                .filter(|v| v.abs() <= MAX_COORD)
                .ok_or_else(|| invalid("x and y must be finite page coordinates."))
        };
        let (mut x, mut y) = (coordinate("x")?, coordinate("y")?);
        let mut matrix = [1.0, 0.0, 0.0, 1.0];
        match command.get("space").and_then(Value::as_str) {
            None | Some("page") => {}
            Some("display") => {
                // The point as the page is shown (origin top-left, rotation and crop applied).
                let page = &pdfcraft_model::pages(document)[page];
                let view = pdfcraft_content::Matrix(page.view_matrix(document));
                let height = page.display_size(document).1;
                if !(0.0..=height).contains(&y) {
                    return Err(invalid("y is outside the page."));
                }
                (x, y) = view.apply(x, height - y);
                matrix = [view.0[0], view.0[1], view.0[2], view.0[3]];
            }
            Some(_) => return Err(invalid("space must be \"page\" or \"display\".")),
        }
        let source_target = if kind == "formula.replace_pdftex" {
            matrix = [1., 0., 0., 1.];
            Some(crate::source_formula::SourceFormula::locate(
                document, page, x, y,
            )?)
        } else {
            None
        };
        let source_bounds = source_target.as_ref().map(|s| s.rect);
        Ok(Self {
            source_target,
            source_bounds,
            kind,
            page,
            x,
            y,
            matrix,
            source,
            display: display.unwrap_or(false),
            size: size.unwrap_or(12.0),
            id: format!("f{}", random_hex(6)?),
            target: None,
        })
    }

    fn name(&self) -> String {
        format!("{PREFIX}{}", self.id)
    }
}

fn number_text(v: f64) -> String {
    let t = format!("{v:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_owned()
}

impl Mutation for FormulaMutation {
    fn label(&self) -> &str {
        &self.kind
    }

    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        checkpoint(control)?;
        let mut renderer = dfv_math::Renderer::new();
        let artifact = renderer
            .render(&self.source, self.display, self.size)
            .map_err(math_refusal)?;
        checkpoint(control)?;
        let form =
            dfv_math::svg_to_pdf_content(&artifact.svg, &artifact.metrics).map_err(math_refusal)?;
        let (x, y) = self.source_target.as_ref().map_or((self.x, self.y), |s| {
            (s.rect[0] - form.bbox[0], s.rect[1] - form.bbox[1])
        });
        if let Some(bounds) = self.source_bounds {
            let [a, b, c, d] = form.bbox;
            if x + a < bounds[0] - 0.01
                || y + b < bounds[1] - 0.01
                || x + c > bounds[2] + 0.01
                || y + d > bounds[3] + 0.01
            {
                return Err(refused(
                    "formula_does_not_fit",
                    "The replacement does not fit the original formula box; shorten it or reduce its size. Nothing was changed.",
                ));
            }
        }
        if let Some(source) = &self.source_target {
            source.clear(document, control)?;
        }
        let content = form.content.into_bytes();
        let m = &artifact.metrics;
        let record = json!({
            "schema": SCHEMA, "v": VERSION, "id": self.id, "source": self.source,
            "display": self.display, "size": self.size, "color": "#000000",
            "placement": {"x": x, "y": y, "matrix": self.matrix},
            "source_bounds": self.source_bounds,
            "metrics": {"advance": m.advance, "ascent": m.ascent, "descent": m.descent, "ink": m.ink},
            "bbox": form.bbox,
            "renderer": {"name": "dfv-math", "layout": "ratex 0.1.14", "font": "mathjax-newcm-font 4.1.3 profile"},
            "content": {"sha256": digest(&content)},
        });
        let record_bytes = serde_json::to_vec(&record).map_err(|_| {
            refused(
                "renderer_failed",
                "The formula record could not be written.",
            )
        })?;
        if record_bytes.len() > MAX_RECORD {
            return Err(refused(
                "renderer_output_limit",
                "That formula's record is too large.",
            ));
        }
        let mut form_dict = Dict::new();
        form_dict.set(b"Type".to_vec(), Object::name("XObject"));
        form_dict.set(b"Subtype".to_vec(), Object::name("Form"));
        form_dict.set(b"FormType".to_vec(), Object::Int(1));
        form_dict.set(
            b"BBox".to_vec(),
            Object::Array(form.bbox.iter().map(|v| Object::Real(*v)).collect()),
        );
        form_dict.set(b"Resources".to_vec(), Object::Dict(Dict::new()));
        let pages = pdfcraft_model::pages(document);
        let page = pages
            .get(self.page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let mut staged = Staged::default();
        let mut allowed = AllowedChanges {
            pages: BTreeSet::from([self.page]),
            ..AllowedChanges::default()
        };
        let (form_ref, label) = if let Some(target) = &self.target {
            // Replace in place: same form and record objects, so the page content is untouched.
            let form_ref = pdfcraft_cos::ObjRef {
                num: target.xref,
                generation: document.generation(target.xref),
            };
            let record_ref = pdfcraft_cos::ObjRef {
                num: target.record,
                generation: document.generation(target.record),
            };
            let mut piece = Dict::new();
            let mut private = Dict::new();
            private.set(b"Private".to_vec(), Object::Ref(record_ref));
            piece.set(PIECE.to_vec(), Object::Dict(private));
            form_dict.set(b"PieceInfo".to_vec(), Object::Dict(piece));
            document.set(
                record_ref,
                Object::Stream(Stream::flate(Dict::new(), &record_bytes)),
            );
            document.set(form_ref, Object::Stream(Stream::flate(form_dict, &content)));
            allowed.objects = BTreeSet::from([target.xref, target.record]);
            (form_ref, "Formula updated.")
        } else {
            let record_ref =
                document.add(Object::Stream(Stream::flate(Dict::new(), &record_bytes)));
            let mut piece = Dict::new();
            let mut private = Dict::new();
            private.set(b"Private".to_vec(), Object::Ref(record_ref));
            piece.set(PIECE.to_vec(), Object::Dict(private));
            form_dict.set(b"PieceInfo".to_vec(), Object::Dict(piece));
            let form_ref = document.add(Object::Stream(Stream::flate(form_dict, &content)));
            let name = self.name();
            let mut resources = page
                .dict
                .get(b"Resources")
                .and_then(|v| document.dict(v))
                .unwrap_or_default();
            let mut xobjects = resources
                .get(b"XObject")
                .and_then(|v| document.dict(v))
                .unwrap_or_default();
            xobjects.set(name.as_bytes().to_vec(), Object::Ref(form_ref));
            resources.set(b"XObject".to_vec(), Object::Dict(xobjects));
            let old: Vec<Object> = match page.dict.get(b"Contents") {
                None | Some(Object::Null) => Vec::new(),
                Some(o) => match &*document.resolve(o) {
                    Object::Array(items) => items.clone(),
                    Object::Stream(_) => vec![o.clone()],
                    _ => {
                        return Err(refused(
                            "page_content_unreadable",
                            "This page's content could not be read safely; nothing was changed.",
                        ));
                    }
                },
            };
            let placement = format!(
                "{}q {} {} {} {} {} {} cm /{name} Do Q\n",
                if old.is_empty() { "" } else { "Q\n" },
                number_text(self.matrix[0]),
                number_text(self.matrix[1]),
                number_text(self.matrix[2]),
                number_text(self.matrix[3]),
                number_text(x),
                number_text(y)
            );
            let mut contents = Vec::new();
            if !old.is_empty() {
                // Isolate whatever graphics state the original content leaves open.
                contents.push(Object::Ref(
                    document.add(Object::Stream(Stream::flate(Dict::new(), b"q\n"))),
                ));
            }
            contents.extend(old);
            contents.push(Object::Ref(document.add(Object::Stream(Stream::flate(
                Dict::new(),
                placement.as_bytes(),
            )))));
            document
                .update_dict(page.obj, |d| {
                    d.set(b"Resources".to_vec(), Object::Dict(resources));
                    d.set(b"Contents".to_vec(), Object::Array(contents));
                })
                .map_err(|_| {
                    refused(
                        "formula_unavailable",
                        "The page could not be staged for the formula.",
                    )
                })?;
            allowed.objects = BTreeSet::from([page.obj.num]);
            allowed.new_objects = true;
            allowed.moves_text = self.source_target.is_some();
            (form_ref, "Formula added.")
        };
        staged.fields.insert(
            "formula".into(),
            json!({"page": self.page, "xref": form_ref.num, "id": self.id, "x": self.x, "y": self.y,
                "bbox": form.bbox, "metrics": {"advance": m.advance, "ascent": m.ascent, "descent": m.descent}}),
        );
        staged.fields.insert("reason".into(), json!(label));
        staged.allowed = allowed;
        Ok(Some(staged))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = |why: &str| refused("formula_verification_failed", why);
        let found: Vec<Formula> = list(after)
            .into_iter()
            .filter(|f| f.id == self.id)
            .collect();
        let [formula] = found.as_slice() else {
            return Err(bad("The formula was not found after reopening."));
        };
        if formula.source != self.source
            || formula.display != self.display
            || formula.size != self.size
            || self.source_target.is_none() && (formula.x != self.x || formula.y != self.y)
            || formula.source_bounds != self.source_bounds
            || formula.page != self.page
        {
            return Err(bad(
                "The reopened formula record does not match the request.",
            ));
        }
        if let Some(source) = &self.source_target {
            source.check(before, after, &self.name())?;
        }
        let (was, now) = (list(before).len(), list(after).len());
        if now != was + usize::from(self.target.is_none()) {
            return Err(bad("The number of formulas changed unexpectedly."));
        }
        if self.target.as_ref().is_some_and(|t| t.xref != formula.xref) {
            return Err(bad("The formula moved to a different object."));
        }
        Ok(())
    }
}
