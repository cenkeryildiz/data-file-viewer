//! Privacy changes always publish a full reachable-object rewrite, never an incremental overlay.
use crate::transaction::{Mutation, Staged};
use crate::verify::AllowedChanges;
use dfv_pdf_protocol::{ExecutionControl, errors::{ErrorBody, INVALID_ARGUMENT, REFUSED}};
use pdfcraft_content::{Matrix, Op, contains, overlaps};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString, Stream};
use pdfcraft_annot::{Meta, NewAnnotation, Shape, Style, OverlayLook};
use pdfcraft_redact::sanitize::{Hidden, remove_hidden};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};

pub const KINDS:[&str;3]=["privacy.metadata","privacy.remove_hidden","privacy.redact"];
fn bad(message:&str)->ErrorBody {ErrorBody::new(INVALID_ARGUMENT,message)}
fn refused()->ErrorBody {ErrorBody::new(REFUSED,"This privacy operation could not be completed safely. Nothing was saved.").reason("privacy_unsupported")}
fn unsupported_graphics() -> ErrorBody {
    ErrorBody::new(REFUSED, "This redaction may leave recoverable vector artwork. Nothing was saved.")
        .reason("redaction_graphics_unsupported")
}

fn strokes(op: &Op) -> bool {
    matches!(op.op.as_slice(), b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*")
}
fn is_path_op(op: &Op) -> bool {
    matches!(op.op.as_slice(), b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re")
}

/// A stroking path: its first and painting operators, and the page-space box its ink can reach.
struct Stroke { first: usize, paint: usize, extent: [f64; 4], plain: bool }

/// Painted extent of every stroke in `ops`: the path's control box grown by half the line width through the CTM,
/// by the miter limit where the path has joins and by the square cap's corner, so a 2-point rule counts as 2 points thick.
fn stroke_extents(ops: &[Op]) -> Result<Vec<Stroke>, ErrorBody> {
    // (ctm, line width, miter limit, cap style, join style, no ExtGState seen)
    let mut state = (Matrix::IDENTITY, 1.0_f64, 10.0_f64, 0_i64, 0_i64, true);
    let mut stack = Vec::new();
    // The open path: first operator, control box, segments (more than one means joins).
    let mut path: Option<(usize, [f64; 4], usize)> = None;
    let mut found = Vec::new();
    for (at, op) in ops.iter().enumerate() {
        let points = match op.op.as_slice() {
            b"m" | b"l" | b"c" | b"v" | b"y" => {
                let expected = match op.op.as_slice() { b"c" => 6, b"v" | b"y" => 4, _ => 2 };
                if op.operands.len() != expected { return Err(unsupported_graphics()); }
                op.operands.chunks_exact(2).map(|p| {
                    Ok((p[0].as_f64().ok_or_else(unsupported_graphics)?, p[1].as_f64().ok_or_else(unsupported_graphics)?))
                }).collect::<Result<Vec<_>, ErrorBody>>()?
            }
            b"re" => {
                let [x, y, w, h] = op.nums::<4>().ok_or_else(unsupported_graphics)?;
                vec![(x,y), (x+w,y), (x,y+h), (x+w,y+h)]
            }
            _ => Vec::new(),
        };
        for (x, y) in points {
            let (x, y) = state.0.apply(x, y);
            if !x.is_finite() || !y.is_finite() { return Err(unsupported_graphics()); }
            let (_, b, _) = path.get_or_insert((at, [x, y, x, y], 0));
            *b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
        }
        if let Some((_, _, segments)) = path.as_mut() {
            *segments += match op.op.as_slice() { b"l" | b"c" | b"v" | b"y" | b"h" => 1, b"re" => 4, _ => 0 };
        }
        match op.op.as_slice() {
            b"q" | b"Q" | b"cm" if path.is_some() => return Err(unsupported_graphics()),
            b"q" if stack.len() < 128 => stack.push(state),
            b"q" => return Err(unsupported_graphics()),
            b"Q" => state = stack.pop().ok_or_else(unsupported_graphics)?,
            b"cm" => state.0 = Matrix(op.nums::<6>().ok_or_else(unsupported_graphics)?).then(&state.0),
            b"gs" => state.5 = false,
            b"w" => state.1 = op.num(0).ok_or_else(unsupported_graphics)?,
            b"M" => state.2 = op.num(0).ok_or_else(unsupported_graphics)?,
            b"J" => state.3 = op.num(0).ok_or_else(unsupported_graphics)? as i64,
            b"j" => state.4 = op.num(0).ok_or_else(unsupported_graphics)? as i64,
            b"n" | b"f" | b"F" | b"f*" => path = None,
            _ if strokes(op) => {
                let (first, [x0, y0, x1, y1], segments) = path.take().ok_or_else(unsupported_graphics)?;
                let [a, b, c, d, _, _] = state.0.0;
                if !state.1.is_finite() || state.1 < 0.0 || !state.2.is_finite() { return Err(unsupported_graphics()); }
                let reach = (if segments > 1 && state.4 == 0 { state.2.max(1.0) } else { 1.0 })
                    .max(if state.3 == 2 { std::f64::consts::SQRT_2 } else { 1.0 });
                // Half the width through the matrix, per axis; a hairline still paints a device pixel.
                let (px, py) = ((state.1 / 2.0 * a.hypot(c) * reach).max(0.5), (state.1 / 2.0 * b.hypot(d) * reach).max(0.5));
                if !px.is_finite() || !py.is_finite() { return Err(unsupported_graphics()); }
                found.push(Stroke { first, paint: at, extent: [x0 - px, y0 - py, x1 + px, y1 + py], plain: state.5 });
            }
            _ => {}
        }
    }
    Ok(found)
}

/// Refuse when any stroke left on the page can still paint under a region.
fn verify_strokes(ops: &[Op], regions: &[[f64; 4]]) -> Result<(), ErrorBody> {
    if !ops.iter().any(strokes) {
        return Ok(());
    }
    // The 0.01 margin keeps ink that only grazes a region's edge from counting as outside it.
    if stroke_extents(ops)?.iter().any(|s| !s.plain || regions.iter().any(|r| overlaps(*r, s.extent, -0.01))) {
        return Err(unsupported_graphics());
    }
    Ok(())
}

/// Remove the strokes whose whole painted extent lies under a region. The pinned redactor decides by the path's
/// centre-line box, which has no area for a horizontal or vertical rule, so it never sees such a rule at all.
/// Anything it cannot remove whole stays in the stream for `verify_strokes` to refuse.
fn drop_covered_strokes(doc: &mut Document, page: &pdfcraft_model::Page, regions: &[[f64; 4]]) -> Result<(), ErrorBody> {
    let pieces = crate::text_edit::pieces(doc, page, None)?;
    let parsed = pieces.parse();
    if parsed.skipped != 0 || !parsed.ops.iter().any(strokes) {
        return Ok(());
    }
    let Ok(found) = stroke_extents(&parsed.ops) else { return Ok(()) };
    let edits: Vec<_> = found.iter()
        .filter(|s| s.plain && parsed.ops[s.first..s.paint].iter().all(is_path_op) && regions.iter().any(|r| contains(*r, s.extent, 0.0)))
        .map(|s| (parsed.ops[s.first].span.start..parsed.ops[s.paint].span.end, b" ".to_vec()))
        .collect();
    if edits.is_empty() {
        return Ok(());
    }
    let contents = pieces.splice(edits).into_iter()
        .map(|bytes| Object::Ref(doc.add(Object::Stream(Stream::flate(Dict::new(), &bytes)))))
        .collect::<Vec<_>>();
    doc.update_dict(page.obj, |d| { d.set(b"Contents".to_vec(), Object::Array(contents)); }).map_err(|_| refused())
}

/// The redactor clears covered samples to zero. That equals the redaction fill (black) only where zero is black.
fn zero_is_black(doc: &Document, image: &Stream) -> bool {
    if matches!(image.dict.get(b"ImageMask"), Some(Object::Bool(true))) { return false; }
    if let Some(decode) = image.dict.get(b"Decode") {
        let decode = doc.resolve(decode);
        if !decode.as_array().is_some_and(|a| a.iter().enumerate().all(|(i, v)| doc.resolve(v).as_f64() == Some((i % 2) as f64))) { return false; }
    }
    let Some(space) = image.dict.get(b"ColorSpace").map(|c| doc.resolve(c)) else { return false };
    let name = match space.as_ref() {
        Object::Name(n) => n.as_slice(),
        Object::Array(a) => match a.first().and_then(Object::as_name) { Some(n) => n, None => return false },
        _ => return false,
    };
    match name {
        b"DeviceGray" | b"G" | b"CalGray" | b"DeviceRGB" | b"RGB" | b"CalRGB" => true,
        b"ICCBased" => space.as_array().and_then(|a| a.get(1)).map(|p| doc.resolve(p))
            .is_some_and(|p| matches!(p.as_ref(), Object::Stream(icc) if matches!(icc.dict.int(b"N"), Some(1 | 3)))),
        _ => false,
    }
}

/// Every image the redactor cleared in place must now hold the redaction fill under the mark; others are refused.
fn verify_cleared_images(doc: &Document, before: &std::collections::BTreeSet<u32>) -> Result<(), ErrorBody> {
    for num in doc.object_numbers().into_iter().filter(|n| !before.contains(n)) {
        let object = doc.get(ObjRef::new(num, doc.generation(num)));
        if let Object::Stream(image) = object.as_ref()
            && image.dict.name(b"Subtype") == Some(b"Image")
            && !zero_is_black(doc, image)
        {
            return Err(ErrorBody::new(REFUSED, "This redaction would clear part of an image to a colour other than the redaction fill. Nothing was saved.")
                .reason("redaction_image_unsupported"));
        }
    }
    Ok(())
}

fn verify_page_artwork(doc: &Document, page: &pdfcraft_model::Page, regions: &[[f64; 4]]) -> Result<(), ErrorBody> {
    let parsed = crate::text_edit::pieces(doc, page, None)?.parse();
    if parsed.skipped != 0 || parsed.ops.iter().any(|op| op.is("sh")) {
        return Err(unsupported_graphics());
    }
    verify_strokes(&parsed.ops, regions)?;
    let mut pending = page.dict.get(b"Resources").cloned().into_iter().collect::<Vec<_>>();
    let mut seen = std::collections::BTreeSet::new();
    let mut decoded_left = 16 * 1024 * 1024;
    while let Some(resources) = pending.pop() {
        let resources = doc.resolve(&resources);
        let resources = resources.as_dict().ok_or_else(unsupported_graphics)?;
        // A shading or pattern can contain graphics beyond the page's ordinary path operators.
        if resources.get(b"Pattern").is_some() || resources.get(b"Shading").is_some() {
            return Err(unsupported_graphics());
        }
        let Some(objects) = resources.get(b"XObject") else { continue; };
        let objects = doc.resolve(objects);
        for (_, child) in objects.as_dict().ok_or_else(unsupported_graphics)?.iter() {
            let object = doc.resolve(child);
            let Object::Stream(stream) = object.as_ref() else { return Err(unsupported_graphics()); };
            if stream.dict.name(b"Subtype") == Some(b"Image") { continue; }
            if stream.dict.name(b"Subtype") != Some(b"Form") { return Err(unsupported_graphics()); }
            let reference = child.as_ref().ok_or_else(unsupported_graphics)?;
            if !seen.insert(reference) { continue; }
            if seen.len() > 256 { return Err(unsupported_graphics()); }
            let bytes = stream.decoded_within(decoded_left).map_err(|_| unsupported_graphics())?;
            decoded_left -= bytes.len();
            let parsed = pdfcraft_content::parse(&bytes);
            // Until form transforms are checked here, decline stroked artwork inside forms.
            if parsed.skipped != 0 || parsed.ops.iter().any(|op| strokes(op) || op.is("sh")) {
                return Err(unsupported_graphics());
            }
            pending.extend(stream.dict.get(b"Resources").cloned());
        }
    }
    Ok(())
}

pub struct PrivacyMutation {kind:String,categories:Vec<Hidden>,metadata:Option<Dict>,regions:Vec<(usize,[f64;4])>}
/// remove_hidden clears the catalog and pages only; the same entries on images, forms, tags and other objects stay in the rewrite.
fn drop_everywhere(doc:&mut Document,categories:&[Hidden]) -> Result<(), ErrorBody> {
    let (metadata, private, files) = (categories.contains(&Hidden::Metadata), categories.contains(&Hidden::PrivateData), categories.contains(&Hidden::Attachments));
    if !(metadata || private || files) { return Ok(()); }
    for num in doc.object_numbers() {
        let r=ObjRef::new(num,doc.generation(num));
        let object=doc.get(r);
        let Some(d)=object.as_dict() else {continue};
        let xmp=metadata && d.get(b"Metadata").map(|m|doc.resolve(m)).is_some_and(|m|matches!(m.as_ref(),Object::Stream(s) if s.dict.name(b"Subtype")==Some(b"XML")));
        let mut keys=Vec::new();
        if xmp {keys.push(b"Metadata".as_slice());}
        if private && d.contains(b"PieceInfo") {keys.push(b"PieceInfo");}
        if files && d.contains(b"AF") {keys.push(b"AF");}
        if !keys.is_empty() {
            doc.update_dict(r, |d| for key in keys { d.remove(key); }).map_err(|_| refused())?;
        }
    }
    Ok(())
}
/// The paragraph editors' own records on every page: one holds a paragraph's full wording, the other digests of it.
fn drop_records(doc:&mut Document) -> Result<(), ErrorBody> {
    for page in pdfcraft_model::pages(doc) {
        if [crate::flow::MEMORY, crate::reflow::KEY].iter().any(|key| page.dict.contains(key)) {
            doc.update_dict(page.obj, |d| for key in [crate::flow::MEMORY, crate::reflow::KEY] { d.remove(key); }).map_err(|_| refused())?;
        }
    }
    Ok(())
}
/// What a redacted page or a form redrawn for it says about its earlier content. A formula keeps its source there,
/// and drawing programs a whole copy of the page.
fn drop_copies(doc:&mut Document,holder:ObjRef,doomed:&mut HashSet<ObjRef>) -> Result<(), ErrorBody> {
    doc.update_dict(holder, |d| {
        for key in [b"PieceInfo".as_slice(), b"Metadata", b"Thumb", b"LastModified"] { d.remove(key); }
        match d.remove(b"AF") {
            Some(Object::Ref(r)) => _ = doomed.insert(r),
            Some(Object::Array(a)) => doomed.extend(a.iter().filter_map(Object::as_ref)),
            _ => {}
        }
    }).map_err(|_| refused())
}
/// A deleted field leaves the calculation order too, which would keep it and its value.
fn drop_calculations(doc:&mut Document,gone:&HashSet<ObjRef>) -> Result<(), ErrorBody> {
    let Some(root)=doc.root() else {return Ok(())};
    let Some(held)=doc.dict(&Object::Ref(root)).and_then(|c|c.get(b"AcroForm").cloned()) else {return Ok(())};
    let Some(mut form)=doc.dict(&held) else {return Ok(())};
    let Some(mut order)=form.get(b"CO").and_then(|o|doc.resolve(o).as_array().cloned()) else {return Ok(())};
    let count=order.len();
    order.retain(|o|!o.as_ref().is_some_and(|r|gone.contains(&r)));
    if order.len()==count {return Ok(());}
    form.set(b"CO".to_vec(),Object::Array(order));
    match held {
        Object::Ref(r) => doc.set(r,Object::Dict(form)),
        _ => doc.update_dict(root,|c|c.set(b"AcroForm".to_vec(),Object::Dict(form))).map_err(|_|refused())?,
    }
    Ok(())
}
/// A full rewrite keeps whatever the trailer reaches: nothing that was removed may be, whatever still names it.
fn verify_unreachable(doc:&Document,doomed:&HashSet<ObjRef>,files:bool) -> Result<(), ErrorBody> {
    if doomed.is_empty() && !files {return Ok(());}
    let linked=|| ErrorBody::new(REFUSED,"Something that was to be removed is still used elsewhere in this document and would stay in the file. Nothing was saved.").reason("privacy_still_linked");
    let mut pending:Vec<Object>=doc.trailer().iter().map(|(_,v)|v.clone()).collect();
    let mut seen=HashSet::new();
    let mut left=4_000_000_usize;
    while let Some(object)=pending.pop() {
        left=left.checked_sub(1).ok_or_else(refused)?;
        let dict=match &object {
            Object::Ref(r) => {
                if doomed.contains(r) {return Err(linked());}
                if seen.insert(*r) {
                    // Only a stream's dictionary can name other objects; its data is not copied.
                    pending.push(match doc.get(*r).as_ref() {
                        Object::Stream(s) => Object::Dict(s.dict.clone()),
                        other => other.clone(),
                    });
                }
                continue;
            }
            Object::Array(a) => {pending.extend(a.iter().cloned());continue;}
            Object::Dict(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        if files && (dict.contains(b"EF") || dict.name(b"Type")==Some(b"EmbeddedFile")) {return Err(linked());}
        pending.extend(dict.iter().map(|(_,v)|v.clone()));
    }
    Ok(())
}
impl PrivacyMutation {
    pub fn parse(doc:&Document,command:&Map<String,Value>)->Result<Self,ErrorBody> {
        let kind=command.get("kind").and_then(Value::as_str).unwrap_or("").to_owned();let mut categories=Vec::new();let mut metadata=None;let mut regions=Vec::new();
        if kind=="privacy.metadata" {
            categories.push(Hidden::Metadata);
            let raw=command.get("fields").and_then(Value::as_object).ok_or_else(||bad("Supply document information fields."))?;let mut info=Dict::new();
            for (key,value) in raw {
                if !["Title","Author","Subject","Keywords","Creator","Producer"].contains(&key.as_str()){return Err(bad("Unsupported metadata field."));}
                let value=value.as_str().filter(|s|s.len()<=8192).ok_or_else(||bad("Metadata values must be text within 8192 bytes."))?;
                if !value.is_empty(){info.set(key.as_bytes().to_vec(),Object::String(PdfString::text(value)));}
            }
            metadata=Some(info);
        } else if kind=="privacy.remove_hidden" {
            let raw=command.get("categories").and_then(Value::as_array).filter(|a|!a.is_empty() && a.len()<=9).ok_or_else(||bad("Choose information categories to remove."))?;
            for value in raw {let category=value.as_str().and_then(Hidden::from_id).ok_or_else(||bad("Unknown hidden information category."))?;if !categories.contains(&category){categories.push(category);}}
        } else if kind=="privacy.redact" {
            let pages=pdfcraft_model::pages(doc);
            let raw=command.get("regions").and_then(Value::as_array).filter(|a|!a.is_empty() && a.len()<=400).ok_or_else(||bad("Choose between 1 and 400 redaction rectangles."))?;
            for value in raw {
                let page=value.get("page").and_then(Value::as_u64).and_then(|n|usize::try_from(n).ok()).filter(|p|*p<pages.len()).ok_or_else(||bad("A redaction page does not exist."))?;
                regions.push((page,crate::drawing::rect(doc,&pages[page],value.get("rect").unwrap_or(&Value::Null))?));
            }
        } else {return Err(bad("Unsupported privacy operation."));}
        Ok(Self{kind,categories,metadata,regions})
    }
    fn write(&self,doc:&mut Document)->Result<Value,ErrorBody> {
        // Layout records can fingerprint earlier wording; never carry them through redaction or metadata removal.
        if self.kind=="privacy.redact" || self.categories.iter().any(|c| matches!(c, Hidden::Metadata | Hidden::PrivateData | Hidden::HiddenText)) {
            drop_records(doc)?;
        }
        let before=doc.clone();
        if self.kind=="privacy.redact" {
            // Do not silently apply unrelated redaction marks already present in the input.
            if !pdfcraft_redact::marks(doc).is_empty(){return Err(ErrorBody::new(REFUSED,"Existing redaction marks must be handled separately before applying these regions.").reason("existing_redaction_marks"));}
            for (i,(page,r)) in self.regions.iter().enumerate() {
                let shape=Shape::Redact{quads:vec![[r[0],r[3],r[2],r[3],r[0],r[1],r[2],r[1]]],overlay:String::new(),look:OverlayLook::default()};
                let style=Style::default_for(&shape);
                pdfcraft_annot::add_annotation(doc,&NewAnnotation{page:*page,shape,style,contents:String::new(),author:String::new()},&Meta{date:None,id:format!("dfv-redaction-{i}")}).map_err(|_|refused())?;
            }
            let affected_fields: std::collections::BTreeSet<_> = pdfcraft_forms::fields(doc)
                .into_iter()
                .filter(|field| field.widgets.iter().any(|widget| {
                    self.regions.iter().any(|(page, rect)| {
                        widget.page == Some(*page) && pdfcraft_content::overlaps(*rect, widget.rect, 0.0)
                    })
                }))
                .map(|field| field.obj)
                .collect();
            // Whole strokes under a region go first: the redactor only removes paths whose centre-line box has area.
            for page in self.regions.iter().map(|r|r.0).collect::<std::collections::BTreeSet<_>>() {
                let regions: Vec<_> = self.regions.iter().filter(|(index, _)| *index == page).map(|(_, rect)| *rect).collect();
                drop_covered_strokes(doc, pdfcraft_model::pages(doc).get(page).ok_or_else(refused)?, &regions)?;
            }
            let existing: std::collections::BTreeSet<u32> = doc.object_numbers().into_iter().collect();
            let report=pdfcraft_redact::apply(doc,None).map_err(|_|refused())?;
            if report.images_cleared != 0 { verify_cleared_images(doc, &existing)?; }
            // A clipping path masks vector commands but leaves the original commands recoverable.
            if report.paths_clipped != 0 { return Err(unsupported_graphics()); }
            // The library deletes fields by name; check identity even when a surviving field still has other widgets.
            if !affected_fields.is_empty() && pdfcraft_forms::fields(doc).iter().any(|field| affected_fields.contains(&field.obj)) {
                return Err(refused());
            }
            let redacted: BTreeSet<usize> = self.regions.iter().map(|r| r.0).collect();
            let mut doomed = crate::below::tagging::detach(&before, doc, &redacted)?;
            doomed.extend(affected_fields.iter().copied());
            drop_calculations(doc, &doomed)?;
            // The library writes a redacted form as a new object, with everything its dictionary held.
            for num in doc.object_numbers().into_iter().filter(|n| !existing.contains(n)) {
                let form = ObjRef::new(num, doc.generation(num));
                if matches!(doc.get(form).as_ref(), Object::Stream(s) if s.dict.name(b"Subtype") == Some(b"Form")) {
                    drop_copies(doc, form, &mut doomed)?;
                }
            }
            let pages=pdfcraft_model::pages(doc);
            for page in self.regions.iter().map(|r|r.0).collect::<std::collections::BTreeSet<_>>() {
                let regions: Vec<_> = self.regions.iter().filter(|(index, _)| *index == page).map(|(_, rect)| *rect).collect();
                let page = pages.get(page).ok_or_else(refused)?;
                verify_page_artwork(doc, page, &regions)?;
                drop_copies(doc, page.obj, &mut doomed)?;
            }
            verify_unreachable(doc, &doomed, false)?;
            Ok(json!({"regions":report.marks,"pages":report.pages,"glyphs":report.glyphs,"images_removed":report.images_removed,"images_cleared":report.images_cleared,"paths_removed":report.paths_removed,"paths_clipped":report.paths_clipped,"forms_rewritten":report.forms_rewritten,"forms_removed":report.forms_removed,"annotations":report.annotations}))
        } else {
            let removed=match remove_hidden(doc,&self.categories){Ok(v)=>v,Err(pdfcraft_redact::RedactError::NothingToApply)=>Vec::new(),Err(_)=>return Err(refused())};
            drop_everywhere(doc,&self.categories)?;
            let doomed=crate::below::tagging::detach(&before,doc,&BTreeSet::new())?;
            verify_unreachable(doc,&doomed,self.categories.contains(&Hidden::Attachments))?;
            if let Some(info)=&self.metadata
                && info.iter().next().is_some(){let object=doc.add(Object::Dict(info.clone()));doc.trailer_mut().set(b"Info".to_vec(),Object::Ref(object));}
            doc.require_full_save();
            Ok(json!({"removed":removed.iter().map(|(kind,count)|json!({"category":kind.id(),"label":kind.label(),"count":count})).collect::<Vec<_>>()}))
        }
    }
}
impl Mutation for PrivacyMutation {
    fn label(&self)->&str {&self.kind}
    fn apply(&self,doc:&mut Document,control:Option<&ExecutionControl>)->Result<Option<Staged>,ErrorBody> {
        if let Some(c)=control {c.check()?;}
        // Reuse the bounded graph walker to reject signatures before any full rewrite.
        crate::compact::equivalent(doc,doc,control)?;
        let objects=doc.object_numbers().into_iter().collect();let pages=(0..pdfcraft_model::pages(doc).len()).collect();
        let report=self.write(doc)?;
        if let Some(c)=control {c.check()?;}
        // The full rewrite renumbers objects, so Root moves for any file whose catalog is not object 1 (pdfTeX); check() proves the graph equivalent.
        Ok(Some(Staged{allowed:AllowedChanges{objects,new_objects:true,free_objects:true,full_rewrite:true,pages,moves_text:true,layout:true,trailer_keys:[b"Root".to_vec(),b"Info".to_vec()].into(),..Default::default()},fields:Map::from_iter([("reason".into(),json!("Privacy changes saved to a fully rewritten working copy. Export a new copy to keep it.")),("privacy_report".into(),report)])}))
    }
    fn check(&self,before:&Document,after:&Document)->Result<(),ErrorBody> {
        let mut expected=before.clone();self.write(&mut expected)?;
        crate::compact::equivalent(&expected,after,None)?;
        if after.trailer().get(b"Prev").is_some(){return Err(refused());}
        if self.categories.contains(&Hidden::Metadata) && self.metadata.as_ref().is_none_or(|d|d.iter().next().is_none()) && after.trailer().get(b"Info").is_some(){return Err(refused());}
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "Zebrafish";

    /// A tagged page: a paragraph whose parent repeats its words, a note the tags name, an editor record and a
    /// drawing program's private data.
    fn fixture() -> Document {
        let widths = "500 ".repeat(256);
        let content = format!("/Span <</MCID 0>> BDC BT /F1 10 Tf 20 170 Td ({SECRET}) Tj ET EMC\n/P <</MCID 1>> BDC BT /F1 10 Tf 20 40 Td (stays) Tj ET EMC");
        let objects = vec![
            "<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /StructParents 0 /Annots [10 0 R] /PDFStudioNativeParagraphs ({SECRET}) /PieceInfo << /Other << /Private ({SECRET}) >> >> /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding /FirstChar 0 /LastChar 255 /Widths [{widths}] >> >> >> >>"),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
            "<< /Type /StructTreeRoot /K [6 0 R 8 0 R 9 0 R] /ParentTree << /Nums [0 [7 0 R 8 0 R] 1 9 0 R] >> /ParentTreeNextKey 2 >>".into(),
            format!("<< /Type /StructElem /S /P /P 5 0 R /K [7 0 R] /ActualText ({SECRET}) /T ({SECRET}) >>"),
            "<< /Type /StructElem /S /Span /P 6 0 R /Pg 3 0 R /K 0 >>".into(),
            "<< /Type /StructElem /S /P /P 5 0 R /Pg 3 0 R /K 1 /Alt (kept words) >>".into(),
            "<< /Type /StructElem /S /Annot /P 5 0 R /Pg 3 0 R /K << /Type /OBJR /Obj 10 0 R >> >>".into(),
            format!("<< /Type /Annot /Subtype /Text /Rect [20 165 40 185] /StructParent 1 /Contents ({SECRET}) >>"),
        ];
        Document::open(std::sync::Arc::new(crate::formula_tests::pdf_objects(&objects))).unwrap()
    }
    fn saved(doc: &Document, command: Value) -> Document {
        let m = PrivacyMutation::parse(doc, command.as_object().unwrap()).unwrap();
        let mut staged = doc.clone();
        m.apply(&mut staged, None).unwrap().unwrap();
        let bytes = pdfcraft_cos::write_full(&staged, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        m.check(doc, &after).unwrap();
        after
    }
    /// Every string and decoded stream of the file.
    fn holds(doc: &Document, word: &str) -> bool {
        doc.object_numbers().into_iter().any(|n| {
            let object = doc.get(ObjRef::new(n, doc.generation(n)));
            let mut bytes = Vec::new();
            pdfcraft_cos::serialize(&object, &mut bytes);
            if let Object::Stream(s) = object.as_ref() { bytes.extend(s.decoded().unwrap_or_default()); }
            bytes.windows(word.len()).any(|w| w == word.as_bytes())
        })
    }

    #[test]
    fn redacted_words_survive_in_no_record_tag_or_linked_note() {
        let doc = fixture();
        assert!(holds(&doc, SECRET));
        let after = saved(&doc, json!({"kind":"privacy.redact","regions":[{"page":0,"rect":[10,10,110,40]}]}));
        assert!(!holds(&after, SECRET));
        assert!(holds(&after, "stays") && holds(&after, "kept words"));
    }

    #[test]
    fn a_removed_comment_leaves_the_tags() {
        let after = saved(&fixture(), json!({"kind":"privacy.remove_hidden","categories":["comments"]}));
        assert!(!after.object_numbers().into_iter().any(|n| after.get(ObjRef::new(n, after.generation(n))).as_dict().is_some_and(|d| d.contains(b"StructParent"))));
        assert!(holds(&after, "stays"));
    }
}
