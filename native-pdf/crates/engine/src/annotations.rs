//! Bounded source-preserving annotation DTOs and staged comment edits.
//! Coordinates cross display/PDF space at this boundary; source strings never
//! pass through the upstream summary reader's trimming/newline normalization.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure, same_dict_as_written};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND, REFUSED, RESOURCE_LIMIT},
};
use pdfcraft_annot::{Markup, Meta, NewAnnotation, NoteIcon, ReviewState, Shape, Style};
use pdfcraft_cos::{Dict, Document, ObjRef, Object, PdfString};
use pdfcraft_model::Page;
use pdfcraft_render::text::PageText;
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

pub const KINDS: [&str; 10] = [
    "annot.mark",
    "annot.note",
    "annot.update",
    "annot.delete",
    "annot.draw",
    "annot.move",
    "annot.resize",
    "annot.style",
    "annot.reply",
    "annot.review",
];
pub const MAX_ANNOTS: usize = 2000;
const MAX_SCAN: usize = 100_000;
const MAX_TEXT: usize = 64 << 10;
const MAX_OUTPUT: usize = 2 << 20;
const MAX_RECTS: usize = 400;
fn bad(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn refused(reason: &'static str, message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason(reason)
}
fn missing() -> ErrorBody {
    ErrorBody::new(NOT_FOUND, "No such annotation. It may already be gone.")
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "Annotation data exceeds the native resource budget.",
    )
    .reason("annotation_limit")
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn moved_points(
    before: &Document,
    after: &Document,
    a: &Object,
    b: &Object,
    delta: [f64; 2],
    depth: usize,
    count: &mut usize,
) -> Result<bool, ErrorBody> {
    if depth > 8 {
        return Err(limit());
    }
    let a = resolve(before, a)?;
    let b = resolve(after, b)?;
    match (a, b) {
        (Object::Array(a), Object::Array(b)) if a.len() == b.len() => {
            if a.iter().all(|v| v.as_f64().is_some()) {
                *count += a.len();
                if *count > 20_000 {
                    return Err(limit());
                }
                Ok(a.len() % 2 == 0
                    && a.iter().zip(b).enumerate().all(|(i, (a, b))| {
                        b.as_f64().is_some_and(|b| {
                            b.is_finite()
                                && a.as_f64().unwrap().is_finite()
                                && (a.as_f64().unwrap() + delta[i % 2] - b).abs() <= 0.001
                        })
                    }))
            } else {
                for (a, b) in a.iter().zip(b.iter()) {
                    if !moved_points(before, after, a, b, delta, depth + 1, count)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
        (Object::Null, Object::Null) => Ok(true),
        _ => Ok(false),
    }
}
fn rounded(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}
fn resolve(document: &Document, object: &Object) -> Result<Object, ErrorBody> {
    let mut current = object.clone();
    let mut seen = HashSet::new();
    for _ in 0..32 {
        let Object::Ref(r) = current else {
            return Ok(current);
        };
        if !seen.insert(r) {
            return Err(bad("An annotation contains a reference cycle."));
        }
        current = (*document
            .try_get(r.num)
            .map_err(|_| bad("An annotation object cannot be read."))?)
        .clone();
    }
    Err(limit())
}
pub(super) fn text(document: &Document, dict: &Dict, key: &[u8]) -> Result<String, ErrorBody> {
    match dict.get(key).map(|v| resolve(document, v)).transpose()? {
        Some(Object::String(s)) => {
            if s.bytes.len() > MAX_TEXT * 2 {
                return Err(limit());
            }
            let value = s.to_text();
            if value.len() > MAX_TEXT {
                return Err(limit());
            }
            Ok(value)
        }
        None | Some(Object::Null) => Ok(String::new()),
        _ => Err(bad("An annotation text field is not a PDF string.")),
    }
}
pub(super) fn numbers(document: &Document, dict: &Dict, key: &[u8]) -> Result<Vec<f64>, ErrorBody> {
    let Some(value) = dict.get(key) else {
        return Ok(Vec::new());
    };
    match resolve(document, value)? {
        Object::Array(values) => {
            if values.len() > MAX_RECTS * 8 {
                return Err(limit());
            }
            values
                .iter()
                .map(|v| {
                    resolve(document, v)?
                        .as_f64()
                        .filter(|v| v.is_finite())
                        .ok_or_else(|| bad("Invalid annotation geometry."))
                })
                .collect()
        }
        Object::Null => Ok(Vec::new()),
        _ => Err(bad("Invalid annotation geometry.")),
    }
}
pub(super) fn entries(document: &Document, page: &Page) -> Result<Vec<Object>, ErrorBody> {
    let Some(value) = page.dict.get(b"Annots") else {
        return Ok(Vec::new());
    };
    match resolve(document, value)? {
        Object::Array(values) if values.len() <= MAX_SCAN => Ok(values),
        Object::Null => Ok(Vec::new()),
        _ => Err(limit()),
    }
}

/// Follow popup/reply identities once per edge rather than rescanning a long
/// reply chain for each deletion. The returned list keeps every unrelated entry.
fn without_annotation(
    document: &Document,
    old: &[Object],
    index: usize,
) -> Result<Vec<Object>, ErrorBody> {
    let target = old.get(index).ok_or_else(missing)?;
    let mut reverse: HashMap<ObjRef, Vec<ObjRef>> = HashMap::new();
    let mut popups = HashMap::new();
    for object in old {
        if let Some(r) = object.as_ref() {
            let d = dict_for(document, object)?;
            for key in [b"IRT".as_slice(), b"Parent"] {
                if let Some(parent) = d.reference(key) {
                    reverse.entry(parent).or_default().push(r)
                }
            }
            if let Some(popup) = d.reference(b"Popup") {
                popups.insert(r, popup);
            }
        }
    }
    let mut gone = HashSet::new();
    let mut queue: VecDeque<_> = target.as_ref().into_iter().collect();
    while let Some(r) = queue.pop_front() {
        if !gone.insert(r) {
            continue;
        }
        if gone.len() > MAX_SCAN {
            return Err(limit());
        }
        if let Some(replies) = reverse.get(&r) {
            queue.extend(replies)
        }
        if let Some(popup) = popups.get(&r) {
            queue.push_back(*popup)
        }
    }
    Ok(old
        .iter()
        .enumerate()
        .filter(|(i, v)| *i != index && !v.as_ref().is_some_and(|r| gone.contains(&r)))
        .map(|(_, v)| v.clone())
        .collect())
}
pub(super) fn dict_for(document: &Document, object: &Object) -> Result<Dict, ErrorBody> {
    match resolve(document, object)? {
        Object::Dict(d) => Ok(d),
        _ => Err(bad("An annotation is not a dictionary.")),
    }
}
fn comment(dict: &Dict) -> bool {
    !matches!(dict.name(b"Subtype"), Some(b"Link" | b"Popup" | b"Widget"))
}
fn display(document: &Document, page: &Page, rect: [f64; 4]) -> Result<[f64; 4], ErrorBody> {
    let matrix = pdfcraft_content::Matrix(page.view_matrix(document))
        .invert()
        .ok_or_else(|| bad("Invalid page transform."))?;
    let b = matrix.bbox(rect);
    let h = page.display_size(document).1;
    Ok([b[0], h - b[3], b[2], h - b[1]])
}
fn annotation_rect(
    document: &Document,
    page: &Page,
    dict: &Dict,
    rect: [f64; 4],
) -> Result<[f64; 4], ErrorBody> {
    if dict.int(b"F").unwrap_or(0) & 16 == 0 {
        return display(document, page, rect);
    }
    // NoRotate keeps the icon upright at its original upper-left anchor. A
    // transformed bounding box instead shifts that anchor by the icon width.
    let matrix = pdfcraft_content::Matrix(page.view_matrix(document))
        .invert()
        .ok_or_else(|| bad("Invalid page transform."))?;
    let (x, y) = matrix.apply(rect[0], rect[3]);
    let y = page.display_size(document).1 - y;
    let unit = page.user_unit(document);
    Ok([
        x,
        y,
        x + (rect[2] - rect[0]) * unit,
        y + (rect[3] - rect[1]) * unit,
    ])
}
fn inner_rect(document: &Document, dict: &Dict) -> Result<[f64; 4], ErrorBody> {
    let mut rect: [f64; 4] = numbers(document, dict, b"Rect")?
        .try_into()
        .map_err(|_| bad("Invalid comment rectangle."))?;
    let inset = numbers(document, dict, b"RD")?;
    if inset.len() == 4 {
        rect = [
            rect[0] + inset[0],
            rect[1] + inset[1],
            rect[2] - inset[2],
            rect[3] - inset[3],
        ];
    } else if !inset.is_empty() {
        return Err(bad("Invalid comment inset geometry."));
    }
    Ok(rect)
}
/// The optional `color` (three RGB channels, 0..1) of a command, else `default`.
fn rgb(command: &Map<String, Value>, default: [f64; 3]) -> Result<[f64; 3], ErrorBody> {
    let Some(values) = command.get("color").filter(|v| !v.is_null()) else {
        return Ok(default);
    };
    let a = values
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| bad("A color needs three RGB channels."))?;
    let mut color = default;
    for i in 0..3 {
        color[i] = a[i]
            .as_f64()
            .filter(|v| (0.0..=1.0).contains(v))
            .ok_or_else(|| bad("RGB channels must be between 0 and 1."))?
    }
    Ok(color)
}
pub(super) fn native_point(document: &Document, page: &Page, x: f64, y: f64) -> [f64; 2] {
    let h = page.display_size(document).1;
    let (x, y) = pdfcraft_content::Matrix(page.view_matrix(document)).apply(x, h - y);
    [x, y]
}
fn native_quad(document: &Document, page: &Page, r: [f64; 4]) -> [f64; 8] {
    let points = [[r[0], r[1]], [r[2], r[1]], [r[0], r[3]], [r[2], r[3]]]
        .map(|p| native_point(document, page, p[0], p[1]));
    [
        points[0][0],
        points[0][1],
        points[1][0],
        points[1][1],
        points[2][0],
        points[2][1],
        points[3][0],
        points[3][1],
    ]
}
pub(super) fn bounds(q: &[f64]) -> [f64; 4] {
    q.as_chunks::<2>().0.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |a, p| {
            [
                a[0].min(p[0]),
                a[1].min(p[1]),
                a[2].max(p[0]),
                a[3].max(p[1]),
            ]
        },
    )
}
fn overlap(a: [f64; 4], b: [f64; 4]) -> f64 {
    (a[2].min(b[2]) - a[0].max(b[0])).max(0.0) * (a[3].min(b[3]) - a[1].max(b[1])).max(0.0)
}
fn quote(layer: &PageText, boxes: &[[f64; 4]]) -> String {
    boxes
        .iter()
        .filter_map(|b| {
            let mut out = String::new();
            let mut line = None;
            for (i, g) in layer.glyphs.iter().enumerate() {
                let r = g.rect.map(f64::from);
                let x = (r[0] + r[2]) / 2.0;
                let y = (r[1] + r[3]) / 2.0;
                if x >= b[0] && x <= b[2] && y >= b[1] && y <= b[3] {
                    if !out.is_empty()
                        && (line != layer.line_of.get(i).copied()
                            || layer.space_before.get(i) == Some(&true))
                    {
                        out.push(' ')
                    }
                    out.push_str(&g.text);
                    line = layer.line_of.get(i).copied();
                }
            }
            let value = out.trim().to_owned();
            (!value.is_empty()).then_some(value)
        })
        .collect::<Vec<_>>()
        .join(" ")
}
fn when(raw: &str) -> String {
    let raw = raw.strip_prefix("D:").unwrap_or(raw);
    let mut digits: String = raw.chars().take(14).filter(char::is_ascii_digit).collect();
    if digits.len() < 8 {
        return String::new();
    }
    while digits.len() < 14 {
        digits.push('0')
    }
    chrono::NaiveDateTime::parse_from_str(&digits, "%Y%m%d%H%M%S")
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

pub fn wanted(params: &Map<String, Value>, count: usize) -> Result<Option<Vec<usize>>, ErrorBody> {
    let mut pages = match params.get("pages") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::Array(values)) if values.is_empty() => return Ok(None),
        Some(Value::String(s)) if s.is_empty() => return Ok(None),
        Some(Value::Array(values)) => {
            if values.len() > MAX_SCAN {
                return Err(limit());
            }
            values
                .iter()
                .map(|v| {
                    v.as_i64()
                        .ok_or_else(|| bad("`pages` is a list of page numbers."))
                })
                .collect::<Result<Vec<_>, _>>()?
        }
        Some(Value::String(s)) => s
            .split(',')
            .map(|p| {
                p.trim()
                    .parse::<i64>()
                    .map_err(|_| bad("`pages` is a comma-separated list of page numbers."))
            })
            .collect::<Result<Vec<_>, _>>()?,
        _ => return Err(bad("Invalid annotation page selection.")),
    };
    if pages.iter().any(|p| *p < 0 || *p as usize >= count) {
        return Err(ErrorBody::new(NOT_FOUND, "No such page."));
    }
    pages.sort_unstable();
    pages.dedup();
    Ok(Some(pages.into_iter().map(|p| p as usize).collect()))
}
pub fn read_page(
    document: &Document,
    page_no: usize,
    layer: &PageText,
    control: Option<&ExecutionControl>,
) -> Result<Vec<Value>, ErrorBody> {
    let pages = pdfcraft_model::pages(document);
    let page = pages.get(page_no).ok_or_else(missing)?;
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for object in entries(document, page)? {
        checkpoint(control)?;
        let dict = dict_for(document, &object)?;
        if !comment(&dict) {
            continue;
        }
        let kind = String::from_utf8_lossy(
            dict.name(b"Subtype")
                .ok_or_else(|| bad("Missing annotation subtype."))?,
        )
        .into_owned();
        let r = numbers(document, &dict, b"Rect")?;
        if r.len() != 4 {
            return Err(bad("Invalid annotation rectangle."));
        }
        let quads = numbers(document, &dict, b"QuadPoints")?;
        if quads.len() % 8 != 0 {
            return Err(bad("Invalid annotation quadrilaterals."));
        }
        let boxes = quads
            .as_chunks::<8>()
            .0
            .iter()
            .map(|q| display(document, page, bounds(q)))
            .collect::<Result<Vec<_>, _>>()?;
        let color = numbers(document, &dict, b"C")?;
        let color = if color.len() >= 3 {
            Some(
                color[..3]
                    .iter()
                    .map(|v| (v * 10000.0).round() / 10000.0)
                    .collect::<Vec<_>>(),
            )
        } else {
            let color = numbers(document, &dict, b"IC")?;
            (color.len() >= 3).then(|| color[..3].to_vec())
        };
        let fill = numbers(document, &dict, b"IC").ok().filter(|v| v.len() == 3);
        let width = dict.get(b"BS").and_then(|b| document.dict(b)).and_then(|b| b.get(b"W").and_then(Object::as_f64))
            .or_else(|| numbers(document, &dict, b"Border").ok().and_then(|b| b.get(2).copied())).unwrap_or(1.0) * page.user_unit(document);
        let contents = text(document, &dict, b"Contents")?;
        let author = text(document, &dict, b"T")?;
        bytes = bytes.saturating_add(contents.len() + author.len());
        if bytes > MAX_OUTPUT {
            return Err(limit());
        }
        let reply_to = dict.reference(b"IRT").map_or(0, |r| r.num);
        let edit_rect = inner_rect(document, &dict)?;
        out.push(json!({"xref":object.as_ref().map_or(0,|r|r.num),"page":page_no,"kind":kind,"author":author,"contents":contents,"created":when(&text(document,&dict,b"CreationDate")?),"modified":when(&text(document,&dict,b"M")?),"color":color,"fill":fill,"width":width,"rect":annotation_rect(document,page,&dict,[r[0],r[1],r[2],r[3]])?.map(rounded),"edit_rect":annotation_rect(document,page,&dict,edit_rect)?.map(rounded),"review_state":text(document,&dict,b"State")?,"quoted":if matches!(kind.as_str(),"Highlight"|"Underline"|"StrikeOut"|"Squiggly"){quote(layer,&boxes)}else{String::new()},"reply_to":reply_to}));
        if out.len() > MAX_ANNOTS {
            break;
        }
    }
    out.sort_by(|a, b| {
        a["rect"][1]
            .as_f64()
            .unwrap_or(0.0)
            .total_cmp(&b["rect"][1].as_f64().unwrap_or(0.0))
            .then(
                a["rect"][0]
                    .as_f64()
                    .unwrap_or(0.0)
                    .total_cmp(&b["rect"][0].as_f64().unwrap_or(0.0)),
            )
    });
    Ok(out)
}

enum Action {
    Add {
        shape: Shape,
        contents: String,
        style: Style,
    },
    Update {
        xref: ObjRef,
        contents: String,
        free_text: bool,
    },
    Delete {
        index: usize,
    },
    Change {
        index: usize,
        xref: ObjRef,
        change: Change,
    },
}
enum Change {
    Move([f64; 2]),
    Resize([f64; 4]),
    Style {
        color: Option<[f64; 3]>,
        fill: Option<Option<[f64; 3]>>,
        opacity: Option<f64>,
        width: Option<f64>,
    },
    Reply(String),
    Review(ReviewState),
}
pub struct AnnotationMutation {
    kind: String,
    page: usize,
    action: Action,
    meta: Meta,
    author: String,
}
impl AnnotationMutation {
    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        layer: Option<&PageText>,
    ) -> Result<Self, ErrorBody> {
        let kind = command
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let pages = pdfcraft_model::pages(document);
        if kind == "annot.draw" {
            let p = command
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|p| usize::try_from(p).ok())
                .filter(|p| *p < pages.len())
                .ok_or_else(missing)?;
            let (shape, style, contents) = crate::drawing::parse(document, &pages[p], command)?;
            return Ok(Self {
                kind,
                page: p,
                action: Action::Add {
                    shape,
                    style,
                    contents,
                },
                meta: Meta {
                    date: Some(chrono::Utc::now().format("D:%Y%m%d%H%M%SZ").to_string()),
                    id: format!("native-{}", crate::transaction::random_hex(12)?),
                },
                author: std::env::var("USER").unwrap_or_default(),
            });
        }
        let (page, action) = if matches!(
            kind.as_str(),
            "annot.update"
                | "annot.delete"
                | "annot.move"
                | "annot.resize"
                | "annot.style"
                | "annot.reply"
                | "annot.review"
        ) {
            let xref = command
                .get("xref")
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or_else(missing)?;
            let mut found = None;
            let mut scanned = 0;
            for (p, page) in pages.iter().enumerate() {
                for (index, object) in entries(document, page)?.into_iter().enumerate() {
                    scanned += 1;
                    if scanned > MAX_SCAN {
                        return Err(limit());
                    }
                    if object.as_ref().is_some_and(|r| r.num == xref) {
                        let dict = dict_for(document, &object)?;
                        if comment(&dict) {
                            if found.is_some() {
                                return Err(refused(
                                    "annotation_shared_owner",
                                    "This annotation belongs to more than one page; it was left unchanged.",
                                ));
                            }
                            found = Some((p, index, object.as_ref().ok_or_else(missing)?, dict));
                        }
                    }
                }
            }
            let (p, index, xref, dict) = found.ok_or_else(missing)?;
            if kind == "annot.delete" {
                (p, Action::Delete { index })
            } else if kind != "annot.update" {
                let change = match kind.as_str() {
                    "annot.move" => {
                        let delta: [f64; 2] =
                            crate::drawing::values(command.get("delta").unwrap_or(&Value::Null))?;
                        let r = numbers(document, &dict, b"Rect")?;
                        if r.len() != 4 {
                            return Err(bad("The comment rectangle cannot be read."));
                        }
                        let shown =
                            annotation_rect(document, &pages[p], &dict, [r[0], r[1], r[2], r[3]])?;
                        let (w, h) = pages[p].display_size(document);
                        if shown[0] + delta[0] < 0.0
                            || shown[1] + delta[1] < 0.0
                            || shown[2] + delta[0] > w
                            || shown[3] + delta[1] > h
                        {
                            return Err(bad("Move the comment within the page."));
                        }
                        if let Some(popup) = dict.reference(b"Popup") {
                            for (owner, page) in pages.iter().enumerate() {
                                for other in entries(document, page)? {
                                    if owner != p && other.as_ref() == Some(popup) {
                                        return Err(refused(
                                            "annotation_shared_owner",
                                            "This popup belongs to another page.",
                                        ));
                                    }
                                    if other.as_ref() != Some(xref)
                                        && dict_for(document, &other)?.reference(b"Popup")
                                            == Some(popup)
                                    {
                                        return Err(refused(
                                            "annotation_shared_owner",
                                            "This popup belongs to more than one comment.",
                                        ));
                                    }
                                }
                            }
                        }
                        let origin = native_point(document, &pages[p], 0.0, 0.0);
                        let end = native_point(document, &pages[p], delta[0], delta[1]);
                        let ink = dict.get(b"InkList").unwrap_or(&Object::Null);
                        if !moved_points(document, document, ink, ink, [0.0, 0.0], 0, &mut 0)? {
                            return Err(refused(
                                "annotation_geometry_unsupported",
                                "This drawing's stroke coordinates cannot be moved safely.",
                            ));
                        }
                        Change::Move([end[0] - origin[0], end[1] - origin[1]])
                    }
                    "annot.resize" => Change::Resize(crate::drawing::rect(
                        document,
                        &pages[p],
                        command.get("rect").unwrap_or(&Value::Null),
                    )?),
                    "annot.style" => {
                        let color = command
                            .get("color")
                            .map(crate::drawing::color)
                            .transpose()?;
                        let fill = command.get("fill").map(|v| {
                            if v.is_null() { Ok(None) } else { crate::drawing::color(v).map(Some) }
                        }).transpose()?;
                        let opacity = command
                            .get("opacity")
                            .map(|v| crate::drawing::number(Some(v), 1.0, 0.0, 1.0))
                            .transpose()?;
                        let width = command
                            .get("width")
                            .map(|v| {
                                crate::drawing::number(Some(v), 1.0, 0.0, 100.0)
                                    .map(|v| v / pages[p].user_unit(document))
                            })
                            .transpose()?;
                        if color.is_none() && fill.is_none() && opacity.is_none() && width.is_none() {
                            return Err(bad("Choose a colour, fill, opacity or line width."));
                        }
                        Change::Style {
                            color,
                            fill,
                            opacity,
                            width,
                        }
                    }
                    "annot.reply" => {
                        let text = command
                            .get("contents")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty() && s.len() <= MAX_TEXT)
                            .ok_or_else(|| bad("Enter a reply within the comment text limit."))?;
                        Change::Reply(text.to_owned())
                    }
                    "annot.review" => Change::Review(
                        command
                            .get("state")
                            .and_then(Value::as_str)
                            .and_then(ReviewState::from_name)
                            .ok_or_else(|| {
                                bad("Choose None, Accepted, Rejected, Cancelled or Completed.")
                            })?,
                    ),
                    _ => return Err(bad("This comment change is unsupported.")),
                };
                (
                    p,
                    Action::Change {
                        index,
                        xref,
                        change,
                    },
                )
            } else {
                let contents = command
                    .get("contents")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if contents.len() > MAX_TEXT {
                    return Err(limit());
                }
                let free_text = dict.name(b"Subtype") == Some(b"FreeText");
                if free_text {
                    let da = text(document, &dict, b"DA")?;
                    let known = da.split_whitespace().any(|s| {
                        matches!(
                            s,
                            "/Helv"
                                | "/Helvetica"
                                | "/Cour"
                                | "/Courier"
                                | "/TiRo"
                                | "/Times-Roman"
                        )
                    });
                    if !known
                        || !contents.is_ascii()
                        || dict.get(b"CL").is_some_and(|v| !matches!(v, Object::Null))
                        || dict.get(b"IT").is_some_and(|v| !matches!(v, Object::Null))
                    {
                        return Err(refused(
                            "unsupported_annotation_update",
                            "This FreeText needs an unavailable source-font or callout appearance adapter; it was left unchanged.",
                        ));
                    }
                }
                (
                    p,
                    Action::Update {
                        xref,
                        contents,
                        free_text,
                    },
                )
            }
        } else {
            let p = command
                .get("page")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|p| *p < pages.len())
                .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
            let page = &pages[p];
            let (w, h) = page.display_size(document);
            // A note without rects is placed at a point (x, y) of the displayed page.
            let at_point = kind == "annot.note"
                && command.get("rects").is_none_or(Value::is_null);
            let values: &[Value] = if at_point {
                &[]
            } else {
                let values = command
                    .get("rects")
                    .and_then(Value::as_array)
                    .ok_or_else(|| bad("Nothing was selected."))?;
                if values.is_empty() || values.len() > MAX_RECTS {
                    return Err(refused(
                        "unsupported_selection",
                        "Select between 1 and 400 text rectangles.",
                    ));
                }
                values
            };
            let mut rects = Vec::new();
            for value in values {
                let a = value
                    .as_array()
                    .filter(|a| a.len() == 4)
                    .ok_or_else(|| bad("Each selection rectangle needs four coordinates."))?;
                let mut r = [0.0; 4];
                for i in 0..4 {
                    r[i] = a[i]
                        .as_f64()
                        .filter(|v| v.is_finite() && v.abs() <= 1e7)
                        .ok_or_else(|| bad("Selection coordinates must be finite and bounded."))?
                }
                if r[2] <= r[0] || r[3] <= r[1] {
                    return Err(refused(
                        "unsupported_selection",
                        "Selection rectangles must have positive area.",
                    ));
                }
                if r[0] < 0.0 || r[1] < 0.0 || r[2] > w || r[3] > h {
                    return Err(refused(
                        "unsupported_selection",
                        "Selection extends outside the page.",
                    ));
                }
                rects.push(r);
            }
            let (shape, contents, color) = if kind == "annot.note" {
                if !at_point
                    && command.get("selection_kind").and_then(Value::as_str) != Some("text")
                {
                    return Err(refused(
                        "unsupported_selection",
                        "A text selection is required.",
                    ));
                }
                let contents = command
                    .get("contents")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if contents.is_empty() {
                    return Err(refused(
                        "empty_note",
                        "Enter note contents before applying.",
                    ));
                }
                if contents.len() > MAX_TEXT {
                    return Err(
                        bad("Note contents exceed the UTF-8 byte limit.").reason("note_too_large")
                    );
                }
                let (x, y) = if at_point {
                    let coordinate = |key, limit: f64| {
                        command
                            .get(key)
                            .and_then(Value::as_f64)
                            .filter(|v| v.is_finite() && (0.0..=limit).contains(v))
                            .ok_or_else(|| {
                                refused("unsupported_selection", "The note position is outside the page.")
                            })
                    };
                    // Keep the whole icon on the page when the click is near an edge.
                    let room = |limit: f64| (limit - pdfcraft_annot::NOTE_SIZE).max(0.0);
                    (coordinate("x", w)?.min(room(w)), coordinate("y", h)?.min(room(h)))
                } else {
                    let layer = layer.ok_or_else(|| bad("Text ownership was not checked."))?;
                    for r in &rects {
                        if quote(layer, &[*r]).is_empty() {
                            return Err(refused(
                                "unsupported_selection",
                                "Selection does not cover text.",
                            ));
                        }
                    }
                    (rects[0][0], rects[0][1])
                };
                (
                    Shape::Note {
                        at: native_point(document, page, x, y),
                        icon: NoteIcon::Note,
                    },
                    contents,
                    rgb(command, [1.0, 1.0, 0.0])?,
                )
            } else {
                let name = command.get("mark").and_then(Value::as_str).unwrap_or("");
                let mark = match name {
                    "Highlight" => Markup::Highlight,
                    "Underline" => Markup::Underline,
                    "StrikeOut" => Markup::StrikeOut,
                    _ => return Err(bad(format!("{name} is not a mark this tool can draw."))),
                };
                let color = rgb(
                    command,
                    match mark {
                        Markup::Underline => [0.13, 0.45, 0.85],
                        Markup::StrikeOut => [0.85, 0.16, 0.14],
                        _ => crate::capabilities::DEFAULT_MARK_PALETTE[0],
                    },
                )?;
                let quads: Vec<_> = rects
                    .into_iter()
                    .filter(|r| (r[2] - r[0]) >= 0.5 && (r[3] - r[1]) >= 0.5)
                    .map(|r| native_quad(document, page, r))
                    .collect();
                if quads.is_empty() {
                    return Err(bad("That selection is too small to mark."));
                }
                let wanted: f64 = quads
                    .iter()
                    .map(|q| {
                        let r = bounds(q);
                        (r[2] - r[0]) * (r[3] - r[1])
                    })
                    .sum();
                let mut best = None;
                let mut covered = 0.0;
                for (index, object) in entries(document, page)?.iter().enumerate() {
                    let d = dict_for(document, object)?;
                    if d.name(b"Subtype") != Some(name.as_bytes()) {
                        continue;
                    }
                    let c = numbers(document, &d, b"C")?;
                    if c.len() < 3
                        || c.iter()
                            .take(3)
                            .zip(color)
                            .any(|(a, b)| (a - b).abs() > 0.02)
                    {
                        continue;
                    }
                    let old = numbers(document, &d, b"QuadPoints")?;
                    let area: f64 = old
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .flat_map(|a| quads.iter().map(move |b| overlap(bounds(a), bounds(b))))
                        .sum();
                    if area > covered {
                        best = Some(index);
                        covered = area
                    }
                }
                if covered >= 0.6 * wanted
                    && let Some(index) = best
                {
                    return Ok(Self {
                        kind,
                        page: p,
                        action: Action::Delete { index },
                        meta: Meta::default(),
                        author: String::new(),
                    });
                }
                (
                    Shape::TextMarkup { kind: mark, quads },
                    command
                        .get("note")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    color,
                )
            };
            if contents.len() > MAX_TEXT {
                return Err(limit());
            }
            (
                p,
                Action::Add {
                    shape,
                    contents,
                    style: Style {
                        color,
                        opacity: 1.0,
                        width: 1.0,
                        fill: None,
                    },
                },
            )
        };
        Ok(Self {
            kind,
            page,
            action,
            meta: Meta {
                date: Some(chrono::Utc::now().format("D:%Y%m%d%H%M%SZ").to_string()),
                id: format!("native-{}", crate::transaction::random_hex(12)?),
            },
            author: std::env::var("USER").unwrap_or_default(),
        })
    }
}
impl Mutation for AnnotationMutation {
    fn label(&self) -> &str {
        &self.kind
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        checkpoint(control)?;
        let pages = pdfcraft_model::pages(document);
        let page = pages.get(self.page).ok_or_else(missing)?;
        let mut objects = BTreeSet::from([page.obj.num]);
        let old = entries(document, page)?;
        if let Some(Object::Ref(r)) = page.dict.get(b"Annots")
            && matches!(
                document
                    .try_get(r.num)
                    .map(|o| matches!(o.as_ref(), Object::Array(_))),
                Ok(true)
            )
        {
            objects.insert(r.num);
        }
        let mut fields = Map::new();
        let reason = match &self.action {
            Action::Add {
                shape,
                contents,
                style,
            } => {
                let new = NewAnnotation {
                    page: self.page,
                    shape: shape.clone(),
                    style: style.clone(),
                    contents: contents.clone(),
                    author: self.author.clone(),
                };
                let index = pdfcraft_annot::add_annotation(document, &new, &self.meta)
                    .map_err(|e| refused("annotation_edit_refused", &e.to_string()))?;
                if self.kind == "annot.draw" {
                    let page = &pdfcraft_model::pages(document)[self.page];
                    let list = entries(document, page)?;
                    let object = list.get(index).ok_or_else(missing)?;
                    if pdfcraft_fonts::undrawn_mark(&dict_for(document, object)?).is_some() {
                        return Err(refused(
                            "unsupported_drawing_text",
                            "The standard annotation font cannot draw this text.",
                        ));
                    }
                    fields.insert("annotation".into(),json!({"page":self.page,"xref":object.as_ref().ok_or_else(missing)?.num,"kind":shape.subtype()}));
                }
                if self.kind == "annot.note" {
                    let page = &pdfcraft_model::pages(document)[self.page];
                    let list = entries(document, page)?;
                    let xref = list
                        .get(index)
                        .and_then(Object::as_ref)
                        .ok_or_else(missing)?
                        .num;
                    fields.insert(
                        "annotation".into(),
                        json!({"page":self.page,"xref":xref,"kind":"Text"}),
                    );
                }
                if self.kind == "annot.draw" {
                    "Drawing comment added.".to_owned()
                } else if self.kind == "annot.note" {
                    "Note added.".to_owned()
                } else {
                    format!("{} added.", shape.subtype_for_response())
                }
            }
            Action::Update {
                xref,
                contents,
                free_text,
            } => {
                let dict = dict_for(document, &Object::Ref(*xref))?;
                if text(document, &dict, b"Contents")? == *contents {
                    return Ok(None);
                }
                objects.insert(xref.num);
                document
                    .update_dict(*xref, |d| {
                        d.set(b"Contents".to_vec(), PdfString::text(contents));
                        if let Some(date) = &self.meta.date {
                            d.set(b"M".to_vec(), PdfString::text(date));
                        }
                        if *free_text {
                            d.remove(b"RC");
                        }
                    })
                    .map_err(|e| bad(e.to_string()))?;
                if *free_text {
                    // In PDF a null dictionary value is equivalent to an absent
                    // key. The pinned appearance builder tests presence for /CL;
                    // omit null only in its input, then retain the source metadata.
                    let null_callout = dict.get(b"CL") == Some(&Object::Null);
                    if null_callout {
                        document
                            .update_dict(*xref, |d| {
                                d.remove(b"CL");
                            })
                            .map_err(|e| bad(e.to_string()))?;
                    }
                    pdfcraft_annot::set_appearance(document, *xref)
                        .map_err(|e| refused("annotation_edit_refused", &e.to_string()))?;
                    if null_callout {
                        document
                            .update_dict(*xref, |d| d.set(b"CL".to_vec(), Object::Null))
                            .map_err(|e| bad(e.to_string()))?;
                    }
                }
                "Comment saved.".to_owned()
            }
            Action::Change {
                index,
                xref,
                change,
            } => {
                objects.insert(xref.num);
                if let Change::Move(_) = change
                    && let Some(popup) =
                        dict_for(document, &Object::Ref(*xref))?.reference(b"Popup")
                    {
                        objects.insert(popup.num);
                    }
                let result = match change {
                    Change::Move([dx, dy]) => pdfcraft_annot::move_annotation(
                        document, self.page, *index, *dx, *dy, &self.meta,
                    ),
                    Change::Resize(rect) => {
                        pdfcraft_annot::set_rect(document, self.page, *index, *rect, &self.meta)
                    }
                    Change::Style { color, fill, opacity, width } => {
                        let restyled = if color.is_some() || opacity.is_some() || width.is_some() {
                            pdfcraft_annot::set_style(document, self.page, *index, *color, *opacity, *width, None, &self.meta)
                        } else { Ok(()) };
                        restyled.and_then(|()| match fill {
                            Some(fill) => pdfcraft_annot::set_fill(document, self.page, *index, *fill, &self.meta),
                            None => Ok(()),
                        })
                    },
                    Change::Reply(contents) => pdfcraft_annot::add_reply(
                        document,
                        self.page,
                        *index,
                        contents,
                        &self.author,
                        &self.meta,
                    )
                    .map(|_| ()),
                    Change::Review(state) => pdfcraft_annot::set_review_state(
                        document,
                        self.page,
                        *index,
                        *state,
                        &self.author,
                        &self.meta,
                    )
                    .map(|_| ()),
                };
                result.map_err(|e| refused("annotation_edit_refused", &e.to_string()))?;
                let d = dict_for(document, &Object::Ref(*xref))?;
                if pdfcraft_fonts::undrawn_mark(&d).is_some() {
                    return Err(refused(
                        "unsupported_drawing_text",
                        "The annotation font cannot draw this comment faithfully.",
                    ));
                }
                "Comment updated.".to_owned()
            }
            Action::Delete { index } => {
                let kept = without_annotation(document, &old, *index)?;
                if let Some(Object::Ref(r)) = page.dict.get(b"Annots") {
                    document.set(*r, Object::Array(kept));
                } else {
                    document
                        .update_dict(page.obj, |d| {
                            if kept.is_empty() {
                                d.remove(b"Annots");
                            } else {
                                d.set(b"Annots".to_vec(), Object::Array(kept));
                            }
                        })
                        .map_err(|e| bad(e.to_string()))?;
                }
                if self.kind == "annot.mark" {
                    let d = dict_for(document, &old[*index])?;
                    format!(
                        "{} removed.",
                        String::from_utf8_lossy(d.name(b"Subtype").unwrap_or(b"Mark"))
                    )
                } else {
                    "Removed.".to_owned()
                }
            }
        };
        fields.insert("reason".into(), json!(reason));
        checkpoint(control)?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects,
                new_objects: matches!(
                    self.action,
                    Action::Add { .. }
                        | Action::Change { .. }
                        | Action::Update {
                            free_text: true,
                            ..
                        }
                ),
                pages: [self.page].into(),
                ..Default::default()
            },
            fields,
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let a = pdfcraft_model::pages(before);
        let b = pdfcraft_model::pages(after);
        if a.len() != b.len() {
            return Err(failure(
                "annotation_pages",
                "An annotation edit changed the page count.",
            ));
        }
        for p in 0..a.len() {
            let mut old = a[p].dict.clone();
            let mut new = b[p].dict.clone();
            if p == self.page {
                old.remove(b"Annots");
                new.remove(b"Annots");
            } else if entries(before, &a[p])? != entries(after, &b[p])? {
                return Err(failure(
                    "annotation_owner",
                    "An annotation array is shared with another page.",
                ));
            }
            if a[p].obj != b[p].obj
                || (old != new && (p != self.page || !same_dict_as_written(&old, &new)))
            {
                return Err(failure(
                    "annotation_content",
                    "An annotation edit changed page content or geometry.",
                ));
            }
        }
        let old = entries(before, &a[self.page])?;
        let new = entries(after, &b[self.page])?;
        match &self.action {
            Action::Add {
                contents,
                shape,
                style,
            } => {
                if !old.iter().all(|v| new.contains(v)) {
                    return Err(failure(
                        "annotation_identity",
                        "An existing annotation was lost.",
                    ));
                }
                let added: Vec<_> = new.iter().filter(|v| !old.contains(v)).collect();
                let found = added
                    .iter()
                    .filter_map(|v| dict_for(after, v).ok())
                    .filter(comment)
                    .collect::<Vec<_>>();
                if found.len() != 1 || text(after, &found[0], b"Contents")? != *contents {
                    return Err(failure(
                        "annotation_contents",
                        "New annotation contents did not read back exactly.",
                    ));
                }
                if self.kind == "annot.draw" {
                    if new.len() != old.len() + 1 || !new.starts_with(&old) {
                        return Err(failure(
                            "annotation_identity",
                            "Adding a drawing changed existing comment identities or order.",
                        ));
                    }
                    let dict = &found[0];
                    if dict.name(b"Subtype") != Some(shape.subtype().as_bytes()) {
                        return Err(failure(
                            "annotation_shape",
                            "The drawing type did not read back exactly.",
                        ));
                    }
                    let equal = |a: &[f64], b: &[f64]| {
                        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 0.001)
                    };
                    match shape {
                        Shape::Rectangle { rect }
                        | Shape::Oval { rect }
                        | Shape::TextBox { rect, .. }
                        | Shape::Callout { rect, .. }
                        | Shape::Stamp { rect, .. } => {
                            if !equal(&inner_rect(after, dict)?, rect) {
                                return Err(failure(
                                    "annotation_geometry",
                                    "The drawing rectangle did not read back exactly.",
                                ));
                            }
                        }
                        Shape::Line { from, to, .. } => {
                            if !equal(
                                &numbers(after, dict, b"L")?,
                                &[from[0], from[1], to[0], to[1]],
                            ) {
                                return Err(failure(
                                    "annotation_geometry",
                                    "The line endpoints did not read back exactly.",
                                ));
                            }
                        }
                        Shape::Ink { strokes } => {
                            let wanted = Object::Array(
                                strokes
                                    .iter()
                                    .map(|s| {
                                        Object::Array(
                                            s.iter()
                                                .flat_map(|p| p.iter().map(|v| Object::Real(*v)))
                                                .collect(),
                                        )
                                    })
                                    .collect(),
                            );
                            if !moved_points(
                                before,
                                after,
                                &wanted,
                                dict.get(b"InkList").unwrap_or(&Object::Null),
                                [0.0, 0.0],
                                0,
                                &mut 0,
                            )? {
                                return Err(failure(
                                    "annotation_geometry",
                                    "The drawing strokes did not read back exactly.",
                                ));
                            }
                        }
                        _ => {
                            return Err(failure(
                                "annotation_shape",
                                "This drawing type has no verified readback.",
                            ));
                        }
                    }
                    if let Shape::Callout { knee, point, .. } = shape {
                        let line = numbers(after, dict, b"CL")?;
                        if line.len() != 6
                            || !equal(&line[..4], &[point[0], point[1], knee[0], knee[1]])
                        {
                            return Err(failure(
                                "annotation_geometry",
                                "The callout leader did not read back exactly.",
                            ));
                        }
                    }
                    let color = if dict.name(b"Subtype") == Some(b"FreeText") {
                        pdfcraft_annot::appearance::parse_da(dict).0.to_vec()
                    } else {
                        numbers(after, dict, b"C")?
                    };
                    if !equal(&color, &style.color)
                        || (dict.get(b"CA").and_then(Object::as_f64).unwrap_or(1.0) - style.opacity)
                            .abs()
                            > 0.001
                    {
                        return Err(failure(
                            "annotation_style",
                            "The drawing style did not read back exactly.",
                        ));
                    }
                }
            }
            Action::Update {
                xref,
                contents,
                free_text,
            } => {
                if new != old {
                    return Err(failure(
                        "annotation_identity",
                        "Updating a comment changed its page's annotation list.",
                    ));
                }
                let mut expected = dict_for(before, &Object::Ref(*xref))?;
                let mut actual = dict_for(after, &Object::Ref(*xref))?;
                if text(after, &actual, b"Contents")? != *contents {
                    return Err(failure(
                        "annotation_contents",
                        "Comment contents did not read back exactly.",
                    ));
                }
                for key in [b"Contents".as_slice(), b"M"] {
                    expected.remove(key);
                    actual.remove(key);
                }
                if *free_text {
                    for key in [b"AP".as_slice(), b"AS", b"RC"] {
                        expected.remove(key);
                        actual.remove(key);
                    }
                }
                // ISO 32000 treats an explicit null dictionary entry as absent.
                // The writer may omit it while preserving its PDF meaning.
                for dict in [&mut expected, &mut actual] {
                    let keys: Vec<_> = dict
                        .iter()
                        .filter(|(_, v)| matches!(v, Object::Null))
                        .map(|(k, _)| k.clone())
                        .collect();
                    for key in keys {
                        dict.remove(&key);
                    }
                }
                if expected != actual {
                    let keys: Vec<_> = expected
                        .iter()
                        .map(|(k, _)| k)
                        .chain(actual.iter().map(|(k, _)| k))
                        .filter(|k| expected.get(k) != actual.get(k))
                        .map(|k| String::from_utf8_lossy(k).into_owned())
                        .collect();
                    return Err(failure(
                        "annotation_metadata",
                        "Updating a comment changed its source metadata.",
                    )
                    .detail("fields", json!(keys)));
                }
            }
            Action::Change { xref, change, .. } => {
                let appended = matches!(change, Change::Reply(_) | Change::Review(_));
                if (appended && (new.len() != old.len() + 1 || !new.starts_with(&old)))
                    || (!appended && new != old)
                {
                    return Err(failure(
                        "annotation_identity",
                        "Changing a comment changed unrelated annotation identities.",
                    ));
                }
                let mut expected = dict_for(before, &Object::Ref(*xref))?;
                let mut actual = dict_for(after, &Object::Ref(*xref))?;
                let popup = expected.reference(b"Popup");
                for object in &old {
                    if object.as_ref() == Some(*xref)
                        || (matches!(change, Change::Move(_)) && object.as_ref() == popup)
                    {
                        continue;
                    }
                    if dict_for(before, object)? != dict_for(after, object)? {
                        return Err(failure(
                            "annotation_metadata",
                            "An unrelated comment changed.",
                        ));
                    }
                }
                match change {
                    Change::Reply(_) | Change::Review(_) => {
                        let d = dict_for(after, new.last().ok_or_else(missing)?)?;
                        if d.reference(b"IRT") != Some(*xref) {
                            return Err(failure("annotation_reply", "The reply parent changed."));
                        }
                        if let Change::Reply(contents) = change {
                            if text(after, &d, b"Contents")? != *contents {
                                return Err(failure(
                                    "annotation_reply",
                                    "The reply did not read back exactly.",
                                ));
                            }
                        } else if let Change::Review(state) = change
                            && (text(after, &d, b"State")? != state.name()
                                || text(after, &d, b"StateModel")? != "Review")
                            {
                                return Err(failure(
                                    "annotation_review",
                                    "The review state did not read back exactly.",
                                ));
                            }
                    }
                    Change::Move(delta) => {
                        for key in [b"Rect".as_slice(), b"QuadPoints", b"L", b"CL", b"Vertices"] {
                            let old = numbers(before, &expected, key)?;
                            let new = numbers(after, &actual, key)?;
                            if old.len() != new.len()
                                || old
                                    .iter()
                                    .zip(new)
                                    .enumerate()
                                    .any(|(i, (a, b))| (a + delta[i % 2] - b).abs() > 0.001)
                            {
                                return Err(failure(
                                    "annotation_move",
                                    "The comment geometry did not move by the requested amount.",
                                ));
                            }
                            expected.remove(key);
                            actual.remove(key);
                        }
                        if let Some(popup) = popup {
                            let mut old = dict_for(before, &Object::Ref(popup))?;
                            let mut new = dict_for(after, &Object::Ref(popup))?;
                            let a = numbers(before, &old, b"Rect")?;
                            let b = numbers(after, &new, b"Rect")?;
                            if a.len() != b.len()
                                || a.iter()
                                    .zip(b)
                                    .enumerate()
                                    .any(|(i, (a, b))| (a + delta[i % 2] - b).abs() > 0.001)
                            {
                                return Err(failure(
                                    "annotation_move",
                                    "The popup did not follow the comment.",
                                ));
                            }
                            old.remove(b"Rect");
                            new.remove(b"Rect");
                            if old != new && !same_dict_as_written(&old, &new) {
                                return Err(failure(
                                    "annotation_metadata",
                                    "Moving a comment changed its popup metadata.",
                                ));
                            }
                        }
                        if !moved_points(
                            before,
                            after,
                            expected.get(b"InkList").unwrap_or(&Object::Null),
                            actual.get(b"InkList").unwrap_or(&Object::Null),
                            *delta,
                            0,
                            &mut 0,
                        )? {
                            return Err(failure(
                                "annotation_move",
                                "The drawing strokes did not move by the requested amount.",
                            ));
                        }
                        expected.remove(b"InkList");
                        actual.remove(b"InkList");
                    }
                    Change::Resize(rect) => {
                        if inner_rect(after, &actual)?
                            .iter()
                            .zip(rect)
                            .any(|(a, b)| (a - b).abs() > 0.001)
                        {
                            return Err(failure(
                                "annotation_resize",
                                "The resized comment rectangle did not read back exactly.",
                            ));
                        }
                        for key in [b"Rect".as_slice(), b"RD", b"CL", b"InkList", b"AP", b"AS"] {
                            expected.remove(key);
                            actual.remove(key);
                        }
                    }
                    Change::Style { color, fill, opacity, width } => {
                        if let Some(wanted) = fill {
                            let actual_fill = numbers(after, &actual, b"IC")?;
                            let matches = match wanted {
                                Some(rgb) => actual_fill.len() == 3 && actual_fill.iter().zip(rgb).all(|(a, b)| (a - b).abs() <= 0.001),
                                None => actual_fill.is_empty() && actual.get(b"IC").is_none(),
                            };
                            if !matches { return Err(failure("annotation_style", "The interior fill did not read back exactly.")); }
                            expected.remove(b"IC"); actual.remove(b"IC");
                        }
                        if let Some(wanted) = color {
                            let color = if actual.name(b"Subtype") == Some(b"FreeText") {
                                pdfcraft_annot::appearance::parse_da(&actual).0.to_vec()
                            } else {
                                numbers(after, &actual, b"C")?
                            };
                            if color.len() != 3
                                || color.iter().zip(wanted).any(|(a, b)| (a - b).abs() > 0.001)
                            {
                                return Err(failure(
                                    "annotation_style",
                                    "The comment colour did not read back exactly.",
                                ));
                            }
                        }
                        if opacity.is_some_and(|v| {
                            (actual.get(b"CA").and_then(Object::as_f64).unwrap_or(1.0) - v).abs()
                                > 0.001
                        }) {
                            return Err(failure(
                                "annotation_style",
                                "The comment opacity did not read back exactly.",
                            ));
                        }
                        if width.is_some_and(|v| {
                            (actual
                                .get(b"BS")
                                .and_then(Object::as_dict)
                                .and_then(|d| d.get(b"W"))
                                .and_then(Object::as_f64)
                                .unwrap_or(1.0)
                                - v)
                                .abs()
                                > 0.001
                        }) {
                            return Err(failure(
                                "annotation_style",
                                "The comment width did not read back exactly.",
                            ));
                        }
                        for key in [
                            b"C".as_slice(),
                            b"DA",
                            b"CA",
                            b"BS",
                            b"Border",
                            b"AP",
                            b"AS",
                            b"RC",
                            b"Rect",
                            b"RD",
                        ] {
                            expected.remove(key);
                            actual.remove(key);
                        }
                    }
                }
                expected.remove(b"M");
                actual.remove(b"M");
                if expected != actual {
                    return Err(failure(
                        "annotation_metadata",
                        "Changing a comment changed unrelated source metadata.",
                    ));
                }
            }
            Action::Delete { index } => {
                let expected = without_annotation(before, &old, *index)?;
                if new != expected {
                    return Err(failure(
                        "annotation_identity",
                        "The annotation removal did not preserve unrelated comments.",
                    ));
                }
            }
        }
        Ok(())
    }
}
trait ResponseSubtype {
    fn subtype_for_response(&self) -> &str;
}
impl ResponseSubtype for Shape {
    fn subtype_for_response(&self) -> &str {
        match self {
            Shape::TextMarkup {
                kind: Markup::Highlight,
                ..
            } => "Highlight",
            Shape::TextMarkup {
                kind: Markup::Underline,
                ..
            } => "Underline",
            Shape::TextMarkup {
                kind: Markup::StrikeOut,
                ..
            } => "StrikeOut",
            _ => "Text",
        }
    }
}

#[cfg(test)]
mod parity_tests {
    use super::*;

    /// A page with one FreeText annotation whose /DA and extra keys are given.
    fn free_text(da: &str, callout: bool) -> (Document, u32) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., 300.).unwrap();
        let mut annot = Dict::new();
        annot.set(b"Type".to_vec(), Object::name("Annot"));
        annot.set(b"Subtype".to_vec(), Object::name("FreeText"));
        annot.set(b"Rect".to_vec(), Object::Array([20, 20, 120, 60].map(Object::Int).to_vec()));
        annot.set(b"Contents".to_vec(), Object::String(PdfString { bytes: b"old".to_vec(), hex: false }));
        annot.set(b"DA".to_vec(), Object::String(PdfString { bytes: da.as_bytes().to_vec(), hex: false }));
        if callout {
            annot.set(b"CL".to_vec(), Object::Array([20, 20, 5, 5].map(Object::Int).to_vec()));
        }
        let reference = document.add(Object::Dict(annot));
        document.update_dict(page, |d| d.set(b"Annots".to_vec(), Object::Array(vec![Object::Ref(reference)]))).unwrap();
        let bytes = pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        (Document::open(std::sync::Arc::new(bytes)).unwrap(), reference.num)
    }

    fn update(document: &Document, xref: u32, contents: &str) -> Result<(), String> {
        let command = json!({"kind":"annot.update","xref":xref,"contents":contents});
        AnnotationMutation::parse(document, command.as_object().unwrap(), None)
            .map(|_| ())
            .map_err(|e| e.reason.into_owned())
    }

    #[test]
    fn free_text_with_an_unavailable_appearance_adapter_refuses_by_name() {
        let (plain, xref) = free_text("/Helv 12 Tf 0 g", false);
        assert_eq!(update(&plain, xref, "new"), Ok(()));
        for (da, callout, contents) in [
            ("/Helv 12 Tf 0 g", true, "new"),
            ("/Custom 12 Tf 0 g", false, "new"),
            ("/Helv 12 Tf 0 g", false, "nöw"),
        ] {
            let (document, xref) = free_text(da, callout);
            assert_eq!(update(&document, xref, contents), Err("unsupported_annotation_update".to_owned()), "{da} {callout} {contents}");
        }
    }
}
