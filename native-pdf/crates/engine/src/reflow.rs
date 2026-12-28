//! Bounded own-font paragraph reflow using the pinned public block editor.
//! Native page records retain exact source; they do not claim Python Form compatibility.
use crate::fallback::{self, refused};
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND},
};
use pdfcraft_cos::{Dict, Document, Object, Stream};
use pdfcraft_edit::added::Align;
use pdfcraft_edit::text::{BlockStyle, TextBlock, TextLine};
use pdfcraft_model::Page;
use serde_json::{Map, Value, json};
pub(crate) const KEY: &[u8] = b"PDFStudioNativeParagraphs";
const MAX_META: usize = 128 << 10;
const MAX_TEXT: usize = 64 << 10;
const MAX_BLOCKS: usize = 16;
#[path = "reflow_kerned.rs"]
mod kerned;
fn unsupported() -> ErrorBody {
    refused(
        "paragraph_source_unsupported",
        "This paragraph needs a source-aware Form, shaping or custom-layout adapter; nothing was changed.",
    )
}
fn bad(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn check(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn near(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}
fn rect(v: &Value) -> Result<[f64; 4], ErrorBody> {
    let a = v
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(unsupported)?;
    let mut r = [0.; 4];
    for (i, n) in a.iter().enumerate() {
        r[i] = n
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(unsupported)?;
    }
    if r[0] >= r[2] || r[1] >= r[3] {
        return Err(unsupported());
    }
    Ok(r)
}
fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}
/// Row alignment from the rows' displayed extents; `None` when the rows follow no layout we can
/// reproduce (a first-line indent or hanging marker), so the paragraph is refused, not reshaped.
fn classify(rows: &[[f64; 4]], tol: f64) -> Option<Align> {
    let same = |rows: &[[f64; 4]], at: fn(&[f64; 4]) -> f64, tol: f64| {
        rows.iter().all(|r| (at(r) - at(&rows[0])).abs() <= tol)
    };
    let (left, right, centre) = (
        |r: &[f64; 4]| r[0],
        |r: &[f64; 4]| r[2],
        |r: &[f64; 4]| (r[0] + r[2]) / 2.,
    );
    let n = rows.len();
    if n < 2 {
        return Some(Align::Left);
    }
    if same(rows, left, tol) {
        // Justified body rows end together; the last row is free. Two rows cannot tell.
        return Some(if n >= 3 && same(&rows[..n - 1], right, tol) {
            Align::Justify
        } else {
            Align::Left
        });
    }
    if same(rows, right, tol) {
        Some(Align::Right)
    } else if same(rows, centre, 1.0) {
        Some(Align::Center)
    } else {
        None
    }
}
/// Whether written rows keep the alignment: `reference` is the left, right or centre edge.
fn aligned(align: Align, rows: &[[f64; 4]], reference: f64, size: f64) -> bool {
    let tol = (size * 0.2).max(1.);
    let edge = |at: fn(&[f64; 4]) -> f64| rows.iter().all(|r| (at(r) - reference).abs() <= tol);
    match align {
        Align::Right => edge(|r| r[2]),
        Align::Center => edge(|r| (r[0] + r[2]) / 2.),
        _ => edge(|r| r[0]),
    }
}
/// Consecutive baselines step by the leading (uniform) or at least half a type size (mixed).
fn steps_ok(baselines: &[f64], leading: f64, size: f64, mixed: bool) -> bool {
    baselines.windows(2).all(|w| {
        let step = w[0] - w[1];
        if mixed {
            step >= size * 0.5
        } else {
            (step - leading).abs() <= 0.6
        }
    })
}
fn align_name(a: Align) -> &'static str {
    match a {
        Align::Left => "left",
        Align::Center => "center",
        Align::Right => "right",
        Align::Justify => "justify",
    }
}
fn align_of(name: &str) -> Option<Align> {
    [Align::Left, Align::Center, Align::Right, Align::Justify]
        .into_iter()
        .find(|a| align_name(*a) == name)
}
/// Left edge of the text column for a source `frame` that keeps the alignment's reference edge.
fn column_left(align: Align, frame: [f64; 4], width: f64) -> f64 {
    match align {
        Align::Right => frame[2] - width,
        Align::Center => (frame[0] + frame[2]) / 2. - width / 2.,
        _ => frame[0],
    }
}
/// Editing region in user space: the type-size margins the appearance check allows.
fn editor_region(left: f64, width: f64, first: f64, last: f64, size: f64) -> [f64; 4] {
    [
        left - 2.,
        last - size * 0.55,
        left + width + 4.,
        first + size * 1.35,
    ]
}
/// Faces whose source character styles survive a rewrite; compared without subset tags.
fn face(l: &TextLine) -> (String, u64, [u64; 3]) {
    (
        l.base_font
            .rsplit('+')
            .next()
            .unwrap_or(&l.base_font)
            .to_owned(),
        l.size.to_bits(),
        l.color.map(f64::to_bits),
    )
}
fn flat(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
fn page(document: &Document, index: usize) -> Result<Page, ErrorBody> {
    pdfcraft_model::pages(document)
        .into_iter()
        .nth(index)
        .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))
}
/// An id that is the same each time an edit is made on the same page: a prepared edit is made again when it is
/// applied and must give the same bytes. Any edit changes the page's content, so a later one gets another id.
pub(crate) fn stable_id(document: &Document, index: usize, edit: &str, digits: usize) -> Result<String, ErrorBody> {
    let mut bytes = content(document, &page(document, index)?)?;
    bytes.extend_from_slice(format!("\n{index}\n{edit}").as_bytes());
    let mut id = crate::verify::digest(&bytes);
    id.truncate(digits);
    Ok(id)
}
fn content(document: &Document, page: &Page) -> Result<Vec<u8>, ErrorBody> {
    let mut stack = page
        .dict
        .get(b"Contents")
        .cloned()
        .into_iter()
        .collect::<Vec<_>>();
    let mut bytes = Vec::new();
    let mut refs = std::collections::HashSet::new();
    while let Some(v) = stack.pop() {
        if stack.len() > 128 || refs.len() > 128 {
            return Err(unsupported());
        }
        match v {
            Object::Ref(r) => {
                if !refs.insert(r) {
                    return Err(unsupported());
                }
                stack.push((*document.try_get(r.num).map_err(|_| unsupported())?).clone());
            }
            Object::Array(a) if a.len() <= 64 => stack.extend(a.into_iter().rev()),
            Object::Stream(s) => {
                let data = s
                    .decoded_within((2 << 20usize) - bytes.len())
                    .map_err(|_| unsupported())?;
                bytes.extend(data);
                if bytes.len() >= (2 << 20) {
                    return Err(unsupported());
                }
                bytes.push(b'\n');
            }
            _ => return Err(unsupported()),
        }
    }
    Ok(bytes)
}
/// A face whose glyph at the head of a row is a list marker, not a word.
pub(crate) fn symbol_face(base_font: &str) -> bool {
    let name = base_font
        .rsplit('+')
        .next()
        .unwrap_or(base_font)
        .to_ascii_lowercase();
    [
        "dingbats", "symbol", "wingdings", "webdings", "cmsy", "cmmi", "msam", "msbm",
    ]
    .iter()
    .any(|f| name.contains(f))
}
/// Where a line of item text really starts: its first glyph, past any kerning that carries on from
/// the marker drawn before it.
fn left_edge(line: &TextLine) -> f64 {
    line.ink
        .first()
        .map_or(line.rect[0], |r| r[0].max(line.rect[0]))
}
/// List markers: (marker line, first line of the item text beside it). A marker is a bullet, a
/// number or a symbol-face glyph drawn as its own run, in another face than the text, alone at the
/// start of its row, a word space or so before the text and at most half a size above or below it
/// (a raised or scaled marker). Scale and rotation do not matter: a marker is never rewritten. The
/// text is found by position, not by order in the content: a rewritten item is drawn last.
pub(crate) fn marker_pairs(lines: &[TextLine]) -> Vec<(usize, usize)> {
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (k, m) in lines.iter().enumerate() {
        let label = m.text.trim();
        if label.is_empty()
            || label.chars().count() > 8
            || !(crate::text_edit::marker_prefix(&format!("{label} x")).is_some()
                || (symbol_face(&m.base_font)
                    && label.chars().count() <= 2
                    && !label.chars().any(char::is_alphanumeric)))
        {
            continue;
        }
        let beside = |n: &TextLine| (m.baseline()[1] - n.baseline()[1]).abs() <= n.size * 0.5;
        let Some((j, n)) = lines
            .iter()
            .enumerate()
            .filter(|(_, n)| {
                let gap = left_edge(n) - m.rect[2];
                n.font != m.font
                    && !n.text.trim().is_empty()
                    && beside(n)
                    && gap >= n.size * 0.2
                    && gap <= n.size * 4.
            })
            .min_by(|a, b| left_edge(a.1).total_cmp(&left_edge(b.1)))
        else {
            continue;
        };
        // Nothing else on the row starts before the text, so the marker opens its row.
        if pairs.iter().any(|p| p.1 == j || p.0 == j)
            || lines.iter().enumerate().any(|(i, o)| {
                i != k && i != j && beside(o) && o.rect[0] < left_edge(n) - 0.5
            })
        {
            continue;
        }
        pairs.push((k, j));
    }
    pairs
}
/// The block of `lines` in `rows`: text, editor text, spans and box rebuilt the way the pinned
/// grouper builds them. `None` when no row is left.
fn rebuilt(
    like: &TextBlock,
    rows: Vec<Vec<usize>>,
    lines: &[TextLine],
    is_body: &[bool],
) -> Option<TextBlock> {
    let rows: Vec<Vec<usize>> = rows.into_iter().filter(|r| !r.is_empty()).collect();
    let first = &lines[*rows.first()?.first()?];
    let (mut text, mut editor, mut spans, mut rect) = (String::new(), String::new(), vec![], None);
    for (n, row) in rows.iter().enumerate() {
        if n > 0 {
            editor.push('\n');
        }
        let mut row_text = String::new();
        let mut before: Option<&TextLine> = None;
        for &i in row {
            let line = &lines[i];
            if before.is_some_and(|b| {
                !row_text.ends_with(char::is_whitespace)
                    && !line.text.starts_with(char::is_whitespace)
                    && line.rect[0] - b.rect[2] > line.size * 0.12
            }) {
                row_text.push(' ');
                editor.push(' ');
            }
            let start = editor.len();
            editor.push_str(&line.text);
            spans.push((start..editor.len(), i));
            row_text.push_str(&line.text);
            before = Some(line);
            let mut r = line.rect;
            if is_body[i] {
                r[0] = left_edge(line);
            }
            rect = Some(rect.map_or(r, |q| union(q, r)));
        }
        if !text.is_empty() {
            if text.ends_with('-') {
                text.pop();
            } else {
                text.push(' ');
            }
        }
        text.push_str(row_text.trim_matches(|c: char| c.is_whitespace() && c != '\u{3000}'));
    }
    Some(TextBlock {
        text,
        editor_text: editor,
        spans,
        rect: rect?,
        base_font: first.base_font.clone(),
        size: first.size,
        bold: first.bold,
        italic: first.italic,
        color: first.color,
        lines: rows.concat(),
        rows,
        ..like.clone()
    })
}
/// A block that is no paragraph any more: absorbed into another or only a marker.
fn vacate(block: &mut TextBlock) {
    block.lines.clear();
    block.rows.clear();
    block.spans.clear();
    block.text.clear();
    block.editor_text.clear();
    block.rect = [0.; 4];
}
/// Whether `next` carries on the item that `head` begins: at the same left edge, one leading below
/// it, and every row of both at one leading.
fn continues(head: &TextBlock, next: &TextBlock, lines: &[TextLine]) -> bool {
    let (Some(first), Some(row)) = (head.rows.first(), next.rows.first()) else {
        return false;
    };
    let (a, b) = (&lines[first[0]], &lines[row[0]]);
    let baselines = head
        .rows
        .iter()
        .chain(&next.rows)
        .map(|r| lines[r[0]].baseline()[1])
        .collect::<Vec<_>>();
    let step = baselines[0] - baselines[1];
    (b.rect[0] - head.rect[0]).abs() <= 0.6
        && !next.invisible
        && (next.rotation - head.rotation).abs() < 0.01
        && a.size.min(b.size) >= a.size.max(b.size) * 0.4
        && step > a.size.min(b.size) * 0.8
        && step < a.size.max(b.size) * 2.
        && steps_ok(&baselines, step, a.size, false)
}
/// How a page's list-item paragraph relates to its owned marker.
#[derive(Clone, Default)]
struct Item {
    /// The pinned blocks the paragraph is made of, the first one first; empty when it has no marker.
    parts: Vec<usize>,
    /// The pinned block also holds another item's first row, which no rewrite may touch.
    tangled: bool,
    /// The pinned block drew a marker, so a writer that rewrites the whole block would redraw it.
    marked: bool,
}
/// The page's paragraphs. The pinned grouper drops every hyphen at the end of a row; one that belongs to
/// its word stays, or an edit would write "creditdefault".
fn paragraphs(
    document: &Document,
    index: usize,
    lines: &[TextLine],
) -> Result<(Vec<TextBlock>, Vec<Item>), ErrorBody> {
    let (mut blocks, items) = grouped(document, index, lines)?;
    for block in &mut blocks {
        let last = block.editor_text.matches('\n').count();
        if block.editor_text.split('\n').take(last).any(|row| row.trim_end().ends_with('-')) {
            block.text = crate::flow::join_rows(block.editor_text.split('\n'), lines);
        }
    }
    Ok((blocks, items))
}
/// The page's paragraphs with each item's owned marker taken out, and the continuation blocks of an
/// item joined to the block that holds its first row. Pages with no marker are left as the pinned
/// grouper made them.
fn grouped(
    document: &Document,
    index: usize,
    lines: &[TextLine],
) -> Result<(Vec<TextBlock>, Vec<Item>), ErrorBody> {
    let mut blocks =
        pdfcraft_edit::text::text_blocks(document, index).map_err(|_| unsupported())?;
    let mut items = vec![Item::default(); blocks.len()];
    let pairs = marker_pairs(lines);
    if pairs.is_empty() {
        return Ok((blocks, items));
    }
    let mut is_marker = vec![false; lines.len()];
    let mut is_body = vec![false; lines.len()];
    for (m, n) in &pairs {
        is_marker[*m] = true;
        is_body[*n] = true;
    }
    for (block, item) in blocks.iter_mut().zip(&mut items) {
        if block.lines.iter().any(|i| is_marker[*i]) {
            let rows = block
                .rows
                .iter()
                .map(|r| r.iter().copied().filter(|i| !is_marker[*i]).collect())
                .collect();
            match rebuilt(block, rows, lines, &is_body) {
                Some(rest) => *block = rest,
                None => vacate(block),
            }
            item.marked = true;
        }
        item.tangled = block.lines.iter().skip(1).any(|i| is_body[*i]);
    }
    let mut i = 0;
    while i < blocks.len() {
        let head = !items[i].tangled && blocks[i].lines.first().is_some_and(|n| is_body[*n]);
        if !head {
            i += 1;
            continue;
        }
        items[i].parts = vec![i];
        let mut j = i + 1;
        while j < blocks.len()
            && !items[j].tangled
            && blocks[j].lines.first().is_some_and(|n| !is_body[*n])
            && continues(&blocks[i], &blocks[j], lines)
        {
            let rows = [blocks[i].rows.clone(), blocks[j].rows.clone()].concat();
            let Some(joined) = rebuilt(&blocks[i], rows, lines, &is_body) else {
                break;
            };
            blocks[i] = joined;
            vacate(&mut blocks[j]);
            items[i].parts.push(j);
            j += 1;
        }
        i = j;
    }
    Ok((blocks, items))
}
/// The page's source lines, its paragraphs and how each relates to an owned marker.
type Inventory = (Vec<TextLine>, Vec<TextBlock>, Vec<Item>);
fn inventory(
    document: &Document,
    index: usize,
    control: Option<&ExecutionControl>,
) -> Result<Inventory, ErrorBody> {
    check(control)?;
    let p = page(document, index)?;
    crate::text_edit::preflight(document, &p, control)?;
    let lines = crate::text_edit::source_lines(document, index)?;
    let (blocks, owned) = paragraphs(document, index, &lines)?;
    Ok((lines, blocks, owned))
}
/// `block`, or its first rows when only they read as `source`: the pinned grouper joins aligned text standing
/// closely under a paragraph to it, such as the next row of a table once a cell has grown.
fn reading(block: &TextBlock, lines: &[TextLine], source: &str) -> Option<TextBlock> {
    let source = flat(source);
    if flat(&block.text) == source {
        return Some(block.clone());
    }
    let plain = vec![false; lines.len()];
    (1..block.rows.len()).filter_map(|n| rebuilt(block, block.rows[..n].to_vec(), lines, &plain)).find(|b| flat(&b.text) == source)
}
fn matching(
    blocks: &[TextBlock],
    lines: &[TextLine],
    record: &Value,
) -> Result<(usize, TextBlock), ErrorBody> {
    let anchor = record["anchor"]
        .as_array()
        .filter(|a| a.len() == 2)
        .ok_or_else(unsupported)?;
    let x = anchor[0]
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(unsupported)?;
    let y = anchor[1]
        .as_f64()
        .filter(|n| n.is_finite())
        .ok_or_else(unsupported)?;
    let hits = blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            b.lines
                .first()
                .and_then(|i| lines.get(*i))
                .is_some_and(|l| near(l.baseline()[0], x) && near(l.baseline()[1], y))
        })
        .collect::<Vec<_>>();
    let [(i, block)] = hits[..] else {
        return Err(unsupported());
    };
    let own = record["source"].as_str().and_then(|source| reading(block, lines, source));
    Ok((i, own.unwrap_or_else(|| block.clone())))
}
fn records(document: &Document, p: &Page) -> Result<Vec<Value>, ErrorBody> {
    let Some(value) = p.dict.get(KEY) else {
        return Ok(Vec::new());
    };
    let object = document.resolve(value);
    let Object::Stream(stream) = object.as_ref() else {
        return Err(unsupported());
    };
    let data = stream.decoded_within(MAX_META).map_err(|_| unsupported())?;
    let meta: Value = serde_json::from_slice(&data).map_err(|_| unsupported())?;
    let rows = meta["blocks"]
        .as_array()
        .filter(|a| a.len() <= MAX_BLOCKS)
        .ok_or_else(unsupported)?;
    if meta["schema"] != "pdfstudio.native.paragraphs"
        || meta["v"] != 1
        || meta["content_sha256"] != crate::verify::digest(&content(document, p)?)
    {
        return Err(unsupported());
    }
    let mut ids = std::collections::HashSet::new();
    for r in rows {
        let id = r["id"]
            .as_str()
            .filter(|s| {
                s.len() == 13
                    && s.starts_with('b')
                    && s.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
            })
            .ok_or_else(unsupported)?;
        if !ids.insert(id)
            || r["source"]
                .as_str()
                .is_none_or(|s| s.is_empty() || s.len() > MAX_TEXT)
            || r["width"]
                .as_f64()
                .is_none_or(|n| !n.is_finite() || n <= 0.)
            || r["leading"]
                .as_f64()
                .is_none_or(|n| !n.is_finite() || n <= 0.)
            || r.get("indent").is_some_and(|v| {
                v.as_f64()
                    .is_none_or(|n| !n.is_finite() || !(0. ..=14400.).contains(&n))
            })
        {
            return Err(unsupported());
        }
        rect(&r["frame"])?;
        rect(&r["box"])?;
    }
    Ok(rows.clone())
}
/// The page's paragraph records with those anchored in `rows` moved `by`, read before the content changes.
/// `None` when the page has no usable record to keep.
pub(crate) fn moved_records(document: &Document, index: usize, rows: &[[f64; 4]], by: [f64; 2]) -> Option<Vec<Value>> {
    let mut all = records(document, &page(document, index).ok()?).ok().filter(|r| !r.is_empty())?;
    for r in &mut all {
        let Some((x, y)) = r["anchor"][0].as_f64().zip(r["anchor"][1].as_f64()) else { continue };
        if !rows.iter().any(|a| x > a[0] - 1. && x < a[2] + 1. && y > a[1] - 1. && y < a[3] + 1.) {
            continue;
        }
        for key in ["frame", "box", "anchor"] {
            if let Some(values) = r[key].as_array_mut() {
                for (i, v) in values.iter_mut().enumerate() {
                    *v = json!(v.as_f64().unwrap_or(0.) + by[i % 2]);
                }
            }
        }
    }
    Some(all)
}
pub(crate) fn save(document: &mut Document, index: usize, rows: Vec<Value>) -> Result<(), ErrorBody> {
    let p = page(document, index)?;
    let meta = json!({"schema":"pdfstudio.native.paragraphs","v":1,"content_sha256":crate::verify::digest(&content(document,&p)?),"blocks":rows});
    let data = serde_json::to_vec(&meta).map_err(|_| unsupported())?;
    if data.len() > MAX_META {
        return Err(unsupported());
    }
    let reference = document.add(Stream::flate(Dict::new(), &data));
    document
        .update_dict(p.obj, |d| d.set(KEY.to_vec(), Object::Ref(reference)))
        .map_err(|_| unsupported())?;
    Ok(())
}
fn summary(document: &Document, p: &Page, r: &Value) -> Result<Value, ErrorBody> {
    Ok(
        json!({"id":r["id"],"valid":true,"mode":"text","box":crate::overlay::displayed_box(p,document,rect(&r["box"])?)?,"lines":r["lines"]}),
    )
}
pub fn summaries(document: &Document, index: usize) -> Vec<Value> {
    let result = (|| {
        let p = page(document, index)?;
        records(document, &p)?
            .iter()
            .map(|r| summary(document, &p, r))
            .collect::<Result<Vec<_>, ErrorBody>>()
    })();
    result.unwrap_or_else(|_|vec![json!({"id":null,"valid":false,"reason":"The native paragraph source record is unavailable or its content changed."})])
}
pub fn read(document: &Document, index: usize, id: &str, geo: &str) -> Result<Value, ErrorBody> {
    let p = page(document, index)?;
    match records(document, &p).and_then(|rows| {
        rows.into_iter()
            .find(|r| r["id"] == id)
            .ok_or_else(unsupported)
    }) {
        Ok(r) => {
            let mut out = summary(document, &p, &r)?;
            out["source"] = r["source"].clone();
            out["nodes"] = json!([]);
            out["formulas"] = json!([]);
            out["geo"] = json!(geo);
            let align = r["align"].as_str().unwrap_or("left");
            out["layout"] = json!({"width":r["width"],"align":align,"size":r["size"],"lines":r["lines"],"display_align":null});
            Ok(out)
        }
        Err(_) => Ok(
            json!({"id":id,"valid":false,"geo":geo,"reason":"No valid native edited paragraph with this id is on this page."}),
        ),
    }
}
struct Selection {
    index: usize,
    block: TextBlock,
    lines: Vec<TextLine>,
    record: Option<Value>,
    all_records: Vec<Value>,
    /// Source runs differ in face, size or colour; their character styles are preserved.
    mixed: bool,
    align: Align,
    /// The room of a row on its own that is centred or set against the right edge, which it keeps.
    lone: Option<[f64; 2]>,
    kerned: bool,
    indent: f64,
    /// The paragraph is a list item's text; its marker is drawn apart and left untouched.
    marker: bool,
    /// The pinned blocks that make up the paragraph (more than one for an item that continues).
    parts: Vec<usize>,
}
impl Selection {
    /// The width the paragraph was given, or its own; a line on its own may grow as far as the line editor lets it.
    fn width(&self, page: &Page, document: &Document) -> f64 {
        if let Some(width) = self.record.as_ref().and_then(|r| r["width"].as_f64()) {
            return width;
        }
        if let (Some(span), None) = (self.lone, &self.record) {
            return span[1] - span[0];
        }
        let [left, _, right, _] = self.block.rect;
        let reach = match self.block.rows.as_slice() {
            [row] if matches!(self.align, Align::Left) => {
                crate::text_edit::line_limit_in(document, page, &self.lines, &self.lines[row[row.len() - 1]])
            }
            _ => right,
        };
        right.max(reach) - left
    }
}
fn select(
    document: &Document,
    index: usize,
    x: f64,
    y: f64,
    control: Option<&ExecutionControl>,
) -> Result<Selection, ErrorBody> {
    let p = page(document, index)?;
    let (w, h) = p.display_size(document);
    if !x.is_finite() || !y.is_finite() || x < 0. || y < 0. || x > w || y > h {
        return Err(bad("The paragraph point is outside this page."));
    }
    let (lines, blocks, owned) = inventory(document, index, control)?;
    let all_records = records(document, &p)?;
    let hits = blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| {
            !b.rows.is_empty()
                && crate::overlay::displayed_box(&p, document, b.rect)
                .is_ok_and(|r| x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3])
        })
        .collect::<Vec<_>>();
    if hits.len() != 1 {
        return Err(unsupported());
    }
    let (i, b) = hits[0];
    let item = &owned[i];
    let marker = !item.parts.is_empty();
    if item.tangled || (item.marked && !marker) {
        return Err(refused(
            "paragraph_marker_unsupported",
            "A list marker is drawn in the same block as this text, or this item shares its block with another item, so it cannot be rewritten without moving the marker; nothing was changed.",
        ));
    }
    // Rows are rewritten where the first one is drawn, so a clip around that one only would hide the rest.
    let rows = b
        .lines
        .iter()
        .filter_map(|i| lines.get(*i).map(|l| l.rect))
        .collect::<Vec<_>>();
    if !crate::text_edit::share_clips(document, &p, &rows, control)? {
        return Err(refused(
            "paragraph_clip",
            "The lines of this paragraph are drawn in separate clipped areas, so only single lines can be edited.",
        ));
    }
    let first = lines
        .get(*b.lines.first().ok_or_else(unsupported)?)
        .ok_or_else(unsupported)?;
    crate::text_edit::rewritable(document, &p, b.rect, first.size, control)?;
    if b.invisible
        || b.rotation.abs() > 0.01
        || b.lines.len() > 1000
        || b.editor_text.len() > MAX_TEXT
        || b.rows.is_empty()
        || b.lines
            .iter()
            .any(|i| lines.get(*i).is_none_or(|l| !l.decodable))
    {
        return Err(unsupported());
    }
    let mixed = b.lines.iter().any(|i| {
        let l = &lines[*i];
        l.font != first.font
            || !near(l.size, first.size)
            || l.color != first.color
            || l.bold != first.bold
            || l.italic != first.italic
    });
    let kerned = !mixed && kerned::uses_word_gaps(document, &p, first, control);
    if kerned {
        kerned::validate(document, &p, b, &lines, control)?;
    }
    if marker && !kerned {
        // The pinned block writer would redraw the marker with the text; only the kerned writer
        // blanks the paragraph's own rows and leaves the marker's operators alone.
        return Err(refused(
            "paragraph_marker_unsupported",
            "This list item's marker is drawn apart from its text, and only an unstyled pdfTeX-style item can be rewritten without redrawing the marker; nothing was changed.",
        ));
    }
    // Each source face must itself accept its own text; new text inherits its neighbour's face.
    let mut fonts: Vec<&str> = Vec::new();
    for i in &b.lines {
        if !fonts.contains(&lines[*i].font.as_str()) {
            fonts.push(&lines[*i].font);
        }
    }
    for font in fonts {
        let text = b
            .lines
            .iter()
            .filter(|i| lines[**i].font == font)
            .map(|i| lines[*i].text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        fallback::prove(
            document,
            &p,
            font,
            &if kerned { text.replace(' ', "") } else { text },
        )?;
    }
    let mut rows = b
        .rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|i| lines[*i].rect)
                .reduce(union)
                .ok_or_else(unsupported)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // A kerned row that carries on from a marker, or from a bullet that is not text, begins with a
    // kerning gap: the paragraph's column starts at its first glyph.
    let mut block = b.clone();
    if kerned {
        rows[0][0] = left_edge(first);
        block.rect[0] = rows.iter().map(|r| r[0]).fold(f64::MAX, f64::min);
    }
    let indent = if kerned && rows.len() > 1 {
        (rows[0][0] - rows[1][0]).max(0.)
    } else {
        0.
    };
    let mut layout_rows = rows.clone();
    if indent <= first.size * 4. {
        layout_rows[0][0] -= indent;
    }
    let align = classify(&layout_rows, 0.6).ok_or_else(|| {
        refused(
            "paragraph_layout_unsupported",
            "The paragraph rows follow no left, centred, right or justified column (for example a first-line indent or hanging marker); nothing was changed.",
        )
    })?;
    let mut record = None;
    for r in &all_records {
        let (j, own) = matching(&blocks, &lines, r)?;
        if j == i {
            // The pinned writer rewrites its whole block, so the text joined under this paragraph would be lost.
            if own.rows.len() < b.rows.len() {
                return Err(refused(
                    "paragraph_layout_unsupported",
                    "Other text stands closely under this paragraph, so its lines are edited one by one.",
                ));
            }
            record = Some(r.clone());
        }
    }
    // A row on its own, centred or against the right edge on the page, keeps that. The pdfTeX writer
    // only sets rows at the left, so its rows keep today's behaviour.
    let mut lone = None;
    let mut align = align;
    if layout_rows.len() == 1 && record.is_none() && !kerned {
        let row = &b.rows[0];
        let end = row.iter().map(|i| crate::text_edit::visible_end(&lines[*i])).fold(f64::MIN, f64::max);
        let own = &lines[row[row.len() - 1]];
        // A table cell shows its alignment by its column, not by the page's.
        let (anchor, span) = crate::below::cell_anchor(document, &p, &lines, own)
            .unwrap_or_else(|| crate::text_edit::lone_anchor(&lines, own, [layout_rows[0][0], end], p.crop(document)));
        (align, lone) = match anchor {
            crate::text_edit::Anchor::Centre => (Align::Center, Some(span)),
            crate::text_edit::Anchor::Right => (Align::Right, Some(span)),
            crate::text_edit::Anchor::Left => (align, None),
        };
    }
    // A row set in a table cell keeps to the cell.
    if let Some(span) = lone.as_mut()
        && let Some(cell) = crate::below::cell_span(document, &p, layout_rows[0])
    {
        match align {
            Align::Center => {
                let centre = (span[0] + span[1]) / 2.;
                let half = (centre - cell[0]).min(cell[1] - centre).max((layout_rows[0][2] - layout_rows[0][0]) / 2.);
                *span = [centre - half, centre + half];
            }
            _ => span[0] = span[0].max(cell[0]),
        }
    }
    let align = record
        .as_ref()
        .and_then(|r| r["align"].as_str())
        .and_then(align_of)
        .unwrap_or(align);
    if align == Align::Justify && !kerned && mixed {
        // The pinned writer justifies a uniform face with Tw; per-run faces keep each row's source spacing.
        return Err(refused(
            "paragraph_justification_unsupported",
            "This paragraph is justified and cannot be re-justified after a rewrite; nothing was changed.",
        ));
    }
    let indent = record
        .as_ref()
        .and_then(|r| r["indent"].as_f64())
        .unwrap_or(indent);
    if kerned && (!matches!(align, Align::Left | Align::Justify) || indent > first.size * 4.) {
        return Err(unsupported());
    }
    Ok(Selection {
        index: i,
        block,
        lines,
        record,
        all_records,
        mixed,
        align,
        lone,
        kerned,
        indent,
        marker,
        parts: item.parts.clone(),
    })
}
/// The widest word space a justified row may show, in normal spaces (the kerned writer's limit too).
const MAX_STRETCH: f64 = 2.5;
/// How far a justified row's right edge may sit from the measure, in points (as `classify` reads rows).
pub(crate) const JUSTIFY_TOL: f64 = 0.6;
fn too_stretched() -> ErrorBody {
    refused(
        "paragraph_justification_unsupported",
        "Justifying this text would need hyphenation or excessively wide word spaces; nothing was changed.",
    )
}
/// The one rewritten paragraph that starts on `baseline` and reads as `source`.
fn written_block(blocks: &[TextBlock], lines: &[TextLine], baseline: f64, source: &str) -> Option<TextBlock> {
    let mut found = blocks
        .iter()
        .filter(|b| b.lines.first().is_some_and(|i| near(lines[*i].baseline()[1], baseline)))
        .filter_map(|b| reading(b, lines, source));
    found.next().filter(|_| found.next().is_none())
}
impl Selection {
    /// Refuses when justifying `draft` by word spacing would stretch a row's gaps past `MAX_STRETCH`
    /// times a normal space (it would need hyphenation to fit). The probe lays the text out ragged.
    fn check_stretch(
        &self,
        document: &Document,
        page_index: usize,
        draft: &str,
        style: &BlockStyle,
        resource: &str,
    ) -> Result<(), ErrorBody> {
        let mut probe = document.clone();
        let ragged = BlockStyle {
            align: None,
            ..style.clone()
        };
        pdfcraft_edit::text::rewrite_block(
            &mut probe,
            page_index,
            self.index,
            Some(draft),
            &ragged,
        )
        .map_err(|_| unsupported())?;
        let (lines, blocks, _) = inventory(&probe, page_index, None)?;
        let first = &self.lines[self.block.lines[0]];
        let written =
            written_block(&blocks, &lines, first.baseline()[1], draft).ok_or_else(|| {
                failure(
                    "paragraph_readback",
                    "The justification probe could not be identified exactly.",
                )
            })?;
        let p = page(&probe, page_index)?;
        let metrics = fallback::prove(&probe, &p, resource, " ")?;
        let space = metrics.encode(" ").map_or(0., |b| {
            metrics
                .codes(&b)
                .into_iter()
                .map(|(c, _)| metrics.width(c) * first.size)
                .sum::<f64>()
        });
        let width = style.width.unwrap_or(0.);
        for row in &written.rows[..written.rows.len().saturating_sub(1)] {
            let (Some(rect), gaps) = (
                row.iter().map(|i| lines[*i].rect).reduce(union),
                row.iter()
                    .map(|i| lines[*i].text.trim().matches(' ').count())
                    .sum::<usize>(),
            ) else {
                continue;
            };
            if gaps > 0
                && space > 0.
                && space + (width - (rect[2] - rect[0])).max(0.) / gaps as f64 > space * MAX_STRETCH
            {
                return Err(too_stretched());
            }
        }
        Ok(())
    }
    /// Baseline step: the saved one, else the source's first two rows, else the font's own.
    fn leading(&self) -> f64 {
        let first = &self.lines[self.block.lines[0]];
        self.record
            .as_ref()
            .and_then(|r| r["leading"].as_f64())
            .unwrap_or_else(|| match self.block.rows.as_slice() {
                [a, b, ..] => {
                    (self.lines[a[0]].baseline()[1] - self.lines[b[0]].baseline()[1]).abs()
                }
                _ => first.wrap_leading(),
            })
    }
}
/// Whether a row ends although the next row's first word would have fitted on it: a heading, an
/// address or a list entry, which filling the rows again would run together.
fn ends_early(s: &Selection) -> bool {
    let rows = s
        .block
        .rows
        .iter()
        .filter_map(|row| {
            let rect = row.iter().map(|i| s.lines[*i].rect).reduce(union)?;
            let text = row.iter().map(|i| s.lines[*i].text.as_str()).collect::<String>();
            let word = text.split_whitespace().next()?.chars().count();
            let wide = rect[2] - rect[0];
            Some((wide, wide * word as f64 / text.trim().chars().count() as f64))
        })
        .collect::<Vec<_>>();
    let room = rows.iter().map(|r| r.0).fold(0., f64::max);
    let size = s.lines[s.block.lines[0]].size;
    // A first word is measured by its share of the row, so leave a margin of one letter or two.
    rows.windows(2).any(|w| w[0].0 + w[1].1 + size * 1.2 < room)
}
/// Whether a row set in bold throughout meets one that does not go on in bold.
fn joins_heading(s: &Selection) -> bool {
    let rows = s.block.rows.iter().map(|row| {
        let words = row.iter().map(|i| &s.lines[*i]).filter(|l| l.text.chars().any(char::is_alphabetic));
        words.map(|l| l.bold || crate::flow::bold_face(&l.base_font)).collect::<Vec<_>>()
    });
    let rows = rows.filter(|r| !r.is_empty()).collect::<Vec<_>>();
    rows.windows(2).any(|w| {
        w[0].iter().all(|b| *b) && w[1].first() == Some(&false) || w[0].last() == Some(&false) && w[1].iter().all(|b| *b)
    })
}
/// Whether the block joins pieces of one row that belong to two columns.
fn across_columns(
    document: &Document,
    s: &Selection,
    control: Option<&ExecutionControl>,
) -> Result<bool, ErrorBody> {
    let lines = s.block.lines.iter().map(|i| &s.lines[*i]).collect::<Vec<_>>();
    // Only a wide gap inside a row is worth reading the page for.
    let wide = lines.iter().any(|a| {
        lines.iter().any(|b| {
            (a.baseline()[1] - b.baseline()[1]).abs() < a.size * 0.1 && b.rect[0] - a.rect[2] > a.size * 0.6
        })
    });
    let area = lines.iter().fold([f64::MAX, f64::MAX, f64::MIN, f64::MIN], |r, l| {
        [r[0].min(l.rect[0]), r[1].min(l.rect[1]), r[2].max(l.rect[2]), r[3].max(l.rect[3])]
    });
    Ok(wide && crate::flow::crosses_gutter(document, s.index, area, control)?)
}
/// The paragraph at a point read row by row, when the pinned grouper refuses it or sees only a piece of it.
fn by_rows(
    document: &Document,
    index: usize,
    x: f64,
    y: f64,
    control: Option<&ExecutionControl>,
) -> Result<Result<crate::flow::Paragraph, Selection>, ErrorBody> {
    let block = select(document, index, x, y, control);
    check(control)?;
    let block = block.and_then(|s| {
        if s.record.is_none() && s.block.rows.iter().any(|row| {
            crate::flow::dot_leader(&row.iter().map(|i| s.lines[*i].text.as_str()).collect::<String>())
        }) {
            return Err(crate::flow::leader_layout());
        }
        Ok(s)
    });
    if let Ok(s) = &block
        && s.record.is_some()
    {
        return block.map(Err);
    }
    let block = block.and_then(|s| {
        if !s.kerned && ends_early(&s) {
            return Err(refused(
                "paragraph_layout_unsupported",
                "A line here ends early, like a heading or an address, so its lines are edited one by one.",
            ));
        }
        if joins_heading(&s) {
            return Err(refused(
                "paragraph_layout_unsupported",
                "A heading stands right beside this text, so its lines are edited one by one.",
            ));
        }
        if across_columns(document, &s, control)? {
            return Err(refused(
                "paragraph_layout_unsupported",
                "The text here stands in columns side by side, so its lines are edited one by one.",
            ));
        }
        Ok(s)
    });
    match (block, crate::flow::find(document, index, x, y, control)) {
        (_, Err(error)) if error.reason == "paragraph_dot_leader" => Err(error),
        (Ok(s), Ok(rows)) if rows.rows() < s.block.rows.len() && !two_in_one(&s) && !rows.parted && !rows.styled() && !rows.linked() => Ok(Err(s)),
        (block, Ok(mut rows)) => {
            // Only when both read the same words: a list number one of them leaves out would be lost.
            rows.block = !rows.written() && block.is_ok_and(|s| s.block.rows.len() == rows.rows() && squash(&s.block.text) == squash(&rows.text()));
            Ok(Ok(rows))
        }
        (Ok(s), Err(_)) => check(control).map(|()| Err(s)),
        (Err(error), Err(_)) => check(control).and(Err(error)),
    }
}
/// One face is set at one leading, which would close the gap between two paragraphs read as one.
fn two_in_one(s: &Selection) -> bool {
    let steps = s.block.rows.windows(2).map(|w| s.lines[w[0][0]].baseline()[1] - s.lines[w[1][0]].baseline()[1]);
    let (least, most) = steps.fold((f64::MAX, 0_f64), |(a, b), s| (a.min(s), b.max(s)));
    !s.mixed && s.record.is_none() && most > least * 1.4
}
/// A paragraph's words without the spaces and hyphens its line breaks add.
fn squash(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace() && !matches!(c, '-' | '\u{ad}')).collect()
}
/// The block writer's refusals over the word spaces of a filled row.
fn too_loose(error: &ErrorBody) -> bool {
    matches!(&*error.reason, "paragraph_word_spacing" | "paragraph_justification_unsupported")
}
/// A paragraph edit by whichever of the two writers owns the paragraph.
pub enum Rewrite {
    Block(Box<ParagraphMutation>),
    Rows(Box<crate::flow::FlowMutation>),
}
impl Rewrite {
    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        control: Option<&ExecutionControl>,
        offer_fallback: bool,
    ) -> Result<Self, ErrorBody> {
        let at = |key: &str| command.get(key).and_then(Value::as_f64);
        let index = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let format = command.get("format").is_some_and(|f| !f.is_null());
        let mut justified = None;
        if let (Some(index), Some(x), Some(y)) = (index, at("x"), at("y"))
            && let Ok(rows) = by_rows(document, index, x, y, control)?
        {
            let (block, even) = (rows.block, rows.justified_width());
            let edit = crate::flow::FlowMutation::parse(rows, command).map(|m| m.offering(offer_fallback));
            // The block writer cannot set a format: the rows writer's answer, refusal included, stands.
            if format {
                return edit.map(|m| Self::Rows(Box::new(m)));
            }
            // Widening, line breaks and letters the fonts lack are the block writer's work, and so is
            // closing up the spaces when the rows alone would need one more.
            if !block || edit.as_ref().is_ok_and(|m| m.typeable(document) && !m.needs_growth(document)) {
                return edit.map(|m| Self::Rows(Box::new(m)));
            }
            justified = edit.ok().zip(even);
        }
        if format {
            return Err(refused(
                "paragraph_format_unsupported",
                "This paragraph cannot be read as one set of rows, so its alignment, indents and spacing cannot be changed; nothing was changed.",
            ));
        }
        let block = if offer_fallback {
            ParagraphMutation::parse_with_fallback(document, command, control)
        } else {
            ParagraphMutation::parse(document, command, control)
        };
        // The block writer would leave the right edge of justified rows uneven where it does not read them as justified, and
        // past the column where it takes the space behind each row for a part of it.
        if let Some((rows, width)) = justified
            && block.as_ref().is_ok_and(|m| m.target.align != Align::Justify || (m.width - width).abs() > 1.)
        {
            return Ok(Self::Rows(Box::new(rows)));
        }
        // Rows it can only fill until they are too stretched may spread well over the whole paragraph.
        if let (Ok(m), Some(index), Some(x), Some(y)) = (&block, index, at("x"), at("y"))
            && m.target.record.is_none()
            && m.apply(&mut document.clone(), control).is_err_and(|e| too_loose(&e))
            && let Ok(rows) = crate::flow::find(document, index, x, y, control)
            && rows.rows() == m.target.block.rows.len()
            && squash(&rows.text()) == squash(&m.target.block.text)
            && let Ok(edit) = crate::flow::FlowMutation::parse(rows, command)
            && (edit.needs_growth(document) || edit.below_need(document).is_ok())
        {
            return Ok(Self::Rows(Box::new(edit)));
        }
        // Letters the block writer cannot add (rows in several faces) the rows writer may.
        if block.as_ref().is_err_and(|e| e.reason == "missing_glyph" || offer_fallback && e.reason == "fallback_visibly_different")
            && let (Some(index), Some(x), Some(y)) = (index, at("x"), at("y"))
            && let Ok(rows) = crate::flow::find(document, index, x, y, control)
            && let Ok(edit) = crate::flow::FlowMutation::parse(rows, command).map(|m| m.offering(offer_fallback))
            && (edit.needs_growth(document) || edit.below_need(document).is_ok())
        {
            return Ok(Self::Rows(Box::new(edit)));
        }
        // Drawings the block writer has no way to rewrite (forms, shaped or custom layouts) the rows writer may.
        if let (Ok(m), Some(index), Some(x), Some(y)) = (&block, index, at("x"), at("y"))
            && m.target.record.is_none()
            && m.apply(&mut document.clone(), control).is_err_and(|e| e.reason == "paragraph_source_unsupported")
            && let Ok(rows) = crate::flow::find(document, index, x, y, control)
            && squash(&rows.text()) == squash(&m.target.block.text)
            && let Ok(edit) = crate::flow::FlowMutation::parse(rows, command).map(|m| m.offering(offer_fallback))
            && (edit.needs_growth(document) || edit.below_need(document).is_ok())
        {
            return Ok(Self::Rows(Box::new(edit)));
        }
        block.map(|m| Self::Block(Box::new(m)))
    }
    /// The edit of a paragraph drawn by a form, made on the view of its drawing.
    pub(crate) fn in_form(self) -> Self {
        match self {
            Self::Block(m) => Self::Block(Box::new(m.in_form())),
            rows => rows,
        }
    }
    /// The paragraph's space after asks for room below it whether or not anything is overlapped.
    pub(crate) fn forces_room(&self) -> bool {
        matches!(self, Self::Rows(m) if m.forces_room())
    }
    pub fn for_preview(self) -> Self {
        match self {
            Self::Block(m) => Self::Block(Box::new(m.for_preview())),
            Self::Rows(m) => Self::Rows(Box::new(m.for_preview())),
        }
    }
    pub fn old_box(&self, document: &Document) -> Result<[f64; 4], ErrorBody> {
        match self {
            Self::Block(m) => m.old_box(document),
            Self::Rows(m) => m.target.old_box(document),
        }
    }
    /// The row writer for the same edit, which can set the paragraph smaller and closer; `None` where it reads other
    /// rows or words than this writer does, or the edit asks for a format or width of its own.
    pub(crate) fn fitting(&self, document: &Document, command: &Map<String, Value>, control: Option<&ExecutionControl>, offer_fallback: bool) -> Option<crate::flow::FlowMutation> {
        if ["format", "width"].iter().any(|k| command.get(*k).is_some_and(|v| !v.is_null())) {
            return None;
        }
        let at = |key: &str| command.get(key).and_then(Value::as_f64);
        let index = usize::try_from(command.get("page")?.as_u64()?).ok()?;
        let rows = crate::flow::find(document, index, at("x")?, at("y")?, control).ok()?;
        let (count, text) = match self {
            Self::Block(m) => (m.target.block.rows.len(), squash(&m.target.block.text)),
            Self::Rows(m) => (m.target.rows(), squash(&m.target.text())),
        };
        if rows.linked() || rows.is_tail() || rows.rows() != count || squash(&rows.text()) != text {
            return None;
        }
        crate::flow::FlowMutation::parse(rows, command).ok().map(|m| m.offering(offer_fallback))
    }
    /// The rows' boxes in page space; `None` when a list marker is drawn apart from them.
    pub(crate) fn row_boxes(&self) -> Option<Vec<[f64; 4]>> {
        match self {
            Self::Block(m) => (!m.target.marker).then(|| m.target.block.lines.iter().map(|i| m.target.lines[*i].rect).collect()),
            Self::Rows(m) => m.target.row_boxes(),
        }
    }
    fn inner(&self) -> &dyn Mutation {
        match self {
            Self::Block(m) => m.as_ref(),
            Self::Rows(m) => m.as_ref(),
        }
    }
}
impl Mutation for Rewrite {
    fn label(&self) -> &str {
        "text.reflow"
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        self.inner().apply(document, control)
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        self.inner().check(before, after)
    }
}
/// The probe's paragraph: panel text plus the geometry the in-place editor is drawn from.
pub fn describe(
    document: &Document,
    index: usize,
    x: f64,
    y: f64,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let s = match by_rows(document, index, x, y, control)? {
        Ok(rows) => return crate::flow::describe(document, rows),
        Err(block) => block,
    };
    let p = page(document, index)?;
    let first = &s.lines[s.block.lines[0]];
    let width = s.width(&p, document);
    let frame = s
        .record
        .as_ref()
        .map_or(Ok(s.block.rect), |r| rect(&r["frame"]))?;
    let (top, bottom) = (
        first.baseline()[1],
        s.lines[s.block.rows[s.block.rows.len() - 1][0]].baseline()[1],
    );
    // A lone row may grow far to the right; its box is the text, not that room.
    let shown = if s.record.is_none() && s.block.rows.len() == 1 { s.block.rect[2] - s.block.rect[0] } else { width };
    let region = editor_region(
        column_left(s.align, frame, shown),
        shown,
        top,
        bottom,
        first.size,
    );
    let box_ = crate::overlay::displayed_box(&p, document, region)?;
    // The row writer sets paragraph formats; it may read this paragraph even where the block writer edits its text.
    let format = match by_rows(document, index, x, y, control) {
        Ok(Ok(rows)) if s.record.is_none() => rows.format_now(),
        _ => Value::Null,
    };
    Ok(
        json!({"lines":s.block.rows.len(),"text":s.record.as_ref().map_or_else(||json!(s.block.text),|r|r["source"].clone()),"column_width":width,"warnings":[],"leading":s.leading(),"size":first.size,"justified":s.align==Align::Justify,"align":align_name(s.align),"box":box_,"block_id":s.record.as_ref().map(|r|r["id"].clone()),"mode":"text","format":format}),
    )
}
/// Resolve an existing, digest-validated paragraph id to the first displayed run.
pub fn prepare_point(document: &Document, index: usize, id: &str) -> Result<[f64; 2], ErrorBody> {
    let p = page(document, index)?;
    let record = records(document, &p)?
        .into_iter()
        .find(|r| r["id"] == id)
        .ok_or_else(unsupported)?;
    let lines = crate::text_edit::source_lines(document, index)?;
    let (blocks, _) = paragraphs(document, index, &lines)?;
    let (_, block) = matching(&blocks, &lines, &record)?;
    let rect = crate::overlay::displayed_box(&p, document, lines[block.lines[0]].rect)?;
    Ok([(rect[0] + rect[2]) / 2., (rect[1] + rect[3]) / 2.])
}
pub struct ParagraphMutation {
    page: usize,
    target: Selection,
    source: String,
    width: f64,
    grow: bool,
    id: String,
    fallback: Option<fallback::Plan>,
    extension: Option<crate::extend::Extension>,
    force_rewrite: bool,
    /// Drawn by a form, edited on the page-space view of its drawing: the record the writer saves belongs to the
    /// view and is dropped, so the written paragraph is found again by its baseline and text.
    form: bool,
}
impl ParagraphMutation {
    pub(crate) fn in_form(mut self) -> Self {
        self.form = true;
        self
    }
    pub fn old_box(&self, document: &Document) -> Result<[f64; 4], ErrorBody> {
        let p = page(document, self.page)?;
        crate::overlay::displayed_box(&p, document, self.target.block.rect)
    }

    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Self, ErrorBody> {
        Self::parse_inner(document, command, control, false, crate::local_fonts::system)
    }
    pub fn parse_with_fallback(
        document: &Document,
        command: &Map<String, Value>,
        control: Option<&ExecutionControl>,
    ) -> Result<Self, ErrorBody> {
        Self::parse_inner(document, command, control, true, crate::local_fonts::system)
    }
    pub fn for_preview(mut self) -> Self {
        self.force_rewrite = true;
        self
    }
    pub(crate) fn parse_inner<'a>(
        document: &Document,
        command: &Map<String, Value>,
        control: Option<&ExecutionControl>,
        offer_fallback: bool,
        font_entries: impl FnOnce() -> &'a [crate::local_fonts::Entry],
    ) -> Result<Self, ErrorBody> {
        let page = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| bad("Give a valid paragraph page."))?;
        let x = command
            .get("x")
            .and_then(Value::as_f64)
            .ok_or_else(|| bad("Give a finite paragraph point."))?;
        let y = command
            .get("y")
            .and_then(Value::as_f64)
            .ok_or_else(|| bad("Give a finite paragraph point."))?;
        let target = select(document, page, x, y, control)?;
        let p = self::page(document, page)?;
        let first = &target.lines[target.block.lines[0]];
        let source = command
            .get("new_text")
            .and_then(Value::as_str)
            .filter(|s| {
                !s.trim().is_empty()
                    && s.len() <= MAX_TEXT
                    && !s.chars().any(|c| {
                        (c.is_control() && c != '\n') || matches!(c, '\u{2028}' | '\u{2029}')
                    })
            })
            .ok_or_else(|| bad("Give nonempty bounded paragraph text without control characters."))?
            .to_owned();
        let text = source.replace('\n', " ");
        // The kerned writer leaves gaps; this one types its spaces, in each face of the paragraph.
        if !target.kerned && text.trim().contains(' ') {
            for line in &target.block.lines {
                if !fallback::draws_space(document, &p, &target.lines[*line].font)? {
                    return Err(refused(
                        "paragraph_source_unsupported",
                        "The font of this text has no space character, so its words can only be edited line by line.",
                    ));
                }
            }
        }
        if two_in_one(&target) {
            return Err(refused(
                "paragraph_layout_unsupported",
                "Two paragraphs stand close together here, so their lines are edited one by one.",
            ));
        }
        let mut extension = None;
        let fallback = if target.mixed {
            // Mixed faces inherit per character; no single face can be proved or substituted.
            if let Some(error) = fallback::shaping_refusal(&text) {
                return Err(error);
            }
            // A new letter takes the face of the text around the change; one whose outline a face there lost would be blank.
            // A letter the face cannot encode, or gives no width, is the writer's to place.
            let new = text.chars().filter(|c| !c.is_whitespace() && !target.block.text.contains(*c)).collect::<String>();
            let old = target.block.editor_text.replace('\n', " ");
            let same = |a: &mut dyn Iterator<Item = (u8, u8)>| a.take_while(|(a, b)| a == b).count();
            let head = same(&mut old.bytes().zip(text.bytes()));
            let tail = same(&mut old.bytes().rev().zip(text.bytes().rev())).min(old.len() - head);
            let faces = target.block.spans.iter()
                .filter(|(at, _)| at.end + 1 >= head && at.start <= old.len() - tail + 1)
                .map(|(_, line)| target.lines[*line].font.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            if !new.is_empty() {
                for face in faces {
                    let metrics = crate::edit_metrics::Metrics::from_dict(document, &fallback::font_dict(document, &p, face)?);
                    let held = new.chars().filter(|c| metrics.encode(c.encode_utf8(&mut [0; 4])).is_some()).collect::<String>();
                    if let Err(error) = fallback::prove(document, &p, face, &held)
                        && error.reason == "missing_glyph"
                    {
                        return Err(error);
                    }
                }
            }
            None
        } else {
            let required = if target.kerned { text.replace(' ', "") } else { text.clone() };
            match fallback::prove(document, &p, &first.font, &required) {
                Ok(_) => None,
                Err(error) if error.reason == "missing_glyph" => {
                    // A matching installed face that would look different is a typed refusal, but the
                    // whole-paragraph offer below stays available when the caller asked for it.
                    let mut different = None;
                    match crate::extend::Extension::plan_with(document, &p, &first.font, &required, font_entries()) {
                        Err(e) if e.reason == "fallback_visibly_different" => different = Some(e),
                        planned => extension = planned?,
                    }
                    if let Some(plan) = &extension {
                        let mut staged = document.clone();
                        plan.install(&mut staged, &p)?;
                        let widened = self::page(&staged, page)?;
                        fallback::prove(&staged, &widened, &first.font, &required)?;
                        None
                    } else if offer_fallback && !target.kerned {
                        fallback::Plan::for_text(document, &p, &first.font, &text, first.size)?
                    } else {
                        return Err(different.unwrap_or(error));
                    }
                }
                Err(error) => return Err(error),
            }
        };
        let width = match command.get("width") {
            None | Some(Value::Null) => target.width(&p, document),
            Some(value) => value
                .as_f64()
                .ok_or_else(|| bad("Give a numeric paragraph width."))?,
        };
        if command.get("allow_growth").is_some_and(|v| !v.is_boolean()) {
            return Err(bad("Paragraph growth consent must be a boolean."));
        }
        let frame = target
            .record
            .as_ref()
            .map_or(Ok(target.block.rect), |r| rect(&r["frame"]))?;
        let left = column_left(target.align, frame, width);
        // A width the user names stays inside the table cell or column the paragraph stands in.
        if matches!(command.get("width"), Some(v) if !v.is_null())
            && crate::text_edit::column_bound(document, &p, &target.lines, first).is_some_and(|bound| left + width > bound + 2.)
        {
            return Err(refused(
                "paragraph_width_unsupported",
                "The paragraph would reach out of its table cell or column; nothing was changed.",
            ));
        }
        let crop = p.crop(document);
        if !width.is_finite()
            || width < first.size
            || width > 14400.
            || left < crop[0]
            || left + width > crop[2]
        {
            return Err(bad(
                "The paragraph width must be finite, at least its font size, and fit inside the page crop.",
            ));
        }
        let id = match target.record.as_ref().and_then(|r| r["id"].as_str()) {
            Some(id) => id.to_owned(),
            None => format!("b{}", stable_id(document, page, &format!("{:?} {width} {source}", first.baseline()), 12)?),
        };
        Ok(Self {
            page,
            target,
            source,
            width,
            grow: command
                .get("allow_growth")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            id,
            fallback,
            extension,
            force_rewrite: false,
            form: false,
        })
    }
}
fn white_space(
    document: &Document,
    index: usize,
    parts: &[usize],
    region: [f64; 4],
) -> Result<(), ErrorBody> {
    let lines = crate::text_edit::source_lines(document, index)?;
    let (blocks, _) = paragraphs(document, index, &lines)?;
    let selected = blocks.get(parts[0]).ok_or_else(unsupported)?;
    if lines.iter().enumerate().any(|(i, l)| {
        !selected.lines.contains(&i)
            && l.rect[0] < region[2]
            && l.rect[2] > region[0]
            && l.rect[1] < region[3]
            && l.rect[3] > region[1]
    }) {
        return Err(refused(
            "paragraph_obstacle",
            "The paragraph would overlap another text run.",
        ));
    }
    let mut cleared = document.clone();
    // Later blocks first: clearing one changes the numbering after it.
    for block in parts.iter().rev() {
        pdfcraft_edit::text::clear_block(&mut cleared, index, *block).map_err(|_| unsupported())?;
    }
    let p = page(document, index)?;
    let r = crate::overlay::displayed_box(&p, document, region)?;
    // One plain colour behind the cleared text (white paper, a title band) is as safe as white.
    if !crate::flow::one_colour(&crate::flow::raster(&cleared, index)?, r) {
        return Err(refused(
            "paragraph_obstacle",
            "The paragraph would overlap existing text, graphics or a background of more than one colour; nothing was changed.",
        ));
    }
    Ok(())
}
impl Mutation for ParagraphMutation {
    fn label(&self) -> &str {
        "text.reflow"
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        check(control)?;
        let p = page(document, self.page)?;
        let first = &self.target.lines[self.target.block.lines[0]];
        if !self.force_rewrite
            && self.fallback.is_none()
            && self.extension.is_none()
            && self.target.record.as_ref().is_some_and(|r| {
                r["source"] == self.source
                    && r["width"].as_f64().is_some_and(|w| near(w, self.width))
            })
        {
            return Ok(None);
        }
        let leading = self.target.leading();
        if !leading.is_finite() || leading < first.size * 0.5 || leading > first.size * 5. {
            return Err(unsupported());
        }
        if let Some(plan) = &self.extension {
            plan.install(document, &p)?;
        }
        let p = page(document, self.page)?;
        let resource = match &self.fallback {
            Some(plan) => plan.install(document, &p)?,
            None => first.font.clone(),
        };
        let mut frame = self
            .target
            .record
            .as_ref()
            .map_or(Ok(self.target.block.rect), |r| rect(&r["frame"]))?;
        if self.target.kerned && self.target.record.is_none() {
            // The kerned layout is measured with the editor's margins, the source by its glyphs alone:
            // as many rows as before must not read as growth.
            let last = self.target.block.rows.last().ok_or_else(unsupported)?[0];
            frame[1] = frame[1].min(self.target.lines[last].baseline()[1] - first.size * 0.55);
        }
        // The styled-block writer (used when a face is named) keeps each source row's word spacing; only
        // the single-style writer justifies with Tw, so a justified uniform paragraph keeps its own face by default.
        let single =
            self.target.align == Align::Justify && !self.target.kerned && self.fallback.is_none();
        let mut style = BlockStyle {
            // One face for the whole paragraph, unless its runs carry their own.
            resource: (!self.target.mixed && !single).then(|| resource.clone()),
            width: Some(self.width),
            // Mixed rows keep the source baselines and step; their sizes differ per row.
            line_spacing: (!self.target.mixed || self.target.block.rows.len() == 1)
                .then_some(leading / first.size),
            align: (self.target.align != Align::Left).then_some(self.target.align),
            ..Default::default()
        };
        let mut draft = self.source.clone();
        // shortcut: the pinned writer treats plain unchanged text as visual rows; remove this
        // paragraph terminator once it honors explicit text without restoring those soft breaks.
        if draft == self.target.block.text && !single {
            draft.push('\n');
        }
        if self.target.align == Align::Justify && !self.target.kerned {
            self.target
                .check_stretch(document, self.page, &draft, &style, &resource)?;
        }
        let layout = |style: &BlockStyle| {
            pdfcraft_edit::text::text_edit_layout(
                document,
                self.page,
                self.target.index,
                &draft,
                style,
            )
            .map_err(|_| unsupported())?
            .draft_rect
            .ok_or_else(unsupported)
        };
        let refill = if self.target.kerned {
            Some(kerned::layout(
                document,
                &p,
                &self.target,
                &draft,
                frame,
                self.width,
                leading,
                control,
            )?)
        } else {
            None
        };
        let mut region = match &refill {
            Some(refill) => refill.region,
            None => layout(&style)?,
        };
        // Centred and right text keeps its reference edge, not the first run's origin.
        let shift = match self.target.align {
            Align::Right => frame[2] - region[2],
            Align::Center => (frame[0] + frame[2] - region[0] - region[2]) / 2.,
            _ => 0.,
        };
        if shift.abs() > 0.01 {
            style.offset = Some([shift, 0.]);
            region = layout(&style)?;
        }
        if !self.grow && region[1] < frame[1] - 0.5 {
            return Err(refused(
                "paragraph_growth_required",
                "The paragraph needs more height; explicitly allow it to grow taller.",
            ));
        }
        if let Some(stop) = crate::below::probe(frame, region, first.size) {
            return Err(stop);
        }
        let crop = p.crop(document);
        if region[0] < crop[0] || region[1] < crop[1] || region[2] > crop[2] || region[3] > crop[3]
        {
            return Err(refused(
                "paragraph_page_bounds",
                "The paragraph would extend beyond the page crop.",
            ));
        }
        let parts = if self.target.marker {
            self.target.parts.as_slice()
        } else {
            std::slice::from_ref(&self.target.index)
        };
        white_space(document, self.page, parts, region)?;
        if let Some(refill) = &refill {
            kerned::write(document, self.page, &self.target, refill)?;
        } else {
            let edit = pdfcraft_edit::text::rewrite_block(
                document,
                self.page,
                self.target.index,
                Some(&draft),
                &style,
            )
            .map_err(|_| unsupported())?;
            if edit.substituted.is_some() {
                return Err(refused(
                    "source_font_substitution",
                    "The paragraph requested a substitute face; nothing was changed.",
                ));
            }
        }
        let (lines, blocks, _) = inventory(document, self.page, control)?;
        // Centred and right text starts elsewhere after a rewrite, so find it by baseline and text.
        let written = written_block(&blocks, &lines, first.baseline()[1], &self.source)
            .ok_or_else(|| {
                failure(
                    "paragraph_readback",
                    "The rewritten paragraph could not be identified exactly.",
                )
            })?;
        let faces = self
            .target
            .block
            .lines
            .iter()
            .map(|i| face(&self.target.lines[*i]))
            .collect::<Vec<_>>();
        if written.lines.iter().any(|i| {
            let l = &lines[*i];
            if self.target.mixed {
                !faces.contains(&face(l))
            } else {
                l.font != resource || !near(l.size, first.size) || l.color != first.color
            }
        }) {
            return Err(failure(
                "paragraph_readback",
                "The paragraph text or source font did not read back exactly.",
            ));
        }
        let mut rows = written
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(|i| lines[*i].rect)
                    .reduce(union)
                    .ok_or_else(unsupported)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if self.target.kerned {
            rows[0][0] = left_edge(&lines[written.lines[0]]);
        }
        if self.target.kerned {
            rows[0][0] -= self.target.indent;
        }
        // The pinned writers leave a row ragged when it has no gap to stretch, so read the edges back.
        if self.target.align == Align::Justify
            && rows
                .iter()
                .rev()
                .skip(1)
                .any(|r| (r[2] - rows[0][0] - self.width).abs() > JUSTIFY_TOL)
        {
            return Err(too_stretched());
        }
        let reference = match self.target.align {
            Align::Right => frame[2],
            Align::Center => (frame[0] + frame[2]) / 2.,
            _ => rows.first().map_or(0., |r| r[0]),
        };
        let baselines = written
            .rows
            .iter()
            .map(|r| lines[r[0]].baseline()[1])
            .collect::<Vec<_>>();
        if !aligned(self.target.align, &rows, reference, first.size)
            || !steps_ok(&baselines, leading, first.size, self.target.mixed)
        {
            return Err(failure(
                "paragraph_layout",
                "The rewritten paragraph lost its alignment or line spacing.",
            ));
        }
        let record = json!({"id":self.id,"source":self.source,"frame":frame,"box":written.rect,"anchor":lines[written.lines[0]].baseline(),"width":self.width,"leading":leading,"size":first.size,"lines":written.rows.len(),"align":align_name(self.target.align),"mixed":self.target.mixed,"indent":self.target.indent});
        let mut rows = self.target.all_records.clone();
        if let Some(i) = rows.iter().position(|r| r["id"] == self.id) {
            rows[i] = record;
        } else {
            if rows.len() >= MAX_BLOCKS {
                return Err(unsupported());
            }
            rows.push(record);
        }
        save(document, self.page, rows)?;
        check(control)?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects: [p.obj.num].into_iter().collect(),
                new_objects: true,
                pages: [self.page].into_iter().collect(),
                moves_text: true,
                ..Default::default()
            },
            fields: Map::from_iter([
                (
                    "fallback".into(),
                    self.fallback
                        .as_ref()
                        .map_or(Value::Null, fallback::Plan::offer),
                ),
                (
                    "reason".into(),
                    json!(match &self.fallback {
                        Some(plan) => format!("Paragraph reflowed in the explicitly offered {} face.", plan.label()),
                        None => "Paragraph reflowed in its source font.".to_owned(),
                    }),
                ),
                ("block_id".into(), json!(self.id)),
                ("lines".into(), json!(written.rows.len())),
            ]),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let a = page(before, self.page)?;
        let b = page(after, self.page)?;
        let mut ad = a.dict.clone();
        let mut bd = b.dict.clone();
        // The styled block editor always re-inlines /Resources; compare it resolved instead.
        for key in [b"Contents".as_slice(), b"Resources", KEY] {
            ad.remove(key);
            bd.remove(key);
        }
        let preserved = match &self.fallback {
            Some(plan) => plan.resources_preserved(before, &a, after, &b),
            None => match &self.extension {
                Some(plan) => plan.preserved(before, &a, after, &b),
                None => fallback::resource_snapshot(before, &a) == fallback::resource_snapshot(after, &b),
            }
        };
        if !preserved {
            ad.set(b"Resources".to_vec(), Object::Null);
        }
        if !crate::subset_extend::same_dict(ad.clone(), bd.clone()) {
            let keys = ad
                .iter()
                .chain(bd.iter())
                .filter(|(k, _)| ad.get(k) != bd.get(k))
                .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
                .collect::<std::collections::BTreeSet<_>>();
            return Err(failure(
                "paragraph_page_attributes",
                "Paragraph reflow changed unrelated page attributes or font resources.",
            )
            .detail("keys", json!(keys)));
        }
        crate::text_edit::wrappers_kept(before, after, self.page)?;
        let old = crate::text_edit::source_lines(before, self.page)?;
        let new = crate::text_edit::source_lines(after, self.page)?;
        let (blocks, _) = paragraphs(after, self.page, &new)?;
        let (r, written) = if self.form {
            let first = &self.target.lines[self.target.block.lines[0]];
            let written = written_block(&blocks, &new, first.baseline()[1], &self.source).ok_or_else(|| {
                failure("paragraph_readback", "The rewritten paragraph could not be identified exactly.")
            })?;
            (json!({"box": written.rect}), written)
        } else {
            let r = records(after, &b)?
                .into_iter()
                .find(|r| r["id"] == self.id)
                .ok_or_else(unsupported)?;
            if r["source"] != self.source {
                return Err(failure(
                    "paragraph_source",
                    "The exact paragraph source was not retained.",
                ));
            }
            let (_, written) = matching(&blocks, &new, &r)?;
            (r, written)
        };
        if self.fallback.as_ref().is_some_and(|plan| {
            written
                .lines
                .iter()
                .any(|i| !plan.matches_font(after, &b, &new[*i].font))
        }) {
            return Err(failure(
                "paragraph_fallback_font",
                "The staged paragraph does not use its approved fallback program.",
            ));
        }
        let remaining = new
            .iter()
            .enumerate()
            .filter(|(i, _)| !written.lines.contains(i))
            .map(|(_, l)| l)
            .collect::<Vec<_>>();
        let untouched = old
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.target.block.lines.contains(i))
            .map(|(_, l)| l)
            .collect::<Vec<_>>();
        if remaining.len() != untouched.len()
            || remaining
                .iter()
                .zip(untouched)
                .any(|(n, o)| !crate::text_edit::unchanged_line(o, n))
        {
            return Err(failure(
                "paragraph_unrelated_text",
                "Paragraph reflow changed unrelated text.",
            ));
        }
        crate::text_edit::stays_in_clips(before, &a, self.target.block.rect, rect(&r["box"])?)?;
        let region = crate::overlay::displayed_box(
            &a,
            before,
            union(self.target.block.rect, rect(&r["box"])?),
        )?;
        crate::text_edit::pixel_guard(before, after, self.page, region)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Dict, Stream};
    #[test]
    fn paragraph_record_indent_rejects_malformed_values_and_keeps_legacy_records() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dfv-pdf/tests/fixtures/pdftex_paragraph.pdf");
        for (indent, valid) in [
            (None, true),
            (Some(json!(15.)), true),
            (Some(json!(-1.)), false),
            (Some(json!("bad")), false),
            (Some(json!(1e300)), false),
        ] {
            let mut document =
                Document::open(std::sync::Arc::new(std::fs::read(&source).unwrap())).unwrap();
            let mut record = json!({"id":"b0123456789ab","source":"Synthetic source","width":320.,"leading":12.,"frame":[0.,0.,320.,100.],"box":[0.,0.,320.,100.]});
            if let Some(indent) = indent {
                record["indent"] = indent;
            }
            save(&mut document, 0, vec![record]).unwrap();
            assert_eq!(
                records(&document, &page(&document, 0).unwrap()).is_ok(),
                valid
            );
        }
    }
    #[test]
    fn kerned_refill_refuses_outline_and_simulated_bold_rendering() {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dfv-pdf/tests/fixtures/pdftex_paragraph.pdf");
        for (prefix, expected) in [
            (b"1 Tr\n".as_slice(), "text_edit_source_unsupported"),
            (b"2 Tr\n".as_slice(), "paragraph_kerned_source_unsupported"),
        ] {
            let mut document =
                Document::open(std::sync::Arc::new(std::fs::read(&source).unwrap())).unwrap();
            let p = page(&document, 0).unwrap();
            let before =
                Object::Ref(document.add(Object::Stream(Stream::flate(Dict::new(), prefix))));
            let old = p.dict.get(b"Contents").unwrap().clone();
            document
                .update_dict(p.obj, |d| {
                    d.set(b"Contents".to_vec(), Object::Array(vec![before, old]))
                })
                .unwrap();
            let lines = crate::text_edit::source_lines(&document, 0).unwrap();
            let b = crate::overlay::displayed_box(&p, &document, lines[0].rect).unwrap();
            let result = select(&document, 0, (b[0] + b[2]) / 2., (b[1] + b[3]) / 2., None);
            assert_eq!(
                result
                    .map(|_| "accepted".to_owned())
                    .unwrap_or_else(|e| e.reason.into_owned()),
                expected
            );
        }
    }
    /// A 300x300 page of 12 pt Helvetica at 6 pt per character; `body` is the content of the page and
    /// `form` the content of a Form XObject named `Fm` when given.
    fn paragraph_page(body: &str, form: Option<&str>) -> Document {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., 300.).unwrap();
        let mut font = Dict::new();
        font.set(b"Type".to_vec(), Object::name("Font"));
        font.set(b"Subtype".to_vec(), Object::name("Type1"));
        font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
        font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        font.set(b"FirstChar".to_vec(), Object::Int(0));
        font.set(b"LastChar".to_vec(), Object::Int(255));
        font.set(
            b"Widths".to_vec(),
            // No width for `Q`, as in subsets that never used the letter.
            Object::Array((0..256).map(|code| Object::Int(if code == i64::from(b'Q') { 0 } else { 500 })).collect()),
        );
        let mut bold = font.clone();
        bold.set(b"BaseFont".to_vec(), Object::name("Helvetica-Bold"));
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::Dict(font));
        fonts.set(b"F2".to_vec(), Object::Dict(bold));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts.clone()));
        if let Some(form) = form {
            let mut dict = Dict::new();
            dict.set(b"Type".to_vec(), Object::name("XObject"));
            dict.set(b"Subtype".to_vec(), Object::name("Form"));
            dict.set(
                b"BBox".to_vec(),
                Object::Array(vec![
                    Object::Int(0),
                    Object::Int(0),
                    Object::Int(300),
                    Object::Int(300),
                ]),
            );
            let mut inner = Dict::new();
            inner.set(b"Font".to_vec(), Object::Dict(fonts));
            dict.set(b"Resources".to_vec(), Object::Dict(inner));
            let form = document.add(Object::Stream(Stream::from_raw(
                dict,
                form.as_bytes().to_vec(),
            )));
            let mut xobjects = Dict::new();
            xobjects.set(b"Fm".to_vec(), Object::Ref(form));
            resources.set(b"XObject".to_vec(), Object::Dict(xobjects));
        }
        let stream = document.add(Object::Stream(Stream::from_raw(
            Dict::new(),
            body.as_bytes().to_vec(),
        )));
        document
            .update_dict(page, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources));
                d.set(b"Contents".to_vec(), Object::Ref(stream));
            })
            .unwrap();
        let bytes =
            pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default())
                .unwrap();
        Document::open(std::sync::Arc::new(bytes)).unwrap()
    }
    /// Four rows (the last short) of 192 pt: rows two and three reach the first row's width by word spacing.
    const PARAGRAPH: &str = "BT /F1 12 Tf 14 TL 40 250 Td (aaaa bbbb cccc dddd eeee ffff gg) Tj \
        4.8 Tw T* (aaaa bbbb cccc dddd eeee fff) Tj 12 Tw T* (aaaa bbbb cccc dddd eeee) Tj 0 Tw T* (aaaa bbbb) Tj ET";
    fn click(document: &Document) -> (f64, f64) {
        let lines = crate::text_edit::source_lines(document, 0).unwrap();
        let b = crate::overlay::displayed_box(&page(document, 0).unwrap(), document, lines[0].rect)
            .unwrap();
        ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
    }

    #[test]
    fn dot_leaders_keep_table_of_contents_rows_out_of_paragraph_reflow() {
        let document = paragraph_page(
            "BT /F1 12 Tf 14 TL 40 250 Td (First chapter . . . . . 2) Tj \
             T* (Second chapter . . . . . 3) Tj ET",
            None,
        );
        let (x, y) = click(&document);
        assert_eq!(describe(&document, 0, x, y, None).unwrap_err().reason, "paragraph_dot_leader");
        assert!(!crate::flow::dot_leader("An ellipsis ... is normal text."));
    }

    #[test]
    fn spaced_entries_and_coloured_labels_start_separate_paragraphs() {
        let document = paragraph_page(
            "BT /F1 12 Tf 40 250 Td (First separate sentence here.) Tj \
             0 -24 Td 0 0 1 rg (Second label:) Tj 0 g ( body text follows.) Tj \
             0 -24 Td (Third separate sentence here.) Tj ET",
            None,
        );
        let (x, y) = click(&document);
        let paragraph = describe(&document, 0, x, y, None).unwrap();
        assert!(!paragraph["text"].as_str().unwrap().contains("Second label"));
        let regular = paragraph_page(
            "BT /F1 12 Tf 40 250 Td (First separate sentence here today) Tj \
             0 -14 Td 0 0 1 rg (Second label:) Tj 0 g ( body text follows.) Tj \
             0 -14 Td (1. Another separate sentence here) Tj ET",
            None,
        );
        let (x, y) = click(&regular);
        let paragraph = describe(&regular, 0, x, y, None).unwrap();
        assert!(!paragraph["text"].as_str().unwrap().contains("Second label"));
    }

    /// A body row of 36 characters (6 pt each): from x = 42 to 258, so that it is centred on the page.
    const BODY: &str = "aaaa bbbb cccc dddd eeee ffff gggg h";

    /// A page with one row at baseline 250 starting at `x`, and three body rows below it when asked.
    fn lone_page(x: f64, text: &str, body: bool) -> Document {
        let rows = if body { format!("BT /F1 12 Tf 42 100 Td ({BODY}) Tj 0 -14 Td ({BODY}) Tj 0 -14 Td ({BODY}) Tj ET") } else { String::new() };
        paragraph_page(&format!("BT /F1 12 Tf {x} 250 Td ({text}) Tj ET {rows}"), None)
    }

    /// The row at baseline 250: its left edge, right edge and text, read from saved bytes.
    fn lone_row(document: &Document) -> (f64, f64, String) {
        let bytes = pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let reopened = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let lines = crate::text_edit::source_lines(&reopened, 0).unwrap();
        let l = lines.iter().find(|l| (l.baseline()[1] - 250.).abs() < 1.).unwrap();
        (l.rect[0], crate::text_edit::visible_end(l), l.text.trim().to_owned())
    }

    /// Edit the row at baseline 250 to `text` as the viewer does, check it and return the saved result.
    fn edit_lone(document: &Document, text: &str) -> Result<Document, String> {
        let bytes = pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let before = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let lines = crate::text_edit::source_lines(&before, 0).unwrap();
        let line = lines.iter().find(|l| (l.baseline()[1] - 250.).abs() < 1.).unwrap();
        let b = crate::overlay::displayed_box(&page(&before, 0).unwrap(), &before, line.rect).unwrap();
        let command = json!({"page":0,"x":(b[0] + b[2]) / 2.,"y":(b[1] + b[3]) / 2.,"new_text":text,"allow_growth":true});
        let edit = Rewrite::parse(&before, command.as_object().unwrap(), None, false).map_err(|e| e.reason.into_owned())?;
        let mut out = before.clone();
        edit.apply(&mut out, None).map_err(|e| e.reason.into_owned())?;
        let bytes = pdfcraft_cos::write_incremental(&out, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        edit.check(&before, &after).map_err(|e| e.reason.into_owned())?;
        Ok(after)
    }

    #[test]
    fn a_centred_row_on_its_own_grows_and_shrinks_around_its_centre() {
        // The page's centre is kept, by either writer.
        for (start, text, longer, shorter) in [
            ("Title of the page", "Title of the page", "Title of the longer page", "Title of page"),
            ("Big Title", "Big Title", "Big Title Here", "Big"),
            ("May 2026", "May 2026", "September 2026", "2026"),
        ] {
            let width = start.len() as f64 * 6.;
            for body in [false, true] {
                let page = lone_page(150. - width / 2., text, body);
                for new in [longer, shorter] {
                    let out = edit_lone(&page, new).unwrap_or_else(|e| panic!("{new}: {e}"));
                    let (a, b, read) = lone_row(&out);
                    assert_eq!(read, new);
                    assert!(((a + b) / 2. - 150.).abs() < 0.2, "{new}: {a} {b}");
                }
            }
        }
    }

    #[test]
    fn page_rotation_crop_and_user_unit_keep_text_in_source_axes() {
        for rotate in [0, 90, 180, 270] {
            let mut document = lone_page(90., "Title of the page", true);
            let p = page(&document, 0).unwrap();
            document.update_dict(p.obj, |d| {
                d.set(b"Rotate".to_vec(), Object::Int(rotate));
                d.set(b"CropBox".to_vec(), Object::Array([10, 10, 290, 290].into_iter().map(Object::Int).collect()));
                d.set(b"UserUnit".to_vec(), Object::Int(2));
            }).unwrap();
            let out = edit_lone(&document, "Title of the longer page").unwrap_or_else(|e| panic!("rotation {rotate}: {e}"));
            assert_eq!(lone_row(&out).2, "Title of the longer page");
            let p = page(&out, 0).unwrap();
            assert_eq!(p.rotation(&out), rotate);
            assert_eq!(p.crop(&out), [10., 10., 290., 290.]);
            assert_eq!(p.user_unit(&out), 2.);
        }
    }

    #[test]
    fn repeated_edits_of_a_centred_row_do_not_move_its_centre() {
        for (start, texts) in [
            ("Title of the page", ["Title of the longer page", "Title of page", "Title of the much longer page", "Title of", "Title of the page"]),
            ("Big Title", ["Big Title Here", "Big", "Big Title Here Again", "Big Title", "Big Title"]),
        ] {
            let mut page = lone_page(150. - start.len() as f64 * 3., start, true);
            let original = lone_row(&page);
            for text in texts.iter().filter(|t| **t != start || texts[4] != **t) {
                page = edit_lone(&page, text).unwrap_or_else(|e| panic!("{text}: {e}"));
                let (a, b, _) = lone_row(&page);
                assert!(((a + b) / 2. - 150.).abs() < 0.3, "{text}: {a} {b}");
            }
            // Back to the starting text, it stands where it began.
            if lone_row(&page).2 != start {
                page = edit_lone(&page, start).unwrap();
            }
            let (a, b, _) = lone_row(&page);
            assert!((a - original.0).abs() < 0.3 && (b - original.1).abs() < 0.3, "{a} {b} {original:?}");
        }
    }

    #[test]
    fn a_centred_row_does_not_grow_into_text_on_its_left() {
        // A small mark close above-left of the row: the row may take the room that is free, no more.
        let body = format!("BT /F1 12 Tf 42 100 Td ({BODY}) Tj 0 -14 Td ({BODY}) Tj 0 -14 Td ({BODY}) Tj ET");
        let page = paragraph_page(&format!("BT /F1 12 Tf 99 250 Td (Title of the page) Tj ET BT /F1 12 Tf 50 255 Td (xx) Tj ET {body}"), None);
        let out = edit_lone(&page, "Title of the longer page").unwrap();
        assert!(((lone_row(&out).0 + lone_row(&out).1) / 2. - 150.).abs() < 0.2);
        let error = edit_lone(&page, "Title of the much longer pages here").unwrap_err();
        assert!(error.contains("overlap") || error.contains("obstacle") || error.contains("overrun") || error.contains("bounds"), "{error}");
    }

    #[test]
    fn a_row_set_against_the_right_edge_keeps_that_edge() {
        // Ends where the three body rows end (258) and begins well inside them.
        for (text, longer, shorter) in [
            ("Date of the entry", "Date of the longer entry", "Date of entry"),
            ("Date entry", "Date of entry", "Date"),
        ] {
            let page = lone_page(258. - text.len() as f64 * 6., text, true);
            for new in [longer, shorter] {
                let out = edit_lone(&page, new).unwrap_or_else(|e| panic!("{new}: {e}"));
                let (a, b, read) = lone_row(&out);
                assert_eq!(read, new);
                assert!((b - 258.).abs() < 0.2, "{new}: {a} {b}");
            }
        }
    }

    #[test]
    fn left_set_and_unclear_rows_keep_their_left_edge() {
        for (x, text, longer, shorter) in [
            // At the column's margin.
            (42., "Left set row of text", "Left set row of longer text", "Left set row"),
            // Not at the margin, not centred, not at the right edge.
            (70., "Some row of text", "Some row of longer text", "Some row"),
            // A full-width row sits on the page's centre, but starts at the margin.
            (42., BODY, "aaaa bbbb cccc dddd eeee ffff gggg", "aaaa bbbb cccc"),
            // Two words: the block writer.
            (70., "Some row", "Some row longer", "Some"),
        ] {
            let page = lone_page(x, text, true);
            for new in [longer, shorter] {
                let out = edit_lone(&page, new).unwrap_or_else(|e| panic!("{new}: {e}"));
                let (a, _, read) = lone_row(&out);
                assert_eq!(read, new);
                assert!((a - x).abs() < 0.2, "{new}: {a}");
            }
        }
    }

    #[test]
    fn a_row_on_its_own_grows_into_the_empty_space_beside_it() {
        let texts = |body: &str, text: &str| {
            let page = paragraph_page(body, None);
            let (x, y) = click(&page);
            let command = json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true});
            let edit = Rewrite::parse(&page, command.as_object().unwrap(), None, false).unwrap();
            let mut out = page.clone();
            match edit {
                Rewrite::Block(m) => m.apply(&mut out, None),
                Rewrite::Rows(m) => m.apply(&mut out, None),
            }
            .unwrap();
            page_rows(&out).into_iter().map(|r| r.2).collect::<Vec<_>>()
        };
        // Parted from the row below it, so the row writer has it.
        let parted = "BT /F1 12 Tf 40 250 Td (First sentence here.) Tj 0 -24 Td (Other sentence is longer here.) Tj ET";
        assert_eq!(texts(parted, "First sentenceee here."), ["First sentenceee here.", "Other sentence is longer here."]);
        // Two words are too few for that one: the block writer has them.
        assert_eq!(texts("BT /F1 12 Tf 40 250 Td (and therefore) Tj ET", "and thereforeer"), ["and thereforeer"]);
    }

    #[test]
    fn one_paragraph_stays_whole_whatever_paints_its_rows() {
        let text = |body: &str| {
            let document = paragraph_page(body, None);
            let (x, y) = click(&document);
            describe(&document, 0, x, y, None).unwrap()["text"].as_str().unwrap().split_whitespace().collect::<Vec<_>>().join(" ")
        };
        // The same black, set anew for every row by different operators.
        let black = "BT /F1 12 Tf 0 g 40 250 Td (the first row of this text) Tj 0 -14 Td 0 0 0 rg (and a second row of it as) Tj \
            0 -14 Td 0 0 0 1 k (well as the third row here) Tj ET";
        assert_eq!(text(black), "the first row of this text and a second row of it as well as the third row here");
        // A reference whose second row leads to a link in blue.
        let link = "BT /F1 12 Tf 40 250 Td (What is it all about? House,) Tj 0 -14 Td (Accessed at: ) Tj 0 0 1 rg (www.example.org) Tj ET";
        assert_eq!(text(link), "What is it all about? House, Accessed at: www.example.org");
        // A citation at the start of a row, and double spacing with a sentence ending at the edge.
        let cited = "BT /F1 12 Tf 40 250 Td (as shown by some authors) Tj 0 -14 Td ([12] and by many others in) Tj ET";
        assert_eq!(text(cited), "as shown by some authors [12] and by many others in");
        // The same with a wide gap behind the number, as justified text has.
        let wide = "BT /F1 12 Tf 40 250 Td (moves on a scale from 0 to) Tj 0 -14 Td (1.  The test then reads a) Tj ET";
        assert_eq!(text(wide), "moves on a scale from 0 to 1. The test then reads a");
        let next = "BT /F1 12 Tf 40 250 Td (and this question ends now.) Tj 0 -14 Td (2.  The next one is this.) Tj ET";
        assert_eq!(text(next), "and this question ends now.");
        let double = "BT /F1 12 Tf 40 250 Td (the first sentence ends at the edge.) Tj 0 -24 Td (Another begins on this row here) Tj ET";
        assert_eq!(text(double), "the first sentence ends at the edge. Another begins on this row here");
    }

    #[test]
    fn a_word_split_at_the_end_of_a_row_is_read_whole() {
        let document = paragraph_page(
            "BT /F1 12 Tf 40 250 Td (on the utility and resource respec-) Tj 0 -14 Td (tively the first conditions give it) Tj ET",
            None,
        );
        let (x, y) = click(&document);
        let text = crate::flow::find(&document, 0, x, y, None).unwrap().text();
        assert_eq!(text, "on the utility and resource respectively the first conditions give it");
    }

    #[test]
    fn rows_with_a_picture_for_a_bullet_are_entries_of_their_own() {
        let body = |bullets: &str| format!("{bullets} BT /F1 12 Tf 60 250 Td (clearing this market gives two) Tj 0 -14 Td (shares of the first good here) Tj ET");
        let text = |bullets: &str| {
            let document = paragraph_page(&body(bullets), Some("0 0 5 5 re f"));
            let (x, y) = click(&document);
            describe(&document, 0, x, y, None).unwrap()["text"].as_str().unwrap().to_owned()
        };
        assert_eq!(text(""), "clearing this market gives two shares of the first good here");
        assert_eq!(text("q 1 0 0 1 48 251 cm /Fm Do Q q 1 0 0 1 48 237 cm /Fm Do Q"), "clearing this market gives two");
        assert_eq!(text("48 251 m 48 257 l 53 254 l h f 48 237 m 48 243 l 53 240 l h f"), "clearing this market gives two");
        assert_eq!(text("q 1 0 0 1 48 251 cm /Fm Do Q"), "clearing this market gives two shares of the first good here");
    }

    #[test]
    fn a_row_in_another_colour_is_not_joined_to_the_one_above() {
        let document = paragraph_page(
            "BT /F1 12 Tf 40 250 Td (may complete that part here) Tj 0 -14 Td 0 0 1 rg (Remember: the second note) Tj ET",
            None,
        );
        let (x, y) = click(&document);
        assert_eq!(describe(&document, 0, x, y, None).unwrap()["text"], "may complete that part here");
    }

    #[test]
    fn a_displayed_equation_beginning_near_the_text_is_not_joined_to_it() {
        let document = paragraph_page(
            "BT /F1 12 Tf 44 250 Td (Taking the variance we have) Tj -4 -24 Td (V\\(a\\) = V\\(b - c\\) + d) Tj ET",
            None,
        );
        let (x, y) = click(&document);
        let paragraph = describe(&document, 0, x, y, None).unwrap();
        assert_eq!(paragraph["text"], "Taking the variance we have");
    }

    /// Same four rows as `PARAGRAPH`, spaced by TJ adjustments instead of spaces or Tw (pdfTeX style).
    const KERNED: &str = "BT /F1 12 Tf 40 250 Td \
        [(aaaa) -625 (aaaa) -625 (aaaa) -625 (aaaa) -625 (aaaa)] TJ 0 -14 Td \
        [(bbbbb) -833 (bbbbb) -833 (bbbbb) -833 (bbbbb)] TJ 0 -14 Td \
        [(cccc) -625 (cccc) -625 (cccc) -625 (cccc) -625 (cccc)] TJ 0 -14 Td \
        [(dddd) -625 (eeee)] TJ ET";
    /// Untouched text elsewhere on the page.
    const FOOTER: &str = " BT /F1 12 Tf 40 40 Td (footer text) Tj ET";

    /// Rows of the page's source text as `[left, right, text]`, top to bottom, read from the saved bytes.
    fn page_rows(document: &Document) -> Vec<(f64, f64, String)> {
        let bytes =
            pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default())
                .unwrap();
        let reopened = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let mut rows = crate::text_edit::source_lines(&reopened, 0).unwrap();
        rows.sort_by(|a, b| b.baseline()[1].total_cmp(&a.baseline()[1]));
        rows.iter()
            .map(|l| (l.rect[0], l.rect[2], l.text.clone()))
            .collect()
    }

    /// Refill the paragraph under the first row with `text`; the rewritten document or the refusal name.
    fn refill_with(document: &Document, text: &str) -> Result<Document, String> {
        let (x, y) = click(document);
        let command = json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true});
        let mutation = ParagraphMutation::parse(document, command.as_object().unwrap(), None)
            .map_err(|e| e.reason.into_owned())?;
        let mut out = document.clone();
        mutation
            .apply(&mut out, None)
            .map_err(|e| e.reason.into_owned())?;
        Ok(out)
    }

    /// Every row but the last ends within `JUSTIFY_TOL` of `right` and starts at `left`; the last is left-aligned and short.
    fn assert_justified(
        rows: &[(f64, f64, String)],
        left: f64,
        right: f64,
        words: &str,
        last_short: bool,
    ) {
        let paragraph = rows
            .iter()
            .filter(|r| r.0 >= left - 0.01 && r.2 != "footer text")
            .collect::<Vec<_>>();
        assert!(paragraph.len() >= 3, "{rows:?}");
        for r in &paragraph[..paragraph.len() - 1] {
            assert!(
                (r.1 - right).abs() <= JUSTIFY_TOL,
                "{r:?} should end at {right}: {rows:?}"
            );
        }
        for r in &paragraph {
            assert!(
                (r.0 - left).abs() <= 0.01,
                "{r:?} should start at {left}: {rows:?}"
            );
        }
        // (The kerned writer pads its last row's advance to the measure; only the Tw rows show it short.)
        assert!(
            !last_short || paragraph[paragraph.len() - 1].1 < right - 5.,
            "{rows:?}"
        );
        // Read back in order, the rows are the new words and nothing else.
        let read = paragraph
            .iter()
            .map(|r| r.2.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(
            read.split_whitespace().collect::<Vec<_>>(),
            words.split_whitespace().collect::<Vec<_>>()
        );
    }

    const LONGER: &str = "aaaa bbbb cccc dddd eeee ffff ggg aaaa bbbb cccc dddd eeee fff aaaa bbbb cccc dddd eeee aaaa bbbb iiii jjjj kkkk llll mmmm nnnn oooo";
    const SHORTER: &str = "aaaa bbbb cccc dddd eeee ffff ggg hhhh iiii jjjj kkkk llll mmmm nnnn oooo pppp qqqq rrrr ssss tttt";

    #[test]
    fn tw_justified_paragraph_refills_longer_and_shorter_justified_with_a_ragged_last_row() {
        let body = format!("{PARAGRAPH}{FOOTER}");
        let document = paragraph_page(&body, None);
        let before = page_rows(&document);
        let (left, right) = (before[0].0, before[0].1);
        for text in [LONGER, SHORTER] {
            let out = refill_with(&document, text);
            let out = out.unwrap();
            let rows = page_rows(&out);
            assert_justified(&rows, left, right, text, true);
            // The word spacing is set per row (Tw), not by padding the text.
            assert!(rows.iter().all(|r| !r.2.contains("  ")), "{rows:?}");
            // The footer is untouched: same row, same operators.
            assert!(
                rows.iter().any(|r| r.2 == "footer text" && r.0 == 40.),
                "{rows:?}"
            );
            let page_bytes = content(&out, &page(&out, 0).unwrap()).unwrap();
            assert!(
                String::from_utf8_lossy(&page_bytes)
                    .contains("BT /F1 12 Tf 40 40 Td (footer text) Tj ET")
            );
        }
    }

    #[test]
    fn an_unchanged_row_that_kerning_narrowed_does_not_wrap() {
        let body = "BT /F1 12 Tf 40 250 Td [(aaaa) -333 (a) 100 (a) -333 (aaaa) -333 (aaaa) -333 (aaaa)] TJ \
            0 -14 Td [(bbbb) -333 (bbbb)] TJ ET";
        let out = refill_with(&paragraph_page(body, None), "aaaa aa aaaa aaaa aaaa bbbb cccc").unwrap();
        let rows = page_rows(&out);
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].2.split_whitespace().count(), 5, "{rows:?}");
    }

    #[test]
    fn kerned_justified_paragraph_refills_longer_and_shorter_justified_with_tj_gaps() {
        let document = paragraph_page(&format!("{KERNED}{FOOTER}"), None);
        let before = page_rows(&document);
        let (left, right) = (before[0].0, before[0].1);
        for text in [LONGER, SHORTER] {
            let out = refill_with(&document, text).unwrap();
            let rows = page_rows(&out);
            assert_justified(&rows, left, right, text, false);
            let page_bytes =
                String::from_utf8_lossy(&content(&out, &page(&out, 0).unwrap()).unwrap())
                    .into_owned();
            assert!(
                page_bytes.contains("TJ") && page_bytes.contains("(footer text) Tj"),
                "{page_bytes}"
            );
        }
    }

    /// The first word, lengthened, still shares its row: the whole-paragraph spread must not leave it alone
    /// there, short of the margin, to even out the rows under it.
    #[test]
    fn a_justified_row_is_not_left_with_one_word_when_the_next_one_fits() {
        let w = |n: usize, c: &str| c.repeat(n);
        let rows = [
            [w(10, "a"), w(10, "b"), w(3, "c"), w(6, "d")].join(" "),
            [w(8, "e"), w(10, "f"), w(5, "g"), w(5, "h")].join(" "),
            [w(4, "i"), w(2, "j"), w(5, "k"), w(2, "l"), w(3, "m"), w(8, "n")].join(" "),
            w(4, "o"),
        ];
        // Helvetica here is 6 pt a character: each full row is stretched to the first one's 192 pt.
        let body = format!(
            "BT /F1 12 Tf 14 TL 40 250 Td ({}) Tj 2 Tw T* ({}) Tj 3.6 Tw T* ({}) Tj 0 Tw T* ({}) Tj ET",
            rows[0], rows[1], rows[2], rows[3]
        );
        let document = paragraph_page(&body, None);
        let (x, y) = click(&document);
        let text = rows.join(" ").replacen("aaaaaaaaaa", "aaaaaaaaaaaa", 1);
        let command = json!({"new_text": text, "allow_growth": true});
        let target = crate::flow::find(&document, 0, x, y, None).unwrap();
        let edit = crate::flow::FlowMutation::parse(target, command.as_object().unwrap()).unwrap();
        let mut out = document.clone();
        edit.apply(&mut out, None).map_err(|e| e.reason).unwrap();
        let after = page_rows(&out);
        assert!(after[0].2.split_whitespace().count() > 1, "{after:?}");
        assert!((after[0].1 - 232.).abs() <= JUSTIFY_TOL, "{after:?}");
    }

    /// Only a row drawn out to the margin says how far the source spreads its words; one that ends early must
    /// not lift the usual limit.
    #[test]
    fn a_source_row_that_ends_early_does_not_widen_the_allowed_word_space() {
        // Words 4 pt apart fill the 192 pt measure, so the usual limit is 14 pt.
        let full = "aaaaaaaa bbbbbbbbbb cccc dddddddd";
        // The third row is drawn out to the margin with 15 pt word spaces (`find` parts rows spread much further).
        let body = format!(
            "BT /F1 12 Tf 14 TL 40 250 Td -2 Tw ({full}) Tj T* ({full}) Tj 9 Tw T* (eeee ffff gggg hhhhh iiiii) Tj \
             -2 Tw T* ({full}) Tj T* ({full}) Tj 0 Tw T* (aaaa) Tj ET"
        );
        let document = paragraph_page(&body, None);
        let (x, y) = click(&document);
        let mut target = crate::flow::find(&document, 0, x, y, None).unwrap();
        assert!(target.widest_space() > 14.5, "{}", target.widest_space());
        // The same words ending early, as before a forced break, say nothing about its spacing.
        target.end_row_early(2, 100.);
        assert!(target.widest_space() < 14.5, "{}", target.widest_space());
    }

    #[test]
    fn justified_paragraph_that_needs_hyphenation_refuses_by_name_and_changes_nothing() {
        let z = |n: usize| "z".repeat(n);
        let tail = "bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj";
        let cases = [
            // A row of one word (nothing to stretch), or gaps past 2.5 normal spaces: both need hyphenation.
            (
                PARAGRAPH,
                format!("aaaa bbbb cccc dddd eeee ffff {} aa bb cc dd ee ff", z(30)),
                "paragraph_justification_unsupported",
            ),
            (
                PARAGRAPH,
                format!("aaaa {} {tail}", z(25)),
                "paragraph_justification_unsupported",
            ),
            (
                KERNED,
                format!("aa {} {tail}", z(24)),
                "paragraph_justification_unsupported",
            ),
            (
                KERNED,
                format!("aaaa {} {tail}", z(17)),
                "paragraph_word_spacing",
            ),
            (
                KERNED,
                format!("aaaa {} {tail}", z(30)),
                "paragraph_word_overrun",
            ),
        ];
        for (body, text, expected) in cases {
            let document = paragraph_page(body, None);
            let before = document.bytes().to_vec();
            let reason = refill_with(&document, &text)
                .map(|_| "accepted".to_owned())
                .unwrap_or_else(|e| e);
            assert_eq!(reason, expected, "{text}");
            assert_eq!(document.bytes().to_vec(), before);
        }
    }

    #[test]
    fn a_kerned_paragraph_that_keeps_its_rows_needs_no_growth() {
        let mut document = paragraph_page(&format!("{KERNED}{FOOTER}"), None);
        let (x, y) = click(&document);
        let source = page_rows(&document);
        let text = source[..source.len() - 1].iter().map(|r| r.2.as_str()).collect::<Vec<_>>().join(" ");
        let command = json!({"page":0,"x":x,"y":y,"new_text":text.replacen("aaaa", "aaab", 1),"allow_growth":false});
        let edit = Rewrite::parse(&document, command.as_object().unwrap(), None, false).unwrap();
        edit.apply(&mut document, None).map_err(|e| e.reason).unwrap();
        assert_eq!(page_rows(&document).len(), source.len());
    }
    #[test]
    fn a_kerned_paragraph_too_loose_for_a_filled_row_is_spread_by_the_row_writer() {
        let document = paragraph_page(&format!("{KERNED}{FOOTER}"), None);
        let text = format!("aaaa {} bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj", "z".repeat(17));
        assert_eq!(refill_with(&document, &text).err().unwrap(), "paragraph_word_spacing");
        let (x, y) = click(&document);
        let command = json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true});
        let edit = Rewrite::parse(&document, command.as_object().unwrap(), None, false).unwrap();
        assert!(matches!(edit, Rewrite::Rows(_)));
        let mut out = document.clone();
        edit.apply(&mut out, None).unwrap().unwrap();
        let bytes = pdfcraft_cos::write_incremental(&out, &pdfcraft_cos::SaveOptions::default()).unwrap();
        edit.check(&document, &Document::open(std::sync::Arc::new(bytes)).unwrap()).unwrap();
        let (before, after) = (page_rows(&document), page_rows(&out));
        assert_eq!(after.last(), before.last());
        let rows = &after[..after.len() - 1];
        assert_eq!(squash(&rows.iter().map(|r| r.2.as_str()).collect::<String>()), squash(&text));
        for r in &rows[..rows.len() - 1] {
            assert!((r.0 - before[0].0).abs() < 0.1 && (r.1 - before[0].1).abs() < JUSTIFY_TOL, "{after:?}");
        }
        // One word wider than the column is still refused by name.
        let long = json!({"page":0,"x":x,"y":y,"new_text":format!("aaaa {} bbbb cccc", "z".repeat(30)),"allow_growth":true});
        let refused = Rewrite::parse(&document, long.as_object().unwrap(), None, false).and_then(|e| e.apply(&mut document.clone(), None));
        assert_eq!(refused.err().unwrap().reason, "paragraph_word_overrun");
    }

    #[test]
    fn a_letter_a_face_gives_no_width_is_left_to_the_writer() {
        let body = "BT /F1 12 Tf 14 TL 40 250 Td (aaaa bbbb cccc ) Tj /F2 12 Tf (dddd eeee) Tj /F1 12 Tf T* (ffff gggg hhhh iiii) Tj T* (jjjj) Tj ET";
        let document = paragraph_page(body, None);
        let (x, y) = click(&document);
        let text = select(&document, 0, x, y, None).unwrap().block.editor_text.replace('\n', " ");
        // The block writer would take another font for it, which it refuses; the letter itself is not called missing.
        assert_eq!(refill_with(&document, &text.replacen("aaaa", "Qaaa", 1)).err().unwrap(), "source_font_substitution");
    }

    #[test]
    fn mixed_face_justified_paragraph_still_refuses_by_name() {
        let body = "BT /F1 12 Tf 14 TL 40 250 Td (aaaa bbbb cccc ) Tj /F2 12 Tf (dddd eeee ffff gg) Tj \
            /F1 12 Tf 4.8 Tw T* (aaaa bbbb cccc dddd eeee fff) Tj 12 Tw T* (aaaa bbbb cccc dddd eeee) Tj 0 Tw T* (aaaa bbbb) Tj ET";
        let document = paragraph_page(body, None);
        let (x, y) = click(&document);
        let reason = select(&document, 0, x, y, None)
            .map(|_| "accepted".to_owned())
            .unwrap_or_else(|e| e.reason.into_owned());
        assert_eq!(reason, "paragraph_justification_unsupported");
    }

    #[test]
    fn two_paragraphs_read_as_one_are_not_set_at_one_leading() {
        let body = "BT /F1 12 Tf 14 TL 40 250 Td (aaaa bbbb cccc dddd) Tj T* (eeee ffff gggg hhhh) Tj 0 -22 Td (iiii jjjj kkkk llll) Tj T* (mmmm nnnn) Tj ET";
        let document = paragraph_page(body, None);
        let (x, y) = click(&document);
        assert_eq!(select(&document, 0, x, y, None).unwrap().block.rows.len(), 4, "the reader takes both for one");
        let edit = refill_with(&document, "aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii");
        assert_eq!(edit.err().unwrap(), "paragraph_layout_unsupported");
    }
    #[test]
    fn left_aligned_paragraph_refills_as_before() {
        let ragged = paragraph_page(
            &PARAGRAPH.replace("4.8 Tw", "0 Tw").replace("12 Tw", "0 Tw"),
            None,
        );
        let before = page_rows(&ragged);
        let out = refill_with(&ragged, &format!("{LONGER} pppp")).unwrap();
        let rows = page_rows(&out);
        assert_eq!(rows[0].0, before[0].0);
        assert!(
            rows.iter().map(|r| r.1).fold(0., f64::max) <= before[0].1 + 0.6,
            "{rows:?}"
        );
        // Unchanged text is a no-op: the document keeps its bytes.
        let (x, y) = click(&ragged);
        let same = select(&ragged, 0, x, y, None).unwrap().block.text;
        let command = json!({"page":0,"x":x,"y":y,"new_text":same});
        let mut copy = ragged.clone();
        let staged = ParagraphMutation::parse(&ragged, command.as_object().unwrap(), None)
            .unwrap()
            .apply(&mut copy, None);
        assert!(staged.is_ok());
    }

    #[test]
    fn one_plain_colour_behind_the_paragraph_is_as_good_as_white() {
        let ragged = PARAGRAPH.replace("4.8 Tw", "0 Tw").replace("12 Tw", "0 Tw");
        let text = format!("{LONGER} pppp");
        let band = format!("q 0.8 0.9 1 rg 20 100 260 180 re f Q {ragged}");
        assert!(refill_with(&paragraph_page(&band, None), &text).is_ok());
        // A second colour where the new rows go would not move with the text.
        let two = format!("q 0.8 0.9 1 rg 20 100 260 180 re f 1 0.8 0.3 rg 20 178 260 18 re f Q {ragged}");
        assert_eq!(
            refill_with(&paragraph_page(&two, None), &text).unwrap_err(),
            "paragraph_obstacle"
        );
    }

    #[test]
    fn paragraph_drawn_by_a_form_or_not_found_refuses_by_name_and_changes_nothing() {
        let document = paragraph_page("/Fm Do", Some(PARAGRAPH));
        let before = document.bytes().to_vec();
        let reason = |d: &Document, x, y| {
            select(d, 0, x, y, None)
                .map(|_| ())
                .unwrap_err()
                .reason
                .into_owned()
        };
        // Form-drawn text is not read as source text at all.
        assert_eq!(reason(&document, 100., 50.), "paragraph_source_unsupported");
        assert_eq!(document.bytes().to_vec(), before);
        // A point on no source paragraph has nothing to adapt.
        let plain = paragraph_page(PARAGRAPH, None);
        assert_eq!(reason(&plain, 280., 290.), "paragraph_source_unsupported");
    }
    fn markers() -> Document {
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dfv-pdf/tests/fixtures/pdftex_markers.pdf");
        Document::open(std::sync::Arc::new(std::fs::read(source).unwrap())).unwrap()
    }
    /// The middle of the source line that holds `key`, in displayed space.
    fn item_point(document: &Document, index: usize, key: &str) -> (f64, f64) {
        let lines = crate::text_edit::source_lines(document, index).unwrap();
        let line = lines
            .iter()
            .find(|l| l.text.contains(key))
            .unwrap_or_else(|| panic!("no line holds {key:?}"));
        let b = crate::overlay::displayed_box(&page(document, index).unwrap(), document, line.rect).unwrap();
        ((b[0] + b[2]) / 2., (b[1] + b[3]) / 2.)
    }
    fn show_ops(document: &Document) -> Vec<pdfcraft_content::Op> {
        let p = page(document, 0).unwrap();
        crate::text_edit::pieces(document, &p, None).unwrap().parse().ops
    }
    /// pdfTeX list items whose marker is a symbol-face glyph, or scaled and raised: the
    /// item's text is rewritten and its marker run is neither moved, redrawn nor dropped.
    #[test]
    fn owned_list_markers_stay_untouched_when_the_item_text_is_rewritten() {
        // (text of the item's first row, whether its marker joins the paragraph's row)
        for (key, joined) in [
            ("The default bullet", false),
            ("A star marker", true),
            ("A pointing hand from", true),
            ("A scaled and raised", true),
            ("A math-font bullet", true),
        ] {
            let before = markers();
            let (x, y) = item_point(&before, 0, key);
            let target = select(&before, 0, x, y, None).unwrap_or_else(|e| panic!("{key}: {}", e.reason));
            assert_eq!(target.marker, joined, "{key}");
            let text = target.block.text.replace("second line", "line");
            assert_ne!(text, target.block.text, "{key}");
            let command = json!({"page":0,"x":x,"y":y,"new_text":text,"allow_growth":true});
            let mutation = ParagraphMutation::parse(&before, command.as_object().unwrap(), None)
                .unwrap_or_else(|e| panic!("{key}: {}", e.reason));
            let mut after = before.clone();
            mutation.apply(&mut after, None).unwrap_or_else(|e| panic!("{key}: {}", e.reason)).unwrap();
            let bytes = pdfcraft_cos::write_incremental(&after, &pdfcraft_cos::SaveOptions::default()).unwrap();
            let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
            // The staged check reads the document back: every line outside the item, its marker among
            // them, keeps its text, box and face.
            mutation.check(&before, &after).unwrap_or_else(|e| panic!("{key}: {}", e.reason));
            // Operators: the wrapper `q` is new; only the item's own rows were blanked in place.
            let (old, new) = (show_ops(&before), show_ops(&after));
            assert!(new[0].is("q"), "{key}");
            let changed = (0..old.len())
                .filter(|i| old[*i].op != new[i + 1].op || old[*i].operands != new[i + 1].operands)
                .collect::<Vec<_>>();
            assert_eq!(changed.len(), target.block.rows.len(), "{key}: {changed:?}");
            assert!(changed.iter().all(|i| old[*i].is("TJ")), "{key}");
            // The item's first row keeps its column, so the text still hangs beside the marker.
            let (lines, blocks, owned) = inventory(&after, 0, None).unwrap();
            let at = blocks.iter().position(|b| flat(&b.text) == flat(&target.block.text.replace("second line", "line"))).unwrap();
            assert_eq!(!owned[at].parts.is_empty(), joined, "{key}");
            let first = &lines[blocks[at].lines[0]];
            let was = &target.lines[target.block.lines[0]];
            assert!((left_edge(first) - left_edge(was)).abs() < 0.05, "{key}");
        }
    }
    /// A rotated marker makes the whole page refuse by name, so it can never be moved or dropped.
    #[test]
    fn a_page_with_a_rotated_marker_refuses_by_name_and_changes_nothing() {
        let document = markers();
        let before = document.bytes().to_vec();
        let (x, y) = item_point(&document, 1, "A rotated hand");
        let error = select(&document, 1, x, y, None).map(|_| ()).unwrap_err();
        assert_eq!(error.reason, "text_edit_turned_beside");
        assert!(error.message.contains("turned"), "{}", error.message);
        assert_eq!(document.bytes().to_vec(), before);
    }
    /// Helvetica text (`F1`) beside a Symbol-face marker (`F2`), 6 pt per character.
    fn symbol_marker_page(body: &str) -> Document {
        let mut document = paragraph_page(body, None);
        let p = page(&document, 0).unwrap();
        let mut fonts = document
            .resolve(p.dict.get(b"Resources").unwrap())
            .as_dict()
            .unwrap()
            .get(b"Font")
            .and_then(|f| document.resolve(f).as_dict().cloned())
            .unwrap();
        let mut symbol = Dict::new();
        symbol.set(b"Type".to_vec(), Object::name("Font"));
        symbol.set(b"Subtype".to_vec(), Object::name("Type1"));
        symbol.set(b"BaseFont".to_vec(), Object::name("Symbol"));
        let mut encoding = Dict::new();
        encoding.set(b"BaseEncoding".to_vec(), Object::name("WinAnsiEncoding"));
        encoding.set(b"Differences".to_vec(), Object::Array(vec![Object::Int(183), Object::name("bullet")]));
        symbol.set(b"Encoding".to_vec(), Object::Dict(encoding));
        symbol.set(b"FirstChar".to_vec(), Object::Int(0));
        symbol.set(b"LastChar".to_vec(), Object::Int(255));
        symbol.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
        fonts.set(b"F2".to_vec(), Object::Dict(symbol));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        document
            .update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources)))
            .unwrap();
        let bytes = pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        Document::open(std::sync::Arc::new(bytes)).unwrap()
    }
    fn refusal(document: &Document, x: f64, y: f64) -> String {
        select(document, 0, x, y, None)
            .map(|_| "accepted".to_owned())
            .unwrap_or_else(|e| e.reason.into_owned())
    }
    /// A list item in a plain (not pdfTeX-kerned) face is rewritten whole by the pinned block
    /// writer, which would redraw the marker; so is a paragraph that drew the next item's marker.
    #[test]
    fn symbol_markers_beside_plain_text_refuse_by_name_and_change_nothing() {
        const ITEM: &str = "BT /F2 12 Tf 1 0 0 1 40 250 Tm (\\267) Tj ET \
            BT /F1 12 Tf 14 TL 60 250 Td (aaaa bbbb cccc) Tj T* (dddd eeee) Tj ET";
        // A paragraph, then a marker 14 pt under its last row and its item text beside the marker.
        const TANGLED: &str = "BT /F1 12 Tf 14 TL 40 250 Td (aaaa bbbb cccc) Tj T* (dddd eeee) Tj ET \
            BT /F2 12 Tf 1 0 0 1 36 222 Tm (\\267) Tj ET BT /F1 12 Tf 1 0 0 1 56 222 Tm (item text) Tj ET";
        for (body, keys) in [(ITEM, ["aaaa", "dddd"]), (TANGLED, ["aaaa", "item"])] {
            let document = symbol_marker_page(body);
            let before = document.bytes().to_vec();
            for key in keys {
                let (x, y) = item_point(&document, 0, key);
                assert_eq!(refusal(&document, x, y), "paragraph_marker_unsupported", "{body} {key}");
            }
            assert_eq!(document.bytes().to_vec(), before);
        }
    }
    #[test]
    fn a_marker_beside_mixed_text_is_refused_by_name_and_nothing_changes() {
        let document = markers();
        let before = document.bytes().to_vec();
        let (x, y) = item_point(&document, 0, "word makes");
        let error = select(&document, 0, x, y, None).map(|_| ()).unwrap_err();
        assert_eq!(error.reason, "paragraph_marker_unsupported");
        assert_eq!(document.bytes().to_vec(), before);
    }
    fn rows(edges: &[(f64, f64)]) -> Vec<[f64; 4]> {
        edges.iter().map(|(a, b)| [*a, 0., *b, 10.]).collect()
    }
    #[test]
    fn classifies_row_columns() {
        let ragged = rows(&[(40., 300.), (40., 280.), (40., 120.)]);
        assert_eq!(classify(&ragged, 0.6), Some(Align::Left));
        assert_eq!(
            classify(&rows(&[(40., 300.), (40., 300.)]), 0.6),
            Some(Align::Left)
        );
        let body = rows(&[(40., 300.), (40., 300.), (40., 300.), (40., 90.)]);
        assert_eq!(classify(&body, 0.6), Some(Align::Justify));
        assert_eq!(
            classify(&rows(&[(100., 300.), (40., 300.)]), 0.6),
            Some(Align::Right)
        );
        assert_eq!(
            classify(&rows(&[(100., 300.), (40., 360.)]), 0.6),
            Some(Align::Center)
        );
        // A first-line indent or hanging marker follows no supported column.
        assert_eq!(classify(&rows(&[(60., 300.), (40., 290.)]), 0.6), None);
        assert_eq!(classify(&[], 0.6), Some(Align::Left));
    }
    #[test]
    fn column_edges_follow_alignment() {
        let frame = [100., 0., 300., 10.];
        assert_eq!(column_left(Align::Left, frame, 150.), 100.);
        assert_eq!(column_left(Align::Right, frame, 150.), 150.);
        assert_eq!(column_left(Align::Center, frame, 150.), 125.);
        assert_eq!(align_of("center"), Some(Align::Center));
        assert_eq!(align_of("bogus"), None);
    }
    #[test]
    fn editor_region_uses_appearance_margins() {
        let r = editor_region(40., 200., 700., 672., 12.);
        assert_eq!(r, [38., 665.4, 244., 716.2]);
    }
    #[test]
    fn rewritten_rows_must_keep_alignment_and_steps() {
        let right = rows(&[(100., 300.), (140., 300.)]);
        assert!(aligned(Align::Right, &right, 300., 12.));
        assert!(!aligned(Align::Right, &right, 280., 12.));
        let left = rows(&[(40., 300.), (140., 200.)]);
        assert!(!aligned(Align::Left, &left, 40., 12.));
        assert!(aligned(
            Align::Center,
            &rows(&[(100., 300.), (40., 360.)]),
            200.,
            12.
        ));
        assert!(steps_ok(&[700., 685.6, 671.2], 14.4, 12., false));
        assert!(!steps_ok(&[700., 690., 671.2], 14.4, 12., false));
        assert!(steps_ok(&[700., 690., 671.2], 14.4, 12., true));
        assert!(!steps_ok(&[700., 697., 671.2], 14.4, 12., true));
    }

    const ITEM_TEXT: &str = "BT /F1 12 Tf 14 TL 60 250 Td (aaaa bbbb cccc dddd eeee) Tj T* (ffff gggg hhhh iiii jjjj) Tj ET";
    /// The page with a font `F3` added to the resources of `symbol_marker_page`'s Helvetica page.
    fn marker_page(marker: &str, font: Option<(&str, &str)>) -> Document {
        let mut document = symbol_marker_page(&format!("{marker} {ITEM_TEXT}"));
        if let Some((base, sub)) = font {
            let p = page(&document, 0).unwrap();
            let mut fonts = document.resolve(p.dict.get(b"Resources").unwrap()).as_dict().unwrap().get(b"Font").and_then(|f| document.resolve(f).as_dict().cloned()).unwrap();
            let mut f = Dict::new();
            f.set(b"Type".to_vec(), Object::name("Font"));
            f.set(b"Subtype".to_vec(), Object::name(sub));
            f.set(b"BaseFont".to_vec(), Object::name(base));
            f.set(b"FirstChar".to_vec(), Object::Int(0));
            f.set(b"LastChar".to_vec(), Object::Int(255));
            f.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
            fonts.set(b"F3".to_vec(), Object::Dict(f));
            let mut resources = Dict::new();
            resources.set(b"Font".to_vec(), Object::Dict(fonts));
            document.update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
            let bytes = pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default()).unwrap();
            document = Document::open(std::sync::Arc::new(bytes)).unwrap();
        }
        document
    }
    /// The rows rewrite of the item whose first row holds "aaaa": written, reopened and checked.
    fn rewrite(document: &Document, extra: Value) -> Result<Document, ErrorBody> {
        use crate::transaction::Mutation;
        let (x, y) = item_point(document, 0, "aaaa");
        let mut command = json!({"page":0,"x":x,"y":y,"new_text":"aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii","allow_growth":true});
        command.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let Rewrite::Rows(mutation) = Rewrite::parse(document, command.as_object().unwrap(), None, false)? else {
            panic!("the rows writer owns this item");
        };
        let mut out = document.clone();
        mutation.apply(&mut out, None)?;
        let bytes = pdfcraft_cos::write_incremental(&out, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        mutation.check(document, &after)?;
        Ok(after)
    }
    /// Where each show in font `F3` begins (x of its text matrix), and its bytes.
    fn marker_shows(document: &Document) -> Vec<(f64, Vec<u8>)> {
        let (mut font, mut x, mut out) = (Vec::new(), 0., vec![]);
        for op in show_ops(document) {
            match op.op.as_slice() {
                b"Tf" => font = op.name(0).unwrap_or_default().to_vec(),
                b"Tm" => x = op.num(4).unwrap_or(0.),
                b"Tj" | b"TJ" if font == b"F3" => {
                    let bytes = op.operands.iter().flat_map(|o| match o {
                        Object::String(s) => s.bytes.clone(),
                        Object::Array(a) => a.iter().flat_map(|e| if let Object::String(s) = e { s.bytes.clone() } else { vec![] }).collect(),
                        _ => vec![],
                    }).collect::<Vec<u8>>();
                    if !bytes.is_empty() {
                        out.push((x, bytes));
                    }
                }
                _ => {}
            }
        }
        out
    }
    /// A bullet set in its own size (20 pt beside 12 pt text) stays as drawn and moves with its item.
    #[test]
    fn a_marker_of_its_own_size_is_kept_and_moves_with_its_item() {
        let before = marker_page("BT /F2 20 Tf 1 0 0 1 40 250 Tm (\\267) Tj ET", None);
        let edited = rewrite(&before, json!({})).unwrap();
        let lines = crate::text_edit::source_lines(&edited, 0).unwrap();
        let mark = lines.iter().find(|l| l.text == "\u{2022}").expect("the bullet is still drawn");
        assert!((mark.rect[0] - 40.).abs() < 0.1 && (mark.size - 20.).abs() < 0.1, "{:?}", mark.rect);
        // A level moves the marker by the hang, in its own size; the text follows.
        let deeper = rewrite(&before, json!({"format": {"list": {"kind": "bullet", "level": 1}}})).unwrap();
        let lines = crate::text_edit::source_lines(&deeper, 0).unwrap();
        let mark = lines.iter().find(|l| l.text == "\u{2022}").expect("the bullet moved with its item");
        assert!((mark.rect[0] - 58.).abs() < 0.1 && (mark.size - 20.).abs() < 0.1, "{:?}", mark.rect);
        assert!(lines.iter().filter(|l| l.text.starts_with("aaaa") || l.text.starts_with("eeee")).all(|l| (l.rect[0] - 78.).abs() < 0.6));
        // One bullet only: it was not drawn twice.
        assert_eq!(lines.iter().filter(|l| l.text == "\u{2022}").count(), 1);
    }
    /// A symbol the font gives no text for is kept as drawn (font, code, matrix) and moves with its item; a numbered
    /// list replaces it by typing, and the page is left with no stray copy.
    #[test]
    fn a_marker_without_text_is_kept_opaque_and_moves_with_its_item() {
        for (base, sub, code) in [("ZapfDingbats", "Type1", "l"), ("ABCDEF+CMSY10", "Type1", "\\017")] {
            let before = marker_page(&format!("BT /F3 12 Tf 1 0 0 1 40 250 Tm ({code}) Tj ET"), Some((base, sub)));
            let want = marker_shows(&before);
            assert_eq!(want.len(), 1, "{base}");
            let edited = rewrite(&before, json!({})).unwrap();
            assert_eq!(marker_shows(&edited), want, "{base}: a text edit leaves the marker as it was");
            let deeper = rewrite(&before, json!({"format": {"list": {"kind": "bullet", "level": 1}}})).unwrap();
            assert_eq!(marker_shows(&deeper), [(58., want[0].1.clone())], "{base}: moved by the hang, same code");
            let numbered = rewrite(&before, json!({"format": {"list": {"kind": "number"}}})).unwrap();
            assert!(marker_shows(&numbered).is_empty(), "{base}");
            assert!(crate::text_edit::source_lines(&numbered, 0).unwrap().iter().any(|l| l.text.starts_with("1.")), "{base}");
        }
    }
    /// A turned marker stays where it is: the item's text is edited around it, but the item is not moved or renumbered.
    #[test]
    fn a_turned_marker_stays_and_the_item_that_would_move_it_refuses_by_name() {
        let before = marker_page("q 0.866 0.5 -0.5 0.866 40 250 cm BT /F2 12 Tf 0 0 Td (\\267) Tj ET Q", None);
        let edited = rewrite(&before, json!({})).unwrap();
        let ops = |d: &Document| show_ops(d).iter().filter(|o| o.is("cm")).map(|o| format!("{:?}", o.operands)).collect::<Vec<_>>();
        assert_eq!(ops(&edited), ops(&before));
        for format in [json!({"list": {"kind": "bullet", "level": 1}}), json!({"list": {"kind": "number"}}), json!({"left_indent": 30})] {
            let error = rewrite(&before, json!({"format": format})).unwrap_err();
            assert_eq!(error.reason, "list_marker_turned");
        }
        // Turned text that is no marker of this item (it stands beyond the row's end) still refuses by its own name.
        let stray = marker_page("q 0.866 0.5 -0.5 0.866 210 250 cm BT /F2 12 Tf 0 0 Td (\\267) Tj ET Q", None);
        let (x, y) = item_point(&stray, 0, "aaaa");
        assert_eq!(crate::flow::find(&stray, 0, x, y, None).err().map(|e| e.reason.into_owned()).as_deref(), Some("text_edit_turned_beside"));
    }
    /// The user's way in: a click on either row beside a turned marker offers the paragraph.
    #[test]
    fn a_click_beside_a_turned_marker_finds_the_item() {
        let turned = |x: u32| {
            let page = marker_page(&format!("q 0.866 0.5 -0.5 0.866 {x} 250 cm BT /F2 12 Tf 0 0 Td (\\267) Tj ET Q"), None);
            let points = ["aaaa", "ffff"].map(|key| item_point(&page, 0, key));
            let bytes = pdfcraft_cos::write_incremental(&page, &pdfcraft_cos::SaveOptions::default()).unwrap();
            let (_fixture, mut h) = crate::below_tests::session(bytes);
            points.map(|(x, y)| {
                let command = json!({"page": 0, "x": x, "y": y});
                h.sessions.text_read(&h.id, "probe_text", command.as_object().unwrap(), None)
            })
        };
        for probed in turned(40) {
            let probed = probed.unwrap();
            assert!(probed["found"] == true && probed["paragraph"]["text"].as_str().is_some_and(|t| t.starts_with("aaaa")), "{probed}");
        }
        // Beyond the row's end it is no marker: the first row still refuses.
        let [first, _] = turned(210);
        assert_eq!(first.unwrap_err().reason, "text_edit_turned_beside");
    }
    /// A numbered marker in a symbol face cannot be renumbered by typing: refused by name.
    #[test]
    fn a_numbered_marker_in_a_symbol_face_refuses_renumbering() {
        let before = marker_page("BT /F2 12 Tf 1 0 0 1 40 250 Tm (1.) Tj ET", None);
        let error = rewrite(&before, json!({"format": {"list": {"kind": "number", "start": 5}}})).unwrap_err();
        assert_eq!(error.reason, "list_marker_symbol_font");
    }
}
