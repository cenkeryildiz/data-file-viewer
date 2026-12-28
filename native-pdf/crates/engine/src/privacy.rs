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
struct Stroke { first: usize, paint: usize, extent: [f64; 4] }

fn joined(a: [f64; 4], b: [f64; 4]) -> [f64; 4] { [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])] }

#[derive(Clone)]
struct Pen { ctm: Matrix, width: f64, miter: f64, cap: i64, join: i64, fill_pattern: bool, stroke_pattern: bool, clip: [f64; 4] }

const NOWHERE: [f64; 4] = [f64::MIN, f64::MIN, f64::MAX, f64::MAX];

impl Pen {
    fn new() -> Self {
        Self { ctm: Matrix::IDENTITY, width: 1.0, miter: 10.0, cap: 0, join: 0, fill_pattern: false, stroke_pattern: false, clip: NOWHERE }
    }
    /// How far ink reaches from the line's centre, per axis. A path's box grows by half the line width through the CTM,
    /// by the miter limit where the path has joins (by a right angle's miter when all are square) and by the square cap's corner; a hairline still paints a device pixel.
    fn reach(&self, joins: bool, square: bool) -> Result<(f64, f64), ErrorBody> {
        let [a, b, c, d, _, _] = self.ctm.0;
        if !self.width.is_finite() || self.width < 0.0 || !self.miter.is_finite() { return Err(unsupported_graphics()); }
        let grow = (if joins && self.join == 0 { if square { std::f64::consts::SQRT_2 } else { self.miter.max(1.0) } } else { 1.0 }).max(if self.cap == 2 { std::f64::consts::SQRT_2 } else { 1.0 });
        let (x, y) = ((self.width / 2.0 * a.hypot(c) * grow).max(0.5), (self.width / 2.0 * b.hypot(d) * grow).max(0.5));
        if x.is_finite() && y.is_finite() { Ok((x, y)) } else { Err(unsupported_graphics()) }
    }
}

/// Reads what is drawn, in page space, and refuses when anything that stays in the file can hold a detail of what a
/// region covers. A filled shape is allowed over a region only when no part of its outline enters the region: the
/// region is then one even colour, which the shape gives away nowhere but outside it.
struct Artwork<'a> {
    doc: &'a Document,
    regions: &'a [[f64; 4]],
    strokes: Vec<Stroke>,
    /// Pictures that reach under a region without lying whole under one; `None` is an inline picture.
    pictures: Vec<Option<ObjRef>>,
    whole_pictures: usize,
    hidden_text: bool,
    forms: usize,
    decoded_left: usize,
    task: Task,
}
#[derive(Clone, Copy, PartialEq)]
enum Task { Strokes, Pictures, Judge }

impl<'a> Artwork<'a> {
    fn new(doc: &'a Document, regions: &'a [[f64; 4]], task: Task) -> Self {
        Self { doc, regions, strokes: Vec::new(), pictures: Vec::new(), whole_pictures: 0, hidden_text: false, forms: 0, decoded_left: 16 * 1024 * 1024, task }
    }
    /// The 0.01 margin keeps ink that only grazes a region's edge from counting as outside it.
    fn under(&self, b: [f64; 4]) -> bool { self.regions.iter().any(|r| overlaps(*r, b, -0.01)) }

    fn picture(&mut self, b: [f64; 4], object: Option<ObjRef>) {
        if !self.under(b) { return; }
        // The redactor's own measure of a picture that goes whole.
        if self.regions.iter().any(|r| contains(*r, b, 0.01)) { self.whole_pictures += 1; } else { self.pictures.push(object); }
    }

    /// `mask`: the content of a soft mask, which the redactor never rewrites, so no ink of it may lie under a region.
    fn read(&mut self, ops: &[Op], resources: &Dict, mut pen: Pen, mask: bool, depth: usize) -> Result<(), ErrorBody> {
        let table = |key: &[u8]| resources.get(key).map(|o| self.doc.resolve(o)).and_then(|o| o.as_dict().cloned()).unwrap_or_default();
        let (states, objects) = (table(b"ExtGState"), table(b"XObject"));
        let mut stack: Vec<Pen> = Vec::new();
        // The open path: first operator, one box per segment, current point, start of the subpath.
        let mut path: Option<(usize, Vec<[f64; 4]>, (f64, f64), (f64, f64))> = None;
        let mut clips = false;
        for (at, op) in ops.iter().enumerate() {
            let o = op.op.as_slice();
            let mut points = Vec::new();
            match o {
                b"m" | b"l" | b"c" | b"v" | b"y" => {
                    let expected = match o { b"c" => 6, b"v" | b"y" => 4, _ => 2 };
                    if op.operands.len() != expected { return Err(unsupported_graphics()); }
                    for p in op.operands.chunks_exact(2) {
                        points.push((p[0].as_f64().ok_or_else(unsupported_graphics)?, p[1].as_f64().ok_or_else(unsupported_graphics)?));
                    }
                }
                b"re" => {
                    let [x, y, w, h] = op.nums::<4>().ok_or_else(unsupported_graphics)?;
                    points = vec![(x, y), (x + w, y), (x + w, y + h), (x, y + h), (x, y)];
                }
                _ => {}
            }
            for p in &mut points {
                *p = pen.ctm.apply(p.0, p.1);
                if !p.0.is_finite() || !p.1.is_finite() { return Err(unsupported_graphics()); }
            }
            let line = |a: (f64, f64), b: (f64, f64)| [a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)];
            match o {
                b"m" => match path.as_mut() {
                    // A filled subpath is closed whether or not it says so.
                    Some((_, segments, now, start)) => { segments.push(line(*now, *start)); (*now, *start) = (points[0], points[0]); }
                    None => path = Some((at, Vec::new(), points[0], points[0])),
                },
                b"l" | b"c" | b"v" | b"y" => {
                    let (_, segments, now, _) = path.as_mut().ok_or_else(unsupported_graphics)?;
                    segments.push(points.iter().fold(line(*now, *now), |b, p| joined(b, line(*p, *p))));
                    *now = points[points.len() - 1];
                }
                b"re" => {
                    let (_, segments, now, start) = path.get_or_insert((at, Vec::new(), points[0], points[0]));
                    segments.push(line(*now, *start));
                    segments.extend(points.windows(2).map(|p| line(p[0], p[1])));
                    (*now, *start) = (points[0], points[0]);
                }
                b"h" => if let Some((_, segments, now, start)) = path.as_mut() { segments.push(line(*now, *start)); *now = *start; },
                b"W" | b"W*" => clips = true,
                b"Tr" if op.nums::<1>() == Some([3.0]) => self.hidden_text = true,
                b"q" | b"Q" | b"cm" if path.is_some() => return Err(unsupported_graphics()),
                b"q" if stack.len() < 128 => stack.push(pen.clone()),
                b"q" => return Err(unsupported_graphics()),
                b"Q" => pen = stack.pop().ok_or_else(unsupported_graphics)?,
                b"cm" => pen.ctm = Matrix(op.nums::<6>().ok_or_else(unsupported_graphics)?).then(&pen.ctm),
                b"w" => pen.width = op.num(0).ok_or_else(unsupported_graphics)?,
                b"M" => pen.miter = op.num(0).ok_or_else(unsupported_graphics)?,
                b"J" => pen.cap = op.num(0).ok_or_else(unsupported_graphics)? as i64,
                b"j" => pen.join = op.num(0).ok_or_else(unsupported_graphics)? as i64,
                b"g" | b"rg" | b"k" | b"cs" | b"sc" => pen.fill_pattern = false,
                b"G" | b"RG" | b"K" | b"CS" | b"SC" => pen.stroke_pattern = false,
                b"scn" => pen.fill_pattern = matches!(op.operands.last(), Some(Object::Name(_))),
                b"SCN" => pen.stroke_pattern = matches!(op.operands.last(), Some(Object::Name(_))),
                b"gs" => {
                    let state = op.name(0).and_then(|n| states.get(n)).map(|s| self.doc.resolve(s)).ok_or_else(unsupported_graphics)?;
                    let state = state.as_dict().ok_or_else(unsupported_graphics)?;
                    let number = |key: &[u8]| state.get(key).map(|v| self.doc.resolve(v).as_f64().ok_or_else(unsupported_graphics)).transpose();
                    if let Some(v) = number(b"LW")? { pen.width = v; }
                    if let Some(v) = number(b"ML")? { pen.miter = v; }
                    if let Some(v) = number(b"LC")? { pen.cap = v as i64; }
                    if let Some(v) = number(b"LJ")? { pen.join = v as i64; }
                    if self.task == Task::Judge && let Some(m) = state.get(b"SMask").map(|m| self.doc.resolve(m)) && let Some(m) = m.as_dict() {
                        self.form(m.get(b"G").ok_or_else(unsupported_graphics)?, pen.clone(), true, depth)?;
                    }
                }
                b"sh" => if self.task == Task::Judge && self.under(pen.clip) { return Err(unsupported_graphics()); },
                b"n" | b"f" | b"F" | b"f*" | b"S" | b"s" | b"B" | b"B*" | b"b" | b"b*" => {
                    let cut = std::mem::take(&mut clips);
                    let Some((first, mut segments, now, start)) = path.take() else {
                        if strokes(op) { return Err(unsupported_graphics()); }
                        continue;
                    };
                    let joins = segments.len() > 1 || matches!(o, b"s" | b"b" | b"b*");
                    // Closing an open path is part of a fill, and of a stroke that says so.
                    if !matches!(o, b"S") || segments.is_empty() { segments.push(line(now, start)); }
                    let hull = segments.iter().copied().reduce(joined).ok_or_else(unsupported_graphics)?;
                    let slanted = |b: &[f64; 4]| b[2] - b[0] > 0.01 && b[3] - b[1] > 0.01;
                    // The redaction's own fill: a rectangle that is the region.
                    let own = !strokes(op) && !segments.iter().any(slanted) && self.regions.iter().any(|r| (0..4).all(|i| (r[i] - hull[i]).abs() < 0.01));
                    if o != b"n" && !own {
                        let fills = !matches!(o, b"S" | b"s");
                        let (x, y) = if strokes(op) { pen.reach(joins, !segments.iter().any(slanted))? } else { (0.0, 0.0) };
                        let grown = |b: [f64; 4]| [b[0] - x, b[1] - y, b[2] + x, b[3] + y];
                        if strokes(op) { self.strokes.push(Stroke { first, paint: at, extent: grown(hull) }); }
                        if self.task == Task::Judge && ((mask || fills && pen.fill_pattern) && self.under(grown(hull)) || segments.iter().any(|b| self.under(grown(*b)))) {
                            return Err(unsupported_graphics());
                        }
                    }
                    // Not painted, but its commands stay: straight upright edges say nothing, a drawn shape could.
                    if self.task == Task::Judge && (cut || o == b"n") && segments.iter().any(|b| slanted(b) && self.under(*b)) { return Err(unsupported_graphics()); }
                    if cut { pen.clip = [pen.clip[0].max(hull[0]), pen.clip[1].max(hull[1]), pen.clip[2].min(hull[2]), pen.clip[3].min(hull[3])]; }
                }
                b"Do" if self.task != Task::Strokes => {
                    let object = op.name(0).and_then(|n| objects.get(n)).ok_or_else(unsupported_graphics)?;
                    let target = self.doc.resolve(object);
                    let Object::Stream(stream) = target.as_ref() else { return Err(unsupported_graphics()); };
                    if stream.dict.name(b"Subtype") == Some(b"Image") {
                        let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].map(|(x, y)| pen.ctm.apply(x, y));
                        let b = corners.iter().fold(line(corners[0], corners[0]), |b, p| joined(b, line(*p, *p)));
                        if mask && self.under(b) { return Err(unsupported_graphics()); }
                        self.picture(b, object.as_ref());
                    } else {
                        self.form(object, pen.clone(), mask, depth)?;
                    }
                }
                b"BI" if !mask => {
                    let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)].map(|(x, y)| pen.ctm.apply(x, y));
                    self.picture(corners.iter().fold(line(corners[0], corners[0]), |b, p| joined(b, line(*p, *p))), None);
                }
                // The redactor does not reach a mask's text or inline pictures.
                b"Tj" | b"TJ" | b"'" | b"\"" | b"BI" | b"EI" if mask => return Err(unsupported_graphics()),
                _ => {}
            }
        }
        Ok(())
    }

    fn form(&mut self, object: &Object, mut pen: Pen, mask: bool, depth: usize) -> Result<(), ErrorBody> {
        let target = self.doc.resolve(object);
        let Object::Stream(stream) = target.as_ref() else { return Err(unsupported_graphics()); };
        self.forms += 1;
        if stream.dict.name(b"Subtype") != Some(b"Form") || depth >= 16 || self.forms > 1024 { return Err(unsupported_graphics()); }
        if let Some(matrix) = stream.dict.get(b"Matrix") {
            let matrix = self.doc.resolve(matrix);
            let numbers: Vec<f64> = matrix.as_array().ok_or_else(unsupported_graphics)?.iter().filter_map(|v| self.doc.resolve(v).as_f64()).collect();
            pen.ctm = Matrix(numbers.try_into().map_err(|_| unsupported_graphics())?).then(&pen.ctm);
        }
        let bytes = stream.decoded_within(self.decoded_left).map_err(|_| unsupported_graphics())?;
        self.decoded_left -= bytes.len();
        let parsed = pdfcraft_content::parse(&bytes);
        if parsed.skipped != 0 { return Err(unsupported_graphics()); }
        let resources = stream.dict.get(b"Resources").map(|r| self.doc.resolve(r));
        // A form without its own resources borrows its page's, which is not followed here.
        let empty = Dict::new();
        self.read(&parsed.ops, resources.as_ref().and_then(|r| r.as_dict()).unwrap_or(&empty), pen, mask, depth + 1)
    }
}

fn page_resources(doc: &Document, page: &pdfcraft_model::Page) -> Dict {
    page.dict.get(b"Resources").map(|r| doc.resolve(r)).and_then(|r| r.as_dict().cloned()).unwrap_or_default()
}

/// Remove the strokes whose whole painted extent lies under a region. The pinned redactor decides by the path's
/// centre-line box, which has no area for a horizontal or vertical rule, so it never sees such a rule at all.
/// Anything it cannot remove whole stays in the stream for `verify_page_artwork` to judge.
fn drop_covered_strokes(doc: &mut Document, page: &pdfcraft_model::Page, regions: &[[f64; 4]]) -> Result<(), ErrorBody> {
    let pieces = crate::text_edit::pieces(doc, page, None)?;
    let parsed = pieces.parse();
    if parsed.skipped != 0 || !parsed.ops.iter().any(strokes) {
        return Ok(());
    }
    let mut art = Artwork::new(doc, regions, Task::Strokes);
    if art.read(&parsed.ops, &page_resources(doc, page), Pen::new(), false, 0).is_err() { return Ok(()); }
    let edits: Vec<_> = art.strokes.iter()
        .filter(|s| parsed.ops[s.first..s.paint].iter().all(is_path_op) && regions.iter().any(|r| contains(*r, s.extent, 0.0)))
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

fn unsupported_picture() -> ErrorBody {
    ErrorBody::new(REFUSED, "A picture under this redaction cannot be cleared in part, and removing all of it would take more than you chose. Nothing was saved.")
        .reason("redaction_image_unsupported")
}

/// The samples of a scan or photograph, as a picture the redactor can clear in part. `None`: it can as it is.
fn plain_picture(doc: &Document, image: &Stream) -> Result<Option<Stream>, ErrorBody> {
    use hayro::hayro_syntax::object::{ObjectIdentifier, Stream as Coded, stream::ImageDecodeParams};
    // A separate mask can hold the picture's shape: the redactor removes such a picture whole.
    if image.dict.contains(b"SMask") || image.dict.contains(b"Mask") { return Err(unsupported_picture()); }
    let filter = image.dict.get(b"Filter").map(|f| doc.resolve(f));
    let codec = match filter.as_deref() {
        None => return Ok(None),
        Some(Object::Name(n)) => n.clone(),
        Some(Object::Array(a)) if a.len() == 1 => a[0].as_name().ok_or_else(unsupported_picture)?.to_vec(),
        Some(Object::Array(a)) if a.iter().all(|f| f.as_name().is_some_and(|n| !pdfcraft_filters::Filter::from_name(n).is_image_codec())) => return Ok(None),
        _ => return Err(unsupported_picture()),
    };
    let codec = pdfcraft_filters::Filter::from_name(&codec);
    if !codec.is_image_codec() { return Ok(None); }
    let side = |key: &[u8]| image.dict.int(key).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    let (width, height) = side(b"Width").zip(side(b"Height")).filter(|(w, h)| u64::from(*w) * u64::from(*h) <= 64 << 20).ok_or_else(unsupported_picture)?;
    let samples = match codec {
        pdfcraft_filters::Filter::Jbig2 | pdfcraft_filters::Filter::CcittFax => 0,
        pdfcraft_filters::Filter::Dct => {
            let space = image.dict.get(b"ColorSpace").map(|c| doc.resolve(c)).ok_or_else(unsupported_picture)?;
            let name = space.as_name().or_else(|| space.as_array().and_then(|a| a.first()).and_then(Object::as_name)).ok_or_else(unsupported_picture)?;
            match name {
                b"DeviceGray" | b"CalGray" => 1,
                b"DeviceRGB" | b"CalRGB" => 3,
                b"ICCBased" => match space.as_array().and_then(|a| a.get(1)).map(|p| doc.resolve(p)).as_deref() {
                    Some(Object::Stream(icc)) => icc.dict.int(b"N").filter(|n| matches!(n, 1 | 3)).ok_or_else(unsupported_picture)? as u8,
                    _ => return Err(unsupported_picture()),
                },
                _ => return Err(unsupported_picture()),
            }
        }
        _ => return Err(unsupported_picture()),
    };
    // The decoder reads from a file, so the picture gets one of its own: itself, its parameters and shared symbols.
    let mut coded = image.clone();
    let mut globals = None;
    if let Some(parms) = image.dict.get(b"DecodeParms").map(|p| doc.resolve(p)) {
        let parms = match parms.as_ref() { Object::Array(a) => a.first().map(|p| doc.resolve(p)), _ => Some(parms) };
        if let Some(mut parms) = parms.and_then(|p| p.as_dict().cloned()) {
            if let Some(Object::Stream(shared)) = parms.get(b"JBIG2Globals").map(|g| doc.resolve(g)).as_deref() {
                globals = Some(shared.clone());
                parms.set(b"JBIG2Globals".to_vec(), Object::Ref(ObjRef::new(4, 0)));
            }
            coded.dict.set(b"DecodeParms".to_vec(), Object::Dict(parms));
        }
    }
    let mut file = b"%PDF-1.7\n".to_vec();
    let mut starts = Vec::new();
    let mut bodies = vec![Object::Stream(coded)];
    bodies.extend(globals.map(Object::Stream));
    let heads = ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [] /Count 0 >>"].map(|h| h.as_bytes().to_vec());
    for (n, body) in heads.into_iter().chain(bodies.iter().map(|b| { let mut out = Vec::new(); pdfcraft_cos::serialize(b, &mut out); out })).enumerate() {
        starts.push(file.len());
        file.extend(format!("{} 0 obj\n", n + 1).bytes());
        file.extend(body);
        file.extend(b"\nendobj\n");
    }
    let table = file.len();
    file.extend(format!("xref\n0 {}\n0000000000 65535 f \n", starts.len() + 1).bytes());
    for start in &starts { file.extend(format!("{start:010} 00000 n \n").bytes()); }
    file.extend(format!("trailer\n<< /Root 1 0 R /Size {} >>\nstartxref\n{table}\n%%EOF", starts.len() + 1).bytes());
    let pdf = hayro::hayro_syntax::Pdf::new(file).map_err(|_| unsupported_picture())?;
    let stream = pdf.xref().get::<Coded<'_>>(ObjectIdentifier::new(3, 0)).ok_or_else(unsupported_picture)?;
    // "Indexed" asks for the one-bit samples as they are stored, not widened to bytes.
    let wanted = ImageDecodeParams { is_indexed: samples == 0, bpc: Some(if samples == 0 { 1 } else { 8 }), num_components: Some(samples.max(1)), target_dimension: None, width, height };
    let read = stream.decoded_image(&wanted).map_err(|_| unsupported_picture())?;
    let row = if samples == 0 { (width as usize).div_ceil(8) } else { width as usize * samples as usize };
    let fits = read.image_data.as_ref().is_none_or(|d| (d.width, d.height) == (width, height) && d.alpha.is_none());
    if !fits || read.data.len() != row * height as usize { return Err(unsupported_picture()); }
    let mut dict = image.dict.clone();
    for key in [b"Length".as_slice(), b"Filter", b"DecodeParms", b"Alternates"] { dict.remove(key); }
    if samples != 0 { dict.set(b"BitsPerComponent".to_vec(), Object::Int(8)); }
    Ok(Some(Stream::flate(dict, &read.data)))
}

/// A scan with a text layer: the letters seen are in the picture, and the hidden ones only roughly on top of them, so the
/// middle of a selected line would leave slivers of them. All of `line` goes there, and a tenth of its height around it.
fn over_scan(doc: &Document, page: &pdfcraft_model::Page, line: [f64; 4]) -> Result<Option<[f64; 4]>, ErrorBody> {
    let by = (line[3] - line[1]).min(line[2] - line[0]) * 0.1;
    let area = [[line[0] - by, line[1] - by, line[2] + by, line[3] + by]];
    let parsed = crate::text_edit::pieces(doc, page, None)?.parse();
    let mut art = Artwork::new(doc, &area, Task::Pictures);
    art.read(&parsed.ops, &page_resources(doc, page), Pen::new(), false, 0)?;
    Ok((art.hidden_text && !art.pictures.is_empty()).then_some(area[0]))
}

/// The redactor removes a whole picture when it cannot clear a part of it: on a scan, the whole page. Such pictures are
/// unpacked first, so only what is covered goes. Anything that would still be lost is refused.
/// Returns how many pictures lie whole under a region, which is all the redactor may remove.
fn unpack_pictures(doc: &mut Document, page: &pdfcraft_model::Page, regions: &[[f64; 4]]) -> Result<usize, ErrorBody> {
    let parsed = crate::text_edit::pieces(doc, page, None)?.parse();
    if parsed.skipped != 0 { return Err(unsupported_graphics()); }
    let (found, whole) = {
        let mut art = Artwork::new(doc, regions, Task::Pictures);
        art.read(&parsed.ops, &page_resources(doc, page), Pen::new(), false, 0)?;
        (art.pictures, art.whole_pictures)
    };
    let mut done = BTreeSet::new();
    for picture in found {
        let r = picture.ok_or_else(unsupported_picture)?;
        if !done.insert(r) { continue; }
        let object = doc.get(r);
        let Object::Stream(image) = object.as_ref() else { return Err(unsupported_picture()) };
        if let Some(plain) = plain_picture(doc, image)? { doc.set(r, Object::Stream(plain)); }
    }
    Ok(whole)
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

/// The proof that no artwork left on a redacted page holds a detail of what was covered; see `Artwork`.
fn verify_page_artwork(doc: &Document, page: &pdfcraft_model::Page, regions: &[[f64; 4]]) -> Result<(), ErrorBody> {
    let parsed = crate::text_edit::pieces(doc, page, None)?.parse();
    if parsed.skipped != 0 { return Err(unsupported_graphics()); }
    Artwork::new(doc, regions, Task::Judge)
        .read(&parsed.ops, &page_resources(doc, page), Pen::new(), false, 0)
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
                let mut rect=crate::drawing::rect(doc,&pages[page],value.get("rect").unwrap_or(&Value::Null))?;
                // A selection sends the middle of its line to cut and the whole `line` for a scan.
                if let Some(line)=value.get("line") {
                    if let Some(all)=over_scan(doc,&pages[page],crate::drawing::rect(doc,&pages[page],line)?)? {rect=joined(rect,all);}
                }
                regions.push((page,rect));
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
            let mut whole_pictures = 0;
            // Whole strokes under a region go first: the redactor only removes paths whose centre-line box has area.
            for page in self.regions.iter().map(|r|r.0).collect::<std::collections::BTreeSet<_>>() {
                let regions: Vec<_> = self.regions.iter().filter(|(index, _)| *index == page).map(|(_, rect)| *rect).collect();
                drop_covered_strokes(doc, pdfcraft_model::pages(doc).get(page).ok_or_else(refused)?, &regions)?;
                whole_pictures += unpack_pictures(doc, pdfcraft_model::pages(doc).get(page).ok_or_else(refused)?, &regions)?;
            }
            let existing: std::collections::BTreeSet<u32> = doc.object_numbers().into_iter().collect();
            let report=pdfcraft_redact::apply(doc,None).map_err(|_|refused())?;
            if report.images_removed > whole_pictures { return Err(unsupported_picture()); }
            if report.images_cleared != 0 { verify_cleared_images(doc, &existing)?; }
            // The redactor only masks a shape it cannot remove whole, which leaves its commands in the file:
            // verify_page_artwork below refuses unless the masked part holds nothing but one even colour.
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

    /// Redacts "Zebrafish" (20 to 65 wide, baseline 100) on a page that also draws `art`, with `resources` beside the font.
    fn over(art: &str, resources: &str, more: &[&str]) -> Result<Document, ErrorBody> {
        let content = format!("{art}\nBT 0 g /F1 10 Tf 20 100 Td ({SECRET}) Tj ET");
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> {resources} >> >>"),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        objects.extend(more.iter().map(|o| (*o).to_owned()));
        let mut doc = Document::open(std::sync::Arc::new(crate::formula_tests::pdf_objects(&objects))).unwrap();
        let command = json!({"kind":"privacy.redact","regions":[{"page":0,"rect":[15,90,75,112]}]});
        PrivacyMutation::parse(&doc, command.as_object().unwrap())?.write(&mut doc)?;
        let bytes = pdfcraft_cos::write_full(&doc, &pdfcraft_cos::SaveOptions::default()).unwrap();
        Ok(Document::open(std::sync::Arc::new(bytes)).unwrap())
    }

    #[test]
    fn artwork_around_a_redaction_stays_only_when_it_gives_nothing_away() {
        const FORM: &str = "/XObject << /X 5 0 R >>";
        let form = |body: &str| format!("<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Matrix [1 0 0 1 0 50] /Length {} >>\nstream\n{body}\nendstream", body.len());
        let mask = |body: &str| format!("<< /Type /XObject /Subtype /Form /BBox [0 0 200 200] /Group << /S /Transparency /CS /DeviceGray >> /Length {} >>\nstream\n{body}\nendstream", body.len());
        const SHADE: &str = "/Shading << /S1 << /ShadingType 2 /ColorSpace /DeviceGray /Coords [0 0 200 0] /Function << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>";
        const MASKED: &str = "/ExtGState << /G1 << /SMask << /S /Luminosity /G 5 0 R >> >> >>";
        for (name, art, resources, more, allowed) in [
            ("a page background", "0.9 g 0 0 200 200 re f", "", vec![], true),
            ("a rounded box around the word", "0.9 g 5 80 m 90 80 l 95 80 95 85 95 90 c 95 120 l 5 120 l h f", "", vec![], true),
            ("a frame around the word", "2 w 8 80 90 40 re S", "", vec![], true),
            ("a frame drawn after a graphics state", "/G2 gs 8 80 90 40 re S", "/ExtGState << /G2 << /LW 2 /CA 0.5 >> >>", vec![], true),
            ("a gradient elsewhere", "q 0 0 200 50 re W n /S1 sh Q", SHADE, vec![], true),
            ("a drawing elsewhere, through its matrix", "/X Do", FORM, vec![form("1 w 10 100 m 90 100 l S")], true),
            ("a mask that is even over the word", "/G1 gs 0.5 g 0 0 200 50 re f", MASKED, vec![mask("1 g 0 0 200 200 re f")], false),
            ("a mask elsewhere", "/G1 gs 0.5 g 0 0 200 50 re f", MASKED, vec![mask("1 g 0 0 200 50 re f")], true),
            ("a box that ends under the word", "0.9 g 40 80 90 40 re f", "", vec![], false),
            ("a shape left open, closed through the word", "0.9 g 10 130 m 150 130 l 150 60 l f", "", vec![], false),
            ("a curve through the word", "1 w 0 95 m 50 130 90 80 150 100 c S", "", vec![], false),
            ("a thick line that reaches in", "/G2 gs 0 84 m 200 84 l S", "/ExtGState << /G2 << /LW 14 >> >>", vec![], false),
            ("a gradient under the word", "/S1 sh", SHADE, vec![], false),
            ("a drawing under the word", "/X Do", FORM, vec![form("1 w 10 50 m 90 50 l S")], false),
            ("a drawn cut-out", "q 40 80 m 60 120 l 90 80 l h W n Q", "", vec![], false),
        ] {
            let more: Vec<&str> = more.iter().map(String::as_str).collect();
            let result = over(art, resources, &more);
            match &result {
                Ok(doc) => assert!(allowed && !holds(doc, SECRET), "{name}: accepted"),
                Err(e) => assert!(!allowed && e.reason == "redaction_graphics_unsupported", "{name}: {e:?}"),
            }
        }
    }

    #[test]
    fn a_scan_loses_only_what_is_covered() {
        // An all-black 8 by 4 fax image over the whole page, a picture with a mask, and one smaller than the region.
        let fax = |extra: &str| format!("<< /Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceGray /BitsPerComponent 1 {extra} /Filter [/ASCIIHexDecode /CCITTFaxDecode] /DecodeParms [null << /K -1 /Columns 8 >>] /Length 11 >>\nstream\n26A0>      \nendstream");
        let plain = |extra: &str| format!("<< /Type /XObject /Subtype /Image /Width 8 /Height 4 /ColorSpace /DeviceGray /BitsPerComponent 1 {extra} /Filter /ASCIIHexDecode /Length 9 >>\nstream\nFFFFFFFF>\nendstream");
        let page = "q 200 0 0 200 0 0 cm /X Do Q";
        const X: &str = "/XObject << /X 5 0 R >>";
        let images = |doc: &Document| doc.object_numbers().into_iter().filter_map(|n| match doc.get(ObjRef::new(n, 0)).as_ref() {
            Object::Stream(s) if s.dict.name(b"Subtype") == Some(b"Image") => s.decoded().ok(),
            _ => None,
        }).collect::<Vec<_>>();
        let doc = over(page, X, &[&plain("")]).unwrap();
        assert_eq!(images(&doc), [vec![0xff, 0xff, 0xff, 0xff]], "no pixel centre is covered");
        assert_eq!(over(page, X, &[&fax("")]).unwrap_err().reason, "redaction_image_unsupported", "two filters");
        assert_eq!(over(page, X, &[&plain("/SMask 5 0 R")]).unwrap_err().reason, "redaction_image_unsupported", "a mask");
        assert!(images(&over("q 20 0 0 10 30 95 cm /X Do Q", X, &[&plain("")]).unwrap()).is_empty(), "whole under the region");
    }

    #[test]
    fn a_selection_on_a_scan_covers_the_whole_line() {
        let run = |text: &str, line: bool| {
            // A white picture, one sample a point, under the word.
            let content = format!("q 200 0 0 200 0 0 cm /X Do Q\nBT {text} /F1 10 Tf 20 100 Td ({SECRET}) Tj ET");
            let picture = "FF".repeat(200 * 200) + ">";
            let doc = Document::open(std::sync::Arc::new(crate::formula_tests::pdf_objects(&[
                "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
                "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> /XObject << /X 5 0 R >> >> >>".into(),
                format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
                format!("<< /Type /XObject /Subtype /Image /Width 200 /Height 200 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /ASCIIHexDecode /Length {} >>\nstream\n{picture}\nendstream", picture.len()),
            ]))).unwrap();
            // The line is 20 high (90 to 110), its middle 10.
            let mut region = json!({"page":0,"rect":[15,95,75,105]});
            if line { region["line"] = json!([15,90,75,110]); }
            let after = saved(&doc, json!({"kind":"privacy.redact","regions":[region]}));
            assert!(!holds(&after, SECRET));
            after.object_numbers().into_iter().find_map(|n| match after.get(ObjRef::new(n, 0)).as_ref() {
                Object::Stream(s) if s.dict.name(b"Subtype") == Some(b"Image") => s.decoded().ok(),
                _ => None,
            }).unwrap().iter().filter(|b| **b == 0).count()
        };
        assert_eq!(run("3 Tr", true), 64 * 24, "a scan: the line and a tenth around it");
        assert_eq!(run("0 Tr", true), 60 * 10, "real text on a picture keeps the narrow box");
        assert_eq!(run("3 Tr", false), 60 * 10, "a dragged box is taken as drawn");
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
