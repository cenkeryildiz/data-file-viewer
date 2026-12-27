//! Read-only, bounded Form expansion for the public upstream text reader.
//! Resource names are scoped per invocation; PDF objects are never overwritten.
use super::{MAX_CONTENT_BYTES, checkpoint, decode, limit, unsupported};
use dfv_pdf_protocol::{ExecutionControl, errors::ErrorBody};
use pdfcraft_content::{Matrix, Op, Pieces};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
#[path = "overlay_blocks.rs"]
mod blocks;

pub(super) struct Expanded {
    pub document: Document,
    pub blocks: Vec<Value>,
}

const MAX_FORMS: usize = 256;
const MAX_DEPTH: usize = 16;
const MAX_FONTS: usize = 1024;
const MAX_OPS: usize = 100_000;

struct Expansion<'a> {
    document: &'a Document,
    control: Option<&'a ExecutionControl>,
    active: HashSet<u32>,
    forms: usize,
    decoded: usize,
    fonts: Dict,
    output: Vec<Op>,
    invocations: Vec<(u32, Matrix, Stream)>,
}
impl Expansion<'_> {
    fn resolve(&self, object: &Object) -> Result<Object, ErrorBody> {
        let mut value = object.clone();
        let mut seen = HashSet::new();
        for _ in 0..32 {
            checkpoint(self.control)?;
            let Object::Ref(reference) = value else {
                return Ok(value);
            };
            if !seen.insert(reference.num) {
                return Err(unsupported());
            }
            value = (*self
                .document
                .try_get(reference.num)
                .map_err(|_| unsupported())?)
            .clone();
        }
        Err(limit())
    }
    fn dictionary(&self, object: &Object) -> Result<Dict, ErrorBody> {
        self.resolve(object)?
            .as_dict()
            .cloned()
            .ok_or_else(unsupported)
    }
    fn content(&mut self, object: &Object) -> Result<Vec<u8>, ErrorBody> {
        let mut stack = vec![object.clone()];
        let mut pieces = Vec::new();
        let mut seen = HashSet::new();
        while let Some(object) = stack.pop() {
            checkpoint(self.control)?;
            match object {
                Object::Ref(reference) => {
                    if !seen.insert(reference.num) || seen.len() > 128 {
                        return Err(unsupported());
                    }
                    stack.push(
                        (*self
                            .document
                            .try_get(reference.num)
                            .map_err(|_| unsupported())?)
                        .clone(),
                    );
                }
                Object::Array(values) if values.len() <= 64 => {
                    stack.extend(values.into_iter().rev())
                }
                Object::Stream(stream) => {
                    let bytes = decode(&stream, MAX_CONTENT_BYTES.saturating_sub(self.decoded))?;
                    self.decoded = self.decoded.saturating_add(bytes.len());
                    if self.decoded > MAX_CONTENT_BYTES {
                        return Err(limit());
                    }
                    pieces.push(bytes);
                }
                Object::Null => {}
                _ => return Err(unsupported()),
            }
        }
        let joined = Pieces::join(&pieces);
        let parsed = joined.parse();
        if parsed.skipped != 0 || parsed.ops.len() > MAX_OPS {
            return Err(unsupported());
        }
        Ok(joined.data().to_vec())
    }
    fn push(&mut self, op: Op) -> Result<(), ErrorBody> {
        if self.output.len() >= MAX_OPS {
            return Err(limit());
        }
        self.output.push(op);
        Ok(())
    }
    fn visit(
        &mut self,
        bytes: &[u8],
        resources: &Dict,
        depth: usize,
        initial: Matrix,
    ) -> Result<(), ErrorBody> {
        if depth > MAX_DEPTH {
            return Err(limit());
        }
        let parsed = pdfcraft_content::parse(bytes);
        if parsed.skipped != 0 || parsed.ops.len() > MAX_OPS {
            return Err(unsupported());
        }
        let local_fonts = match resources.get(b"Font") {
            Some(v) => self.dictionary(v)?,
            None => Dict::new(),
        };
        let mut aliases = HashMap::new();
        for (name, value) in local_fonts.iter() {
            if self.fonts.len() >= MAX_FONTS {
                return Err(limit());
            }
            let alias = format!("NativeOverlay{}", self.fonts.len());
            self.fonts.set(alias.as_bytes().to_vec(), value.clone());
            aliases.insert(name.to_vec(), alias);
        }
        let mut matrix = initial;
        let mut saved = Vec::new();
        for mut op in parsed.ops {
            checkpoint(self.control)?;
            if op.is("q") {
                if saved.len() >= 64 {
                    return Err(limit());
                }
                saved.push(matrix);
            }
            if op.is("Q") {
                matrix = saved.pop().ok_or_else(unsupported)?;
            }
            if op.is("cm") {
                let change = Matrix::from_operands(&op.operands).ok_or_else(unsupported)?;
                if change.0.iter().any(|v| !v.is_finite()) {
                    return Err(unsupported());
                }
                matrix = change.then(&matrix);
            }
            if op.is("Tf") {
                let name = op.name(0).ok_or_else(unsupported)?;
                let alias = aliases.get(name).ok_or_else(unsupported)?;
                if op.operands.len() != 2 || op.num(1).is_none() {
                    return Err(unsupported());
                }
                op.operands[0] = Object::name(alias);
            }
            // Names in these belong to this level's resources, which the flat copy does not have;
            // none of them changes which text is drawn or where.
            if matches!(
                op.op.as_slice(),
                b"gs" | b"BMC" | b"BDC" | b"EMC" | b"MP" | b"DP"
            ) {
                if !crate::text_edit::plain_state(self.document, resources, &op) {
                    return Err(unsupported());
                }
                continue;
            }
            if !op.is("Do") {
                self.push(op)?;
                continue;
            }
            self.forms += 1;
            if self.forms > MAX_FORMS {
                return Err(limit());
            }
            let name = op.name(0).ok_or_else(unsupported)?;
            let xobjects = self.dictionary(resources.get(b"XObject").ok_or_else(unsupported)?)?;
            let object = xobjects.get(name).ok_or_else(unsupported)?;
            let Object::Ref(reference) = object else {
                return Err(unsupported());
            };
            if !self.active.insert(reference.num) {
                return Err(unsupported());
            }
            let Object::Stream(form) = self.resolve(object)? else {
                return Err(unsupported());
            };
            // A picture holds no text. A transparency group alters paint and clipping beyond this
            // style-only adapter, so its text is never turned into an ordinary block: it is left out.
            let group = form
                .dict
                .get(b"Group")
                .is_some_and(|v| !matches!(v, Object::Null));
            match form.dict.name(b"Subtype") {
                Some(b"Form") if !group => {}
                Some(b"Form" | b"Image") => {
                    self.active.remove(&reference.num);
                    continue;
                }
                _ => return Err(unsupported()),
            }
            let child_resources = match form.dict.get(b"Resources") {
                Some(v) => self.dictionary(v)?,
                None => resources.clone(),
            };
            let body = self.content(&Object::Stream(form.clone()))?;
            self.push(Op::new("q", vec![]))?;
            let mut child_matrix = matrix;
            if let Some(form_matrix) = form.dict.get(b"Matrix") {
                let Object::Array(numbers) = self.resolve(form_matrix)? else {
                    return Err(unsupported());
                };
                if numbers.len() != 6
                    || numbers
                        .iter()
                        .any(|n| n.as_f64().is_none_or(|v| !v.is_finite()))
                {
                    return Err(unsupported());
                }
                child_matrix = Matrix::from_operands(&numbers)
                    .ok_or_else(unsupported)?
                    .then(&matrix);
                self.push(Op::new("cm", numbers))?;
            }
            self.invocations.push((reference.num, child_matrix, form));
            self.visit(&body, &child_resources, depth + 1, child_matrix)?;
            self.push(Op::new("Q", vec![]))?;
            self.active.remove(&reference.num);
        }
        if !saved.is_empty() {
            return Err(unsupported());
        }
        Ok(())
    }
}

pub(super) fn expand(
    document: &Document,
    page: usize,
    control: Option<&ExecutionControl>,
) -> Result<Option<Expanded>, ErrorBody> {
    let pages = pdfcraft_model::pages(document);
    let Some(selected) = pages.get(page) else {
        return Ok(None);
    };
    let mut expansion = Expansion {
        document,
        control,
        active: HashSet::new(),
        forms: 0,
        decoded: 0,
        fonts: Dict::new(),
        output: Vec::new(),
        invocations: Vec::new(),
    };
    let bytes = expansion.content(selected.dict.get(b"Contents").unwrap_or(&Object::Null))?;
    if !pdfcraft_content::parse(&bytes)
        .ops
        .iter()
        .any(|op| op.is("Do"))
    {
        return Ok(None);
    }
    let resources = match selected.dict.get(b"Resources") {
        Some(v) => expansion.dictionary(v)?,
        None => Dict::new(),
    };
    expansion.visit(&bytes, &resources, 0, Matrix::IDENTITY)?;
    let blocks = blocks::summaries(document, selected, &expansion.invocations, control)?;
    let output = pdfcraft_content::serialize_ops(&expansion.output);
    if output.len() > MAX_CONTENT_BYTES {
        return Err(limit());
    }
    let mut fonts_resources = Dict::new();
    fonts_resources.set(b"Font".to_vec(), Object::Dict(expansion.fonts));
    let mut temporary = document.clone();
    let contents = temporary.add(Object::Stream(Stream::from_raw(Dict::new(), output)));
    temporary
        .update_dict(selected.obj, |dict| {
            dict.set(b"Contents".to_vec(), Object::Ref(contents));
            dict.set(b"Resources".to_vec(), Object::Dict(fonts_resources));
        })
        .map_err(|_| unsupported())?;
    Ok(Some(Expanded {
        document: temporary,
        blocks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::ObjRef;

    fn font(document: &mut Document, name: &str) -> ObjRef {
        let mut dictionary = Dict::new();
        dictionary.set(b"Type".to_vec(), Object::name("Font"));
        dictionary.set(b"Subtype".to_vec(), Object::name("Type1"));
        dictionary.set(b"BaseFont".to_vec(), Object::name(name));
        document.add(Object::Dict(dictionary))
    }
    fn resources(font: ObjRef) -> Dict {
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::Ref(font));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        resources
    }
    fn fixture(body: &[u8]) -> (Document, ObjRef) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300.0, 300.0).unwrap();
        let helvetica = font(&mut document, "Helvetica");
        let bold = font(&mut document, "Times-Bold");
        let mut dictionary = Dict::new();
        dictionary.set(b"Type".to_vec(), Object::name("XObject"));
        dictionary.set(b"Subtype".to_vec(), Object::name("Form"));
        dictionary.set(
            b"BBox".to_vec(),
            Object::Array(vec![
                Object::Int(0),
                Object::Int(0),
                Object::Int(300),
                Object::Int(300),
            ]),
        );
        dictionary.set(b"Resources".to_vec(), Object::Dict(resources(bold)));
        let form = document.add(Object::Stream(Stream::from_raw(dictionary, body.to_vec())));
        let mut resource = resources(helvetica);
        let mut forms = Dict::new();
        forms.set(b"F".to_vec(), Object::Ref(form));
        resource.set(b"XObject".to_vec(), Object::Dict(forms));
        let content = document.add(Object::Stream(Stream::from_raw(
            Dict::new(),
            b"BT /F1 12 Tf 1 0 0 1 20 250 Tm (Outer) Tj ET /F Do".to_vec(),
        )));
        document
            .update_dict(page, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resource));
                d.set(b"Contents".to_vec(), Object::Ref(content));
            })
            .unwrap();
        (document, form)
    }
    #[test]
    fn form_fonts_have_invocation_local_names_and_original_objects_stay_unchanged() {
        let (document, form) = fixture(b"BT /F1 14 Tf 1 0 0 1 20 200 Tm (Inner) Tj ET");
        let before = document.get(form);
        let expanded = expand(&document, 0, None).unwrap().unwrap().document;
        let lines = pdfcraft_edit::text::text_lines(&expanded, 0).unwrap();
        assert_eq!(
            lines
                .iter()
                .map(|l| (l.text.as_str(), l.base_font.as_str()))
                .collect::<Vec<_>>(),
            vec![("Outer", "Helvetica"), ("Inner", "Times-Bold")]
        );
        assert_eq!(document.get(form), before);
        assert!(
            pdfcraft_edit::text::text_lines(&document, 0)
                .unwrap()
                .iter()
                .all(|l| l.text != "Inner")
        );
    }
    #[test]
    fn nested_form_matrices_compose_and_reused_forms_keep_both_invocations() {
        let (mut document, form) = fixture(b"BT /F1 14 Tf 1 0 0 1 20 200 Tm (Inner) Tj ET");
        let Object::Stream(stream) = document.get(form).as_ref().clone() else {
            panic!("fixture form")
        };
        let mut dictionary = stream.dict;
        dictionary.set(
            b"Matrix".to_vec(),
            Object::Array(vec![
                Object::Int(1),
                Object::Int(0),
                Object::Int(0),
                Object::Int(1),
                Object::Int(30),
                Object::Int(10),
            ]),
        );
        document.set(
            form,
            Object::Stream(Stream::from_raw(
                dictionary,
                b"BT /F1 14 Tf 1 0 0 1 20 200 Tm (Inner) Tj ET".to_vec(),
            )),
        );
        let page = pdfcraft_model::pages(&document)[0].obj;
        let content = document.add(Object::Stream(Stream::from_raw(
            Dict::new(),
            b"/F Do q 1 0 0 1 0 -40 cm /F Do Q".to_vec(),
        )));
        document
            .update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Ref(content)))
            .unwrap();
        let expanded = expand(&document, 0, None).unwrap().unwrap().document;
        let lines = pdfcraft_edit::text::text_lines(&expanded, 0).unwrap();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].baseline(), [50.0, 210.0]);
        assert_eq!(lines[1].baseline(), [50.0, 170.0]);
    }
    #[test]
    fn cyclic_forms_and_expansion_bombs_refuse_and_cancellation_settles() {
        let (mut document, form) = fixture(b"/Self Do");
        let Object::Stream(stream) = document.get(form).as_ref().clone() else {
            panic!("fixture form")
        };
        let mut dictionary = stream.dict;
        let mut res = Dict::new();
        let mut xobjects = Dict::new();
        xobjects.set(b"Self".to_vec(), Object::Ref(form));
        res.set(b"XObject".to_vec(), Object::Dict(xobjects));
        dictionary.set(b"Resources".to_vec(), Object::Dict(res));
        document.set(
            form,
            Object::Stream(Stream::from_raw(dictionary, b"/Self Do".to_vec())),
        );
        assert_eq!(
            expand(&document, 0, None).err().unwrap().reason,
            "overlay_source_unsupported"
        );
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            expand(&document, 0, Some(&control)).err().unwrap().code,
            "CANCELLED"
        );
        let (mut document, _) = fixture(b"BT /F1 12 Tf (A) Tj ET");
        let page = pdfcraft_model::pages(&document)[0].obj;
        let content = document.add(Object::Stream(Stream::from_raw(
            Dict::new(),
            b"/F Do ".repeat(MAX_FORMS + 1),
        )));
        document
            .update_dict(page, |d| d.set(b"Contents".to_vec(), Object::Ref(content)))
            .unwrap();
        assert_eq!(
            expand(&document, 0, None).err().unwrap().reason,
            "overlay_limit"
        );
    }
}
