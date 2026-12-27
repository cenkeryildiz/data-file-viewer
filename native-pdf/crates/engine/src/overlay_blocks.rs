//! Read-only compatibility for source PDFStudio plain-text block identities.
//! A record is trusted only with bounded decoding, schema/run/font checks and
//! the original decoded Form's content digest. Unknown/corrupt records survive.
use super::{MAX_CONTENT_BYTES, checkpoint, decode, unsupported};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::Matrix;
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_model::Page;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
const MAX_META: usize = 128 << 10;

struct Reader<'a> {
    document: &'a Document,
    control: Option<&'a ExecutionControl>,
}
impl Reader<'_> {
    fn resolve(&self, object: &Object) -> Result<Object, ErrorBody> {
        let mut current = object.clone();
        let mut seen = HashSet::new();
        for _ in 0..32 {
            checkpoint(self.control)?;
            let Object::Ref(reference) = current else {
                return Ok(current);
            };
            if !seen.insert(reference.num) {
                return Err(unsupported());
            }
            current = (*self
                .document
                .try_get(reference.num)
                .map_err(|_| unsupported())?)
            .clone();
        }
        Err(unsupported())
    }
    fn dict(&self, object: &Object) -> Result<Dict, ErrorBody> {
        self.resolve(object)?
            .as_dict()
            .cloned()
            .ok_or_else(unsupported)
    }
    fn metadata(&self, form: &Stream) -> Option<Object> {
        let piece = self.dict(form.dict.get(b"PieceInfo")?).ok()?;
        let private = self.dict(piece.get(b"PDFStudio")?).ok()?;
        match private.get(b"Private")? {
            Object::Ref(reference) => Some(Object::Ref(*reference)),
            _ => None,
        }
    }
    fn read(&self, form: &Stream, private: &Object) -> Result<Value, String> {
        let Object::Stream(stream) = self
            .resolve(private)
            .map_err(|_| "its record cannot be read")?
        else {
            return Err("its record is not a stream".into());
        };
        let supported = match stream.dict.get(b"Filter") {
            None | Some(Object::Null) => true,
            Some(Object::Name(n)) => n == b"FlateDecode",
            Some(Object::Array(v)) => matches!(v.as_slice(),[Object::Name(n)]if n==b"FlateDecode"),
            _ => false,
        };
        if !supported {
            return Err("its record uses an unsupported encoding".into());
        }
        let bytes =
            decode(&stream, MAX_META).map_err(|_| "its record exceeds the decoding limit")?;
        let value: Value =
            serde_json::from_slice(&bytes).map_err(|_| "its record is not UTF-8 JSON")?;
        validate(self, form, &value)?;
        Ok(value)
    }
}
fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|n| n.is_finite())
}
fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.+-".contains(&c))
}
fn fill(value: &Value) -> bool {
    if value.is_null() {
        return true;
    }
    let Some(value) = value.as_str() else {
        return false;
    };
    let tokens = value.split_whitespace().collect::<Vec<_>>();
    let count = match tokens.last().copied() {
        Some("g") => 1,
        Some("rg") => 3,
        Some("k") => 4,
        _ => return false,
    };
    tokens.len() == count + 1
        && tokens[..count].iter().all(|n| {
            n.bytes().all(|c| c.is_ascii_digit() || b".-".contains(&c))
                && n.parse::<f64>().ok().is_some_and(f64::is_finite)
        })
}
fn validate(reader: &Reader<'_>, form: &Stream, meta: &Value) -> Result<(), String> {
    let bad = |reason: &str| Err(reason.to_owned());
    if meta["schema"] != "pdfstudio.block"
        || meta["v"].as_u64() != Some(1)
        || meta["mode"] != "text"
    {
        return bad("its schema, version or mode is unsupported");
    }
    let Some(id) = meta["id"].as_str() else {
        return bad("its id is malformed");
    };
    if id.len() != 13
        || !id.starts_with('b')
        || !id.as_bytes()[1..]
            .iter()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
    {
        return bad("its id is malformed");
    }
    let Some(text) = meta["text"].as_str() else {
        return bad("its text is missing");
    };
    let Some(runs) = meta["runs"].as_array() else {
        return bad("its runs are missing");
    };
    let mut count = 0u64;
    let mut names = HashSet::new();
    for run in runs {
        let Some(n) = run["n"].as_u64().filter(|n| *n > 0) else {
            return bad("a formatting run is malformed");
        };
        let Some(font) = run["font"].as_str().filter(|s| name(s)) else {
            return bad("a formatting run is malformed");
        };
        if !matches!(run["tr"].as_u64(), Some(0..=2)) || !fill(&run["fill"]) {
            return bad("a formatting run is malformed");
        }
        count = count.checked_add(n).ok_or("its runs overflow")?;
        names.insert(font);
    }
    if runs.is_empty() || count != text.chars().count() as u64 {
        return bad("its runs do not cover its text");
    }
    let layout = &meta["layout"];
    let Some(tm) = layout["tm"].as_array() else {
        return bad("its layout is malformed");
    };
    if tm.len() != 6
        || tm.iter().any(|n| number(n).is_none())
        || ["lead", "width", "size", "tc", "tw", "tz"]
            .iter()
            .any(|k| number(&layout[k]).is_none())
        || !layout["kern"].is_null() && number(&layout["kern"]).is_none()
    {
        return bad("its layout is malformed");
    }
    if layout["lines"].as_u64().is_none_or(|n| n == 0 || n > 10000)
        || !["left", "center", "right", "justify"].contains(&layout["align"].as_str().unwrap_or(""))
        || ["width", "size", "tz"]
            .iter()
            .any(|k| number(&layout[k]).is_none_or(|n| n <= 0.))
        || !layout["rows"].is_null()
    {
        return bad("its uniform text layout is unsupported");
    }
    let resources = reader
        .dict(
            form.dict
                .get(b"Resources")
                .ok_or("its form has no font resources")?,
        )
        .map_err(|_| "its form resources cannot be read")?;
    let fonts = reader
        .dict(resources.get(b"Font").ok_or("its form has no fonts")?)
        .map_err(|_| "its font resources cannot be read")?;
    for name in names {
        if !matches!(fonts.get(name.as_bytes()), Some(Object::Ref(_))) {
            return bad("it names a font its form does not have");
        }
    }
    let bytes = decode(form, MAX_CONTENT_BYTES)
        .map_err(|_| "its form content exceeds the decoding limit")?;
    if meta["content"]["sha256"].as_str() != Some(crate::verify::digest(&bytes).as_str()) {
        return bad("its content was changed after it was saved");
    }
    Ok(())
}

pub(super) fn summaries(
    document: &Document,
    page: &Page,
    invocations: &[(u32, Matrix, Stream)],
    control: Option<&ExecutionControl>,
) -> Result<Vec<Value>, ErrorBody> {
    let reader = Reader { document, control };
    let mut counts = HashMap::new();
    for (xref, _, _) in invocations {
        *counts.entry(*xref).or_insert(0usize) += 1;
    }
    let mut seen_forms = HashSet::new();
    let mut ids = HashSet::new();
    let mut summaries = Vec::new();
    for (xref, ctm, form) in invocations {
        checkpoint(control)?;
        if !seen_forms.insert(*xref) {
            continue;
        }
        let Some(private) = reader.metadata(form) else {
            continue;
        };
        let mut summary = match reader.read(form, &private) {
            Ok(meta) => {
                let lay = &meta["layout"];
                let tm = lay["tm"].as_array().ok_or_else(unsupported)?;
                let tm = Matrix(std::array::from_fn(|i| number(&tm[i]).unwrap_or(0.)));
                let size = number(&lay["size"]).ok_or_else(unsupported)?;
                let lead = number(&lay["lead"]).ok_or_else(unsupported)?;
                let width = number(&lay["width"]).ok_or_else(unsupported)?;
                let lines = lay["lines"].as_u64().ok_or_else(unsupported)?;
                let rect = tm.then(ctm).bbox([
                    0.,
                    -lead * (lines - 1) as f64 - 0.2 * size,
                    width,
                    0.8 * size,
                ]);
                match super::super::displayed_box(page, document, rect) {
                    Ok(rect) => {
                        json!({"id":meta["id"],"valid":true,"mode":"text","box":rect.map(super::super::rounded),"lines":lines})
                    }
                    Err(_) => {
                        json!({"id":null,"valid":false,"reason":"its layout cannot be represented safely"})
                    }
                }
            }
            Err(reason) => {
                json!({"id":null,"valid":false,"reason":format!("its record cannot be used: {reason}")})
            }
        };
        if summary["valid"] == true {
            let reason = if counts.get(xref).copied().unwrap_or(0) != 1 {
                Some("its form is drawn more than once on this page")
            } else if !ids.insert(summary["id"].as_str().unwrap_or("").to_owned()) {
                Some("another block on this page has the same id")
            } else {
                None
            };
            if let Some(reason) = reason {
                summary["valid"] = Value::Bool(false);
                summary["reason"] = json!(reason);
                summary
                    .as_object_mut()
                    .ok_or_else(unsupported)?
                    .remove("mode");
            }
        }
        summaries.push(summary);
    }
    Ok(summaries)
}
