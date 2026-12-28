//! Source-owned native line editing over the pinned public pdfcraft editor.
//! Every candidate must retain its fonts, unrelated text/objects and pixels
//! outside the selected line. Unsupported source structures refuse explicitly.
use crate::extend::Extension;
use crate::fallback::{self, refused};
use crate::partial::{self, Parts};
use crate::sim_style;
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND, RESOURCE_LIMIT},
};
use pdfcraft_cos::{Dict, Document, Object};
use pdfcraft_edit::text::{BlockStyle, TextLine};
use pdfcraft_model::Page;
use pdfcraft_render::text::PageText;
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

mod char_style;
pub(crate) mod shaped;
pub(crate) mod vertical;
pub use char_style::CharMutation;

pub const KINDS: [&str; 3] = ["text.replace", "text.style", "list.remove_marker"];

/// A `text.style` command that asks for more than colour, bold and italic.
pub fn is_character_style(command: &Map<String, Value>) -> bool {
    command.get("kind").and_then(Value::as_str) == Some("text.style") && char_style::wants(command)
}
const MAX_TEXT: usize = 64 << 10;
const MAX_CONTENT: usize = 2 << 20;
const MAX_LINES: usize = 10_000;
// shortcut: the proof render is one whole-page raster; pages above 8 Mpx (about 2830 pt square) are refused, tile the proof when larger pages must be edited.
const MAX_PIXELS: u64 = 8_000_000;

fn numbered_label(label: &str) -> bool {
    let digits =
        |s: &str, max| !s.is_empty() && s.len() <= max && s.bytes().all(|c| c.is_ascii_digit());
    let atom = |s: &str| {
        digits(s, 4)
            || s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic()
            || !s.is_empty() && s.len() <= 6 && s.chars().all(|c| "ivxlcIVXLC".contains(c))
    };
    if let Some(inner) = label
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| label.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
    {
        return atom(inner.trim());
    }
    let Some(core) = label.strip_suffix(|c| matches!(c, '.' | ')' | ']' | ':')) else {
        return false;
    };
    if atom(core) {
        return true;
    }
    let parts = core.split('.').collect::<Vec<_>>();
    (2..=4).contains(&parts.len()) && digits(parts[0], 4) && parts[1..].iter().all(|p| digits(p, 3))
}

/// The reference's inline-marker rule.
pub(crate) fn marker_prefix(text: &str) -> Option<(usize, &str, &'static str)> {
    let (head, rest) = text.trim_start().split_once(' ')?;
    let rest = rest.trim_start();
    if rest.trim().is_empty() || head.chars().count() > 8 {
        return None;
    }
    let bullet = head.chars().count() == 1 && "•◦‣▪▫●○·∙◾◽►▻➢➤✓✔–—-*".contains(head);
    let kind = if bullet {
        "bullet"
    } else if numbered_label(head) {
        "number"
    } else {
        return None;
    };
    Some((text.len() - rest.len(), head, kind))
}

fn inline_marker(
    document: &Document,
    page: &Page,
    line: &TextLine,
    control: Option<&ExecutionControl>,
) -> Result<Option<(usize, String, &'static str)>, ErrorBody> {
    checkpoint(control)?;
    let found = (|| {
        let (end, label, kind) = marker_prefix(&line.text)?;
        let site = sim_style::locate(document, page, line, control).ok()?;
        Parts::new(document, page, line, &site, false).ok()?;
        Some((end, label.to_owned(), kind))
    })();
    checkpoint(control)?;
    Ok(found)
}

// shortcut: separately drawn markers require adjacent unscaled upright runs; broaden transforms only with ownership evidence.
fn marker_at(
    document: &Document,
    page: &Page,
    lines: &[TextLine],
    index: usize,
    control: Option<&ExecutionControl>,
) -> Result<Option<(usize, usize, String, &'static str)>, ErrorBody> {
    if let Some((end, label, kind)) = inline_marker(document, page, &lines[index], control)? {
        return Ok(Some((index, end, label, kind)));
    }
    let found = (|| {
        let own_text = format!("{} body", lines[index].text.trim());
        let own = marker_prefix(&own_text);
        let first = if own.is_some() {
            index
        } else {
            index.checked_sub(1)?
        };
        let (mark, body) = (lines.get(first)?, lines.get(first + 1)?);
        let text = mark.text.trim();
        let label_text = format!("{text} body");
        let (_, label, kind) = marker_prefix(&label_text)?;
        if label != text
            || body.text.trim().is_empty()
            || !near(mark.size, body.size)
            || !near(mark.baseline()[1], body.baseline()[1])
        {
            return None;
        }
        let gap = body.rect[0] - mark.rect[2];
        if gap < 0.66 * body.size || gap > 4. * body.size {
            return None;
        }
        for line in [mark, body] {
            let site = sim_style::locate(document, page, line, control).ok()?;
            for m in [site.tm(), site.ctm()] {
                if !near(m[0], 1.) || !near(m[3], 1.) || !near(m[1], 0.) || !near(m[2], 0.) {
                    return None;
                }
            }
            Parts::new(document, page, line, &site, false).ok()?;
        }
        Some((first, mark.text.len(), text.to_owned(), kind))
    })();
    checkpoint(control)?;
    Ok(found)
}

fn bad(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "This page exceeds the bounded native text-edit profile.",
    )
    .reason("text_edit_limit")
}
fn page_size() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "This page is larger than the 8-megapixel page the editor checks pixel by pixel; nothing was changed.",
    )
    .reason("text_edit_page_size")
}
fn unmatched_line(reason: &str) -> ErrorBody {
    let (reason, message) = match reason {
        "overlay_source_ambiguous" => (
            "overlay_source_ambiguous",
            "This line matches more than one place on the page, so it was not guessed at.",
        ),
        "overlay_source_unsupported" => (
            "overlay_source_unsupported",
            "This line uses text the editor cannot represent faithfully.",
        ),
        "overlay_source_blank" => ("overlay_source_blank", "This line has no visible text."),
        _ => (
            "overlay_source_mismatch",
            "This line could not be matched exactly to what is drawn on the page.",
        ),
    };
    refused(reason, message)
}
/// A kerning number that is a word gap: the text reader's rule (wider than 0.2 em).
fn gap_width(object: &Object, size: f64, th: f64) -> Option<f64> {
    let width = -object.as_f64()? / 1000. * size * th;
    (!matches!(object, Object::String(_)) && width > size * 0.2).then_some(width)
}

/// The factor for every word gap that turns an advance change of `change` (text space) into zero,
/// or `None` when the gaps would have to shrink so far that the text reader stops seeing spaces in
/// them, or stretch past what a justified line shows.
fn gap_ratio<'a>(
    items: impl Iterator<Item = &'a Object>,
    change: f64,
    size: f64,
    th: f64,
) -> Option<f64> {
    let widths: Vec<f64> = items.filter_map(|o| gap_width(o, size, th)).collect();
    let total: f64 = widths.iter().sum();
    let smallest = widths.iter().copied().fold(f64::MAX, f64::min);
    if widths.is_empty() || total <= 0. {
        return None;
    }
    let ratio = (total - change) / total;
    (0.5..=2.5)
        .contains(&ratio)
        .then_some(ratio)
        .filter(|r| smallest * r > size * 0.2 * 1.05)
}

fn scale_gaps(items: &mut [Object], ratio: f64, size: f64, th: f64) {
    for item in items {
        if gap_width(item, size, th).is_some() {
            *item = pdfcraft_content::num(item.as_f64().unwrap_or(0.) * ratio);
        }
    }
}

fn unsupported() -> ErrorBody {
    refused(
        "text_edit_source_unsupported",
        "This source structure needs a dedicated ownership/paint adapter; the text was left unchanged.",
    )
}
fn number(command: &Map<String, Value>, key: &str) -> Result<f64, ErrorBody> {
    command
        .get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad("Text-edit coordinates must be finite numbers."))
}
/// A span's box in a page overlay; a line the overlay cannot match to its glyphs says so instead of reading as a malformed box.
fn span_box(overlay: &Value, index: usize) -> Result<[f64; 4], ErrorBody> {
    let span = &overlay["spans"][index];
    if span["bbox"].is_null() {
        return Err(unmatched_line(
            span["unmatched"]
                .as_str()
                .unwrap_or("overlay_source_mismatch"),
        ));
    }
    box_value(&span["bbox"])
}
fn box_value(value: &Value) -> Result<[f64; 4], ErrorBody> {
    let items = value
        .as_array()
        .filter(|a| a.len() == 4)
        .ok_or_else(|| bad("A selection rectangle has four finite coordinates."))?;
    let mut r = [0.; 4];
    for (i, v) in items.iter().enumerate() {
        r[i] = v
            .as_f64()
            .filter(|n| n.is_finite())
            .ok_or_else(|| bad("A selection rectangle has four finite coordinates."))?;
    }
    if r[0] >= r[2] || r[1] >= r[3] {
        return Err(bad("A selection rectangle must have positive area."));
    }
    Ok(r)
}
fn contains(r: [f64; 4], x: f64, y: f64) -> bool {
    x >= r[0] && x <= r[2] && y >= r[1] && y <= r[3]
}
fn area(r: [f64; 4]) -> f64 {
    (r[2] - r[0]).max(0.) * (r[3] - r[1]).max(0.)
}
fn intersection(a: [f64; 4], b: [f64; 4]) -> f64 {
    area([
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ])
}
fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}
fn near(a: f64, b: f64) -> bool {
    (a - b).abs() <= 0.01
}
/// Math fonts whose glyphs only ever appear in formulas (the subset tag `ABCDEF+` is stripped first).
pub(crate) const MATH_FONTS: [&str; 8] = [
    "PazoMath", "CMMI", "CMSY", "CMEX", "CMBSY", "MSAM", "MSBM", "MnSymbol",
];

/// Whether this source line is a piece of a formula: a math-font run, a short run at script size,
/// a lone italic letter, or a short Computer Modern run on a page set in another font. Text beside an inline formula
/// is none of these and stays editable.
/// shortcut: judged from font, size and length only; a one-letter italic word is refused too, upgrade
/// if a producer's math cannot be told apart this way.
pub(crate) fn formula_run(lines: &[TextLine], line: &TextLine) -> bool {
    let name = |l: &TextLine| {
        l.base_font
            .split_once('+')
            .map_or(l.base_font.clone(), |(_, n)| n.to_owned())
    };
    let len = line.text.trim().chars().count();
    if MATH_FONTS.iter().any(|m| name(line).starts_with(m)) {
        return true;
    }
    let mut by_size = std::collections::HashMap::<i64, usize>::new();
    let mut by_font = std::collections::HashMap::<String, usize>::new();
    for l in lines {
        let n = l.text.trim().chars().count();
        *by_size.entry((l.size * 10.).round() as i64).or_default() += n;
        *by_font.entry(name(l)).or_default() += n;
    }
    let modal = by_size
        .iter()
        .max_by_key(|(size, n)| (**n, **size))
        .map_or(0., |(s, _)| *s as f64 / 10.);
    let script = len <= 6 && modal > 0. && line.size <= modal * 0.85;
    let lone_italic = len <= 2 && line.italic;
    // Computer Modern roman inside a page set in another font is math (parentheses, "=", digits).
    let dominant = by_font
        .iter()
        .max_by_key(|(f, n)| (**n, (*f).clone()))
        .map(|(f, _)| f.as_str());
    let cm_in_math =
        len <= 8 && name(line).starts_with("CM") && dominant.is_some_and(|d| !d.starts_with("CM"));
    script || lone_italic || cm_in_math
}

pub(crate) fn source_lines(document: &Document, page: usize) -> Result<Vec<TextLine>, ErrorBody> {
    let lines = pdfcraft_edit::text::text_lines(document, page).map_err(|_| unsupported())?;
    if lines.len() > MAX_LINES || lines.iter().map(|l| l.text.len()).sum::<usize>() > MAX_CONTENT {
        return Err(limit());
    }
    Ok(lines)
}

/// Probe the same ownership profile used for writing, without staging an edit.
pub fn probe(
    document: &Document,
    params: &Map<String, Value>,
    rendered: &PageText,
    geo: &str,
    font_version: &str,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    if params.get("capabilities").and_then(Value::as_bool) == Some(true) {
        return Err(refused(
            "selection_capabilities_unsupported",
            "Native selection capability descriptions are not implemented.",
        ));
    }
    // A selection (`rects`) is asked for the state of its characters, not for its line's edit profile.
    if params.get("rects").is_some_and(|v| !v.is_null()) {
        return char_style::probe(document, params, rendered, geo, control);
    }
    let mut command = params.clone();
    command.insert("kind".into(), json!("text.replace"));
    command.insert("new_text".into(), json!(""));
    let selection = match TextMutation::parse(document, &command, rendered, control) {
        Ok(selection) => selection,
        Err(error) if error.reason == "no_editable_text" => {
            return Ok(json!({"found":false,"geo":geo}));
        }
        Err(error) => return Err(error),
    };
    let page = pdfcraft_model::pages(document).remove(selection.page);
    let line = &selection.old;
    if let Action::Vertical(column) = &selection.action {
        return Ok(vertical::info(column, line, &page, document, selection.source_box, geo));
    }
    // pdfTeX fonts have no space glyph: the gaps of such a line are kerning, so only its letters need proving.
    // A shaped line was proven when it was selected; the character-by-character proofs do not apply to it.
    let shaped = matches!(selection.action, Action::Shaped(_));
    let letters = if shaped || fallback::prove(document, &page, &line.font, " ").is_ok() {
        line.text.clone()
    } else {
        line.text.replace(' ', "")
    };
    // A letter the subset lacks is no reason to refuse the line: its text is what its own glyphs draw (a
    // ligature code reads as `fl` while the plain `f` has no outline), and apply_edit proves every typed letter.
    // Spaces and control characters stay refused: such a line is not a plain run of letters.
    match (!shaped).then(|| fallback::prove(document, &page, &line.font, &letters)).transpose() {
        Err(error)
            if error.reason == "missing_glyph"
                && error.details.get("missing").and_then(Value::as_array).is_some_and(|m| {
                    m.iter().all(|c| c.as_str().is_some_and(|c| c.chars().all(|c| !c.is_whitespace() && !c.is_control())))
                }) => {}
        proof => {
            proof?;
        }
    }
    let style = json!({"bold":line.bold,"italic":line.italic,
        "real_bold":!shaped && fallback::sibling(document,&page,&line.font,&line.text,true,line.italic).is_ok(),
        "real_italic":!shaped && fallback::sibling(document,&page,&line.font,&line.text,line.bold,true).is_ok(),
        "can_slant":!shaped && sim_style::locate(document,&page,line,control).is_ok_and(|s|s.slant.is_ok())});
    if params.get("style_only").and_then(Value::as_bool) == Some(true) {
        return Ok(json!({"found":true,"geo":geo,"style":style}));
    }
    let overlay =
        crate::overlay::page_overlay(document, selection.page, rendered, geo, false, control)?;
    let span = &overlay["spans"][selection.line];
    let fonts = fallback::fonts(document, &page)?;
    let xref = match fonts.get(line.font.as_bytes()) {
        Some(Object::Ref(r)) => r.num,
        _ => 0,
    };
    let mut info = json!({"found":true,"geo":geo,"text":line.text,"font_res":line.font,
        "font_name":line.base_font,"font_size":span["size"],"font_size_raw":line.size,
        "font_xref":xref,"font_v":font_version,"font_tier":"B","bbox":selection.source_box,
        "patchable":true,"style":style,"block":null,"paragraph":null,"marker":null,
        "paragraph_refused":"This native profile edits one source line without paragraph reflow."});
    if let Some((_, _, text, kind)) = marker_at(
        document,
        &page,
        &source_lines(document, selection.page)?,
        selection.line,
        control,
    )? {
        info["marker"] = json!({"text":text,"kind":kind});
    }
    if let (Some(x), Some(y)) = (
        params.get("x").and_then(Value::as_f64),
        params.get("y").and_then(Value::as_f64),
    ) {
        match crate::reflow::describe(document, selection.page, x, y, control) {
            Ok(paragraph) => {
                info["paragraph"] = paragraph;
                info["paragraph_refused"] = json!("");
            }
            // A named layout refusal explains itself; other failures keep the generic line.
            Err(error) if error.reason.starts_with("paragraph_") => {
                info["paragraph_refused"] = json!(error.message);
            }
            Err(_) => {}
        }
    }
    Ok(info)
}

/// The page's content streams joined, within the bounded text-edit profile.
pub(crate) fn pieces(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<pdfcraft_content::Pieces, ErrorBody> {
    let mut stack = page
        .dict
        .get(b"Contents")
        .cloned()
        .into_iter()
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut pieces = Vec::new();
    let mut bytes = 0usize;
    while let Some(value) = stack.pop() {
        checkpoint(control)?;
        if pieces.len() > 64 || stack.len() > 128 {
            return Err(limit());
        }
        match value {
            Object::Ref(r) => {
                if !seen.insert(r) {
                    return Err(unsupported());
                }
                stack.push((*document.try_get(r.num).map_err(|_| unsupported())?).clone());
            }
            Object::Array(a) => {
                if a.len() > 64 {
                    return Err(limit());
                }
                stack.extend(a.into_iter().rev());
            }
            Object::Stream(stream) => {
                let data = stream
                    .decoded_within(MAX_CONTENT.saturating_sub(bytes))
                    .map_err(|_| limit())?;
                bytes = bytes.saturating_add(data.len() + 1);
                if bytes > MAX_CONTENT {
                    return Err(limit());
                }
                pieces.push(data);
            }
            _ => return Err(unsupported()),
        }
    }
    let joined =
        pdfcraft_content::Pieces::join(&pieces.iter().map(Vec::as_slice).collect::<Vec<_>>());
    Ok(joined)
}

type Read = (pdfcraft_content::Pieces, std::rc::Rc<pdfcraft_content::Parsed>);
thread_local! {
    /// The contents parsed last (a page before and after an edit): one click asks for the same page many times.
    static READ: std::cell::RefCell<Vec<Read>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// Lets go of the parsed contents when a request ends, however it ends.
pub(crate) struct Forget;
impl Drop for Forget {
    fn drop(&mut self) {
        READ.with_borrow_mut(Vec::clear);
    }
}
/// The operators of the page. The bytes themselves are the key, so an edited page is never taken for the old one.
pub(crate) fn parsed(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<std::rc::Rc<pdfcraft_content::Parsed>, ErrorBody> {
    let pieces = pieces(document, page, control)?;
    READ.with_borrow_mut(|read| {
        if let Some((_, found)) = read.iter().find(|(p, _)| *p == pieces) {
            return Ok(found.clone());
        }
        let found = std::rc::Rc::new(pieces.parse());
        if read.len() > 1 {
            read.remove(0);
        }
        read.push((pieces, found.clone()));
        Ok(found)
    })
}

/// Where the visible text of a line ends; its box also spans a blank at the end.
pub(crate) fn visible_end(line: &TextLine) -> f64 {
    line.ink
        .iter()
        .map(|r| r[2])
        .fold(f64::MIN, f64::max)
        .max(line.rect[0])
}

/// The right edge of the text column `old` is in: the furthest visible end among the lines just
/// above and below it that are set at its size (a title over body text is not in that column).
/// With fewer than three (a heading, a slide title, a table cell) the whole page
/// decides, without text that starts further right, such as a page number in the margin; there the
/// column is at least as far from the right page edge as the line is from the left one, or the page's
/// own left margin if that is nearer; a centred line only keeps two ems.
/// Four or more short lines that share no right edge (slide bullets), with nothing to their right,
/// have no column of their own: they may reach the page's text edge as well.
fn column_end(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> f64 {
    let (near, whole) = near_ends(lines, old, old.size * 0.1);
    if whole > 3 {
        let end = near.into_iter().fold(f64::MIN, f64::max);
        return if short_list(lines, old, crop) { end.max(text_edge(lines, old, crop)) } else { end };
    }
    page_edge(lines, old, crop)
}

/// Whether the lines around `old` are separate short lines rather than a paragraph or a column: three or
/// more others start with it, are marked as list items or set well apart, no two of the others end together, a quarter of the width to the page's text edge stays empty beside the
/// longest, and no text starts to the right of them beside the same rows (a second column, a table cell).
/// Only the other lines decide, so growing or shortening `old` never changes the answer.
fn short_list(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> bool {
    // `old` may be a copy of the line, so lines are told apart by their box.
    let tol = old.size * 0.1;
    let rows = lines
        .iter()
        .filter(|l| {
            !l.ink.is_empty()
                && (l.baseline()[1] - old.baseline()[1]).abs() < (old.rect[3] - old.rect[1]) * 8.
                && (l.size - old.size).abs() < tol
                && l.rect[0] < old.rect[2]
                && l.rect[2] > old.rect[0]
        })
        .collect::<Vec<_>>();
    let ends = rows.iter().filter(|l| l.rect != old.rect).map(|l| visible_end(l)).collect::<Vec<_>>();
    // Four or more lines in all, left-set: at least three others start where `old` does (not centred or
    // right-set lines).
    let mates = rows.iter().filter(|l| l.rect != old.rect && (l.rect[0] - old.rect[0]).abs() <= tol).collect::<Vec<_>>();
    if mates.len() < 3 {
        return false;
    }
    // List evidence: every other row starts with a marker (inline, or drawn apart just left of it), or the
    // rows are set well apart, as on a slide. Ragged paragraph lines have neither.
    let marked = |row: &TextLine| {
        marker_prefix(&row.text).is_some()
            || lines.iter().any(|m| {
                let gap = row.rect[0] - m.rect[2];
                !m.ink.is_empty()
                    && (m.baseline()[1] - row.baseline()[1]).abs() < tol
                    && (0.3 * row.size..=4. * row.size).contains(&gap)
                    && marker_prefix(&format!("{} body", m.text.trim())).is_some_and(|(_, head, _)| head == m.text.trim())
            })
    };
    let mut pitch = rows.iter().map(|l| l.baseline()[1]).collect::<Vec<_>>();
    pitch.sort_by(f64::total_cmp);
    if !mates.iter().all(|l| marked(l)) && !pitch.windows(2).all(|w| w[1] - w[0] >= old.size * 1.5) {
        return false;
    }
    let others = ends.iter().copied().fold(f64::MIN, f64::max);
    let edge = text_edge(lines, old, crop);
    if ends.iter().filter(|e| others - **e <= tol).count() > 1 || edge - others < (edge - old.rect[0]) * 0.25 {
        return false;
    }
    let (top, bottom) = rows.iter().fold((f64::MAX, f64::MIN), |(t, b), l| (t.min(l.rect[1]), b.max(l.rect[3])));
    !lines.iter().any(|l| {
        !l.ink.is_empty()
            && !rows.iter().any(|r| r.rect == l.rect)
            && l.rect[0] >= others - tol
            && l.rect[0] > old.rect[0]
            && l.rect[1] < bottom
            && l.rect[3] > top
    })
}

/// The page's own text edge for `old`: as far from the right page edge as the text starts from the left
/// one, never nearer than two ems. It does not depend on where `old` ends.
fn text_edge(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> f64 {
    crop[2] - left_margin(lines, old, crop).max(old.size * 2.)
}

fn left_margin(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> f64 {
    // The page's own left margin is where three lines start together: a centred title sits inside it.
    let mut starts = lines
        .iter()
        .filter(|l| !l.ink.is_empty())
        .map(|l| l.rect[0] - crop[0])
        .collect::<Vec<_>>();
    starts.sort_by(f64::total_cmp);
    let margin = starts.windows(3).find(|w| w[2] - w[0] <= 1.).map_or(f64::MAX, |w| w[0]);
    lines
        .iter()
        .filter(|l| (l.baseline()[1] - old.baseline()[1]).abs() < old.size * 0.1)
        .map(|l| l.rect[0] - crop[0])
        .fold((old.rect[0] - crop[0]).min(margin), f64::min)
}

/// The right edge the whole page decides for `old` (see `column_end`).
fn page_edge(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> f64 {
    let left = left_margin(lines, old, crop);
    // A line centred on the page has no left margin to mirror: only the two-em floor below remains.
    let centred = ((old.rect[0] + old.rect[2]) / 2. - (crop[0] + crop[2]) / 2.).abs() < old.size * 0.5;
    let left = if centred { 0. } else { left };
    page_ends(lines, old)
        .into_iter()
        .fold(crop[2] - left.max(old.size * 2.), f64::max)
}

/// How far one line may grow without wrapping: its column, or as far as the lines around it reach
/// whatever their size (a formula's label, a short last line). What is drawn there is checked apart.
pub(crate) fn line_limit(lines: &[TextLine], old: &TextLine, crop: [f64; 4]) -> f64 {
    let (near, whole) = near_ends(lines, old, f64::INFINITY);
    let page = if whole > 3 { vec![] } else { page_ends(lines, old) };
    let near = if near.len() > 3 { near } else { vec![] };
    near.into_iter().chain(page).fold(column_end(lines, old, crop), f64::max)
}

/// The left edge of a second column or table column standing right of `old`, less a line: three or more lines
/// begin together beyond the end of `old`, within a dozen rows of it. `None` when the page shows none.
// shortcut: a column is three aligned line starts, so a lone line beside one or two lines is not held back; use the page's gutters (`flow::gutters`) if that shows.
pub(crate) fn column_beside(lines: &[TextLine], old: &TextLine) -> Option<f64> {
    let end = visible_end(old) + old.size;
    let near = lines
        .iter()
        .filter(|l| !l.ink.is_empty() && l.rect[0] > end && (l.baseline()[1] - old.baseline()[1]).abs() < old.size * 12.)
        // Sub- and superscripts (the 0 of H0, an equation's ∗ or j) line up too; a column holds text at about the body size.
        .filter(|l| l.size >= old.size * 0.8 && l.text.trim().chars().count() >= 2)
        .collect::<Vec<_>>();
    // A column beside `old` has a line on `old`'s own row; aligned starts only above or below it are indented text, not a column.
    let (top, bottom) = (old.rect[1].min(old.rect[3]), old.rect[1].max(old.rect[3]));
    let on_row = |l: &TextLine| l.rect[1].min(l.rect[3]) < bottom && l.rect[1].max(l.rect[3]) > top;
    let mut starts = near.iter().map(|l| l.rect[0]).collect::<Vec<_>>();
    starts.sort_by(f64::total_cmp);
    starts
        .windows(3)
        .filter(|w| w[2] - w[0] <= 1.)
        .find(|w| near.iter().any(|l| (l.rect[0] - w[0]).abs() <= 1. && on_row(l)))
        .map(|w| w[0] - old.size)
}

/// The right edge the table cell or the column beside which the line stands holds it to, if the page shows one.
pub(crate) fn column_bound(document: &Document, page: &Page, lines: &[TextLine], old: &TextLine) -> Option<f64> {
    [column_beside(lines, old), crate::below::cell_span(document, page, old.rect).map(|s| s[1])]
        .into_iter()
        .flatten()
        .reduce(f64::min)
}

/// `line_limit`, held inside the table cell or beside the column the line stands in.
pub(crate) fn line_limit_in(document: &Document, page: &Page, lines: &[TextLine], old: &TextLine) -> f64 {
    let free = line_limit(lines, old, page.crop(document));
    // A line that already reaches past its cell or column keeps its own end.
    column_bound(document, page, lines, old).map_or(free, |held| free.min(held.max(visible_end(old))))
}

/// How a row on its own is set, read from the page alone.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Anchor {
    Left,
    Centre,
    Right,
}
impl Anchor {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Centre => "center",
            Self::Right => "right",
        }
    }
}

/// Whether the row `old`, drawn between `x`, is centred or set against the right edge, and the room it may
/// take on both sides of what it keeps (its centre, or its right edge). Centred means: its centre is the
/// page's, the text column's or that of a row beside it, it does not start at the column's own left edge and
/// no other row shares its baseline or its left edge. Right means: it ends where the column's rows end and
/// begins well inside them. Anything less clear is `Left` and keeps its present room.
pub(crate) fn lone_anchor(lines: &[TextLine], old: &TextLine, x: [f64; 2], crop: [f64; 4]) -> (Anchor, [f64; 2]) {
    const TOL: f64 = 1.;
    let (y, size) = (old.baseline()[1], old.size);
    let left = (Anchor::Left, [x[0], line_limit(lines, old, crop)]);
    let own = |l: &TextLine| (l.baseline()[1] - y).abs() < size * 0.1 && l.rect[2] > x[0] - 0.5 && l.rect[0] < x[1] + 0.5;
    let others = lines.iter().filter(|l| !l.ink.is_empty() && !own(l)).collect::<Vec<_>>();
    if others.iter().any(|l| (l.baseline()[1] - y).abs() < size * 0.1 || (l.rect[0] - x[0]).abs() <= 0.6) {
        return left;
    }
    // The column: where three rows begin together, and how far they reach.
    let mut starts = others.iter().map(|l| l.rect[0]).collect::<Vec<_>>();
    starts.sort_by(f64::total_cmp);
    let margin = starts.windows(3).find(|w| w[2] - w[0] <= TOL).map(|w| w[0]);
    let reach = margin.map(|m| {
        others.iter().filter(|l| (l.rect[0] - m).abs() <= TOL).map(|l| visible_end(l)).fold(f64::MIN, f64::max)
    });
    if margin.is_some_and(|m| (x[0] - m).abs() <= TOL) {
        return left;
    }
    let centre = (x[0] + x[1]) / 2.;
    let on_it = |at: f64| (centre - at).abs() <= TOL;
    let inset = x[0] - crop[0] >= size * 3. && crop[2] - x[1] >= size * 3.;
    let beside = others.iter().any(|l| {
        (l.baseline()[1] - y).abs() < size * 4. && on_it((l.rect[0] + visible_end(l)) / 2.)
    });
    if inset
        && (on_it((crop[0] + crop[2]) / 2.)
            || margin.zip(reach).is_some_and(|(m, r)| on_it((m + r) / 2.))
            || beside)
    {
        let right = line_limit(lines, old, crop);
        let half = (right - centre)
            .min(centre - margin.unwrap_or(2. * centre - right))
            .min(centre - crop[0])
            .min(crop[2] - centre)
            .max((x[1] - x[0]) / 2.);
        return (Anchor::Centre, [centre - half, centre + half]);
    }
    // A first row of one line with an indent also ends where the rows end, so it must be well inside.
    match margin.zip(reach) {
        Some((m, r)) if (x[1] - r).abs() <= TOL && x[0] - m >= size * 4. => (Anchor::Right, [m, x[1]]),
        _ => left,
    }
}

/// Visible ends of the lines just above and below `old` whose size differs by less than `slack`, and how many
/// of them are lines of text: the pieces of a formula are lines of their own here, but do not make a column.
fn near_ends(lines: &[TextLine], old: &TextLine, slack: f64) -> (Vec<f64>, usize) {
    let near = lines
        .iter()
        .filter(|l| {
            !l.ink.is_empty()
                && (l.baseline()[1] - old.baseline()[1]).abs() < (old.rect[3] - old.rect[1]) * 8.
                && (l.size - old.size).abs() < slack
                && l.rect[0] < old.rect[2]
                && l.rect[2] > old.rect[0]
        })
        .collect::<Vec<_>>();
    let whole = near
        .iter()
        .filter(|l| l.rect[2] - l.rect[0] > (old.rect[2] - old.rect[0]) * 0.4 || (l.rect[0] - old.rect[0]).abs() < old.size)
        .count();
    (near.into_iter().map(visible_end).collect(), whole)
}

/// Visible ends of the page's lines that start left of the middle of `old`.
fn page_ends(lines: &[TextLine], old: &TextLine) -> Vec<f64> {
    lines
        .iter()
        .filter(|l| !l.ink.is_empty() && l.rect[0] <= (old.rect[0] + old.rect[2]) / 2.)
        .map(visible_end)
        .collect()
}

/// The page without any of its own text: what is drawn behind the words.
fn background(document: &Document, page: &Page, index: usize) -> Result<(u32, u32, Vec<u8>), ErrorBody> {
    let pieces = pieces(document, page, None)?;
    let ops = pieces.parse().ops;
    let shows = ops.iter().filter(|op| matches!(op.op.as_slice(), b"Tj" | b"TJ" | b"'" | b"\""));
    let body = pieces.splice(shows.map(|op| (op.span.clone(), b" ".to_vec())).collect::<Vec<_>>());
    let mut cleared = document.clone();
    let contents = body
        .iter()
        .map(|b| Object::Ref(cleared.add(Object::Stream(pdfcraft_cos::Stream::flate(Dict::new(), b)))))
        .collect();
    cleared
        .update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(contents)))
        .map_err(|_| unsupported())?;
    crate::flow::raster(&cleared, index)
}

/// Whether two drawings of a page agree in `region`, in displayed space.
fn same_pixels(a: &(u32, u32, Vec<u8>), b: &(u32, u32, Vec<u8>), region: [f64; 4]) -> bool {
    let (w, h) = (a.0 as usize, a.1 as usize);
    let across = region[0].floor().max(0.) as usize..(region[2].ceil().max(0.) as usize).min(w);
    (a.0, a.1) == (b.0, b.1)
        && (region[1].floor().max(0.) as usize..(region[3].ceil().max(0.) as usize).min(h))
            .all(|y| across.is_empty() || a.2[(y * w + across.start) * 4..(y * w + across.end) * 4] == b.2[(y * w + across.start) * 4..(y * w + across.end) * 4])
}

/// Whether `strip` of the page only goes on with what lies behind `line` left of it, pixel row by pixel
/// row: a patterned cover, an underline, a wide title bar. A box edge, another colour or text is new there.
/// As much variation as the row already has is allowed. Both areas are in displayed space.
fn goes_on(page: &(u32, u32, Vec<u8>), behind: &(u32, u32, Vec<u8>), line: [f64; 4], strip: [f64; 4]) -> bool {
    let (w, h) = (page.0 as usize, page.1 as usize);
    let across = |a: [f64; 4]| a[0].floor().max(0.) as usize..(a[2].ceil().max(0.) as usize).min(w);
    if (behind.0, behind.1) != (page.0, page.1) || across(line).is_empty() || (line[1], line[3]) != (strip[1], strip[3]) {
        return false;
    }
    (strip[1].floor().max(0.) as usize..(strip[3].ceil().max(0.) as usize).min(h)).all(|y| {
        (0..3).all(|c| {
            let at = |image: &[u8], x: usize| i16::from(image[(y * w + x) * 4 + c]);
            let (low, high) = across(line)
                .map(|x| at(&behind.2, x))
                .fold((255, 0), |(low, high), v| (v.min(low), v.max(high)));
            let slack = (high - low).max(4);
            across(strip).all(|x| (low - slack..=high + slack).contains(&at(&page.2, x)))
        })
    })
}

/// What the clip operator at `at` (`W`/`W*`) clips to, from the path built just before it.
#[derive(Clone, Debug, PartialEq)]
enum Clip {
    /// One axis-aligned rectangle (`re`, or four straight edges), as `[x0, y0, x1, y1]` before the matrix.
    Rect([f64; 4]),
    /// An inner convex polygon proven to lie within a straight or curved clip.
    Convex(Vec<[f64; 2]>, bool),
    /// A path with curves whose interior cannot be proved.
    Curved,
    /// Several rectangles or subpaths in one clip.
    Compound,
    /// Straight edges that are not one axis-aligned rectangle, or a path that is also painted.
    Polygon,
}

impl Clip {
    /// The typed refusal for text cut to this shape.
    fn reason(&self) -> &'static str {
        match self {
            Clip::Rect(_) => "text_edit_clip_rect",
            Clip::Convex(_, true) => "text_edit_clip_curved",
            Clip::Convex(_, false) => "text_edit_clip_polygon",
            Clip::Curved => "text_edit_clip_curved",
            Clip::Compound => "text_edit_clip_compound",
            Clip::Polygon => "text_edit_clip_polygon",
        }
    }
}

fn clip_shape(ops: &[pdfcraft_content::Op], at: usize) -> Clip {
    let path = |op: &pdfcraft_content::Op| {
        matches!(op.op.as_slice(), b"m" | b"l" | b"c" | b"v" | b"y" | b"h" | b"re")
    };
    let start = (0..at).rev().take_while(|i| path(&ops[*i])).last().unwrap_or(at);
    let built = &ops[start..at];
    if !ops.get(at + 1).is_some_and(|n| n.is("n")) || built.is_empty() {
        return Clip::Polygon;
    }
    if built.iter().filter(|o| matches!(o.op.as_slice(), b"m" | b"re")).count() != 1
        || built[..built.len() - 1].iter().any(|o| o.is("h"))
    {
        return Clip::Compound;
    }
    let numbers = |o: &pdfcraft_content::Op, n: usize| {
        (0..n).map(|i| o.num(i).filter(|v| v.is_finite())).collect::<Option<Vec<f64>>>()
    };
    let drawn: Vec<&pdfcraft_content::Op> = built.iter().filter(|o| !o.is("h")).collect();
    if let [re] = drawn.as_slice()
        && re.is("re")
    {
        return numbers(re, 4).map_or(Clip::Polygon, |r| {
            Clip::Rect([r[0].min(r[0] + r[2]), r[1].min(r[1] + r[3]), r[0].max(r[0] + r[2]), r[1].max(r[1] + r[3])])
        });
    }
    // `m l l l` (`h`, or a last `l` back to the start, closes it): the way Excel and R draw a plot-area rectangle.
    if drawn.first().is_some_and(|o| o.is("m")) && drawn[1..].iter().all(|o| o.is("l")) {
        let mut points = Vec::new();
        for o in &drawn {
            match numbers(o, 2) {
                Some(p) => points.push([p[0], p[1]]),
                None => return Clip::Polygon,
            }
        }
        if points.len() == 5 && points[4] == points[0] {
            points.pop();
        }
        let same = |a: f64, b: f64| (a - b).abs() <= 1e-6 * (1. + a.abs());
        if let [a, b, c, d] = points[..]
            && (same(a[0], b[0]) && same(b[1], c[1]) && same(c[0], d[0]) && same(d[1], a[1])
                || same(a[1], b[1]) && same(b[0], c[0]) && same(c[1], d[1]) && same(d[0], a[0]))
        {
            return Clip::Rect([a[0].min(c[0]), a[1].min(c[1]), a[0].max(c[0]), a[1].max(c[1])]);
        }
    }
    // A convex path can be guarded in its actual coordinates. For the common rounded-box
    // profile, chords between curve endpoints form an interior polygon if every control
    // point of each cubic lies outside its chord. Moving each curve to its chord then
    // cannot cross any point inside the polygon, so the interior winding is unchanged.
    let curved = built.iter().any(|o| matches!(o.op.as_slice(), b"c" | b"v" | b"y"));
    let fallback = if curved { Clip::Curved } else { Clip::Polygon };
    let Some(points) = inner_polygon(built) else { return fallback; };
    Clip::Convex(points, curved)
}

fn side(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

/// A strictly convex bounded polygon, with no self-intersections or repeated vertices.
fn convex_sign(points: &[[f64; 2]]) -> Option<f64> {
    if !(3..=32).contains(&points.len()) || points.iter().flatten().any(|n| !n.is_finite() || n.abs() > 1e7) {
        return None;
    }
    let sign = side(points[0], points[1], points[2]).signum();
    for (i, a) in points.iter().enumerate() {
        let j = (i + 1) % points.len();
        if points.iter().enumerate().any(|(k, p)| k != i && k != j && sign * side(*a, points[j], *p) <= 1e-8) {
            return None;
        }
    }
    Some(sign)
}

fn inner_polygon(ops: &[pdfcraft_content::Op]) -> Option<Vec<[f64; 2]>> {
    let first = ops.first().filter(|o| o.is("m"))?;
    let point = |op: &pdfcraft_content::Op, at: usize| Some([op.num(at)?, op.num(at + 1)?]);
    let start = point(first, 0)?;
    let mut points = vec![start];
    let mut curves = Vec::new();
    for (i, op) in ops.iter().enumerate().skip(1) {
        let from = *points.last()?;
        let (to, controls) = match op.op.as_slice() {
            b"l" => (point(op, 0)?, None),
            b"c" => (point(op, 4)?, Some([point(op, 0)?, point(op, 2)?])),
            b"v" => (point(op, 2)?, Some([from, point(op, 0)?])),
            b"y" => (point(op, 2)?, Some([point(op, 0)?, point(op, 2)?])),
            b"h" if i + 1 == ops.len() => break,
            _ => return None,
        };
        if let Some(controls) = controls {
            curves.push((from, to, controls));
        }
        if to == start && i + 1 != ops.len() && !(i + 2 == ops.len() && ops[i + 1].is("h")) {
            return None;
        }
        points.push(to);
        if points.len() > 33 { return None; }
    }
    if points.len() > 1 && points.last() == Some(&start) { points.pop(); }
    let sign = convex_sign(&points)?;
    if curves.iter().any(|(a, b, controls)| controls.iter().any(|p| !p.iter().all(|v| v.is_finite() && v.abs() <= 1e7) || sign * side(*a, *b, *p) > 0.)) {
        return None;
    }
    Some(points)
}

#[derive(Debug, Clone, PartialEq)]
struct PolygonClip {
    points: Vec<[f64; 2]>,
    sign: f64,
    bounds: [f64; 4],
    reason: &'static str,
}

impl PolygonClip {
    fn contains(&self, rect: [f64; 4]) -> bool {
        let corners = [[rect[0], rect[1]], [rect[2], rect[1]], [rect[2], rect[3]], [rect[0], rect[3]]];
        self.points.iter().enumerate().all(|(i, a)| {
            let b = self.points[(i + 1) % self.points.len()];
            corners.iter().all(|p| self.sign * side(*a, b, *p) >= 0.)
        })
    }
}

fn polygon_clip(shape: &Clip, ctm: [f64; 6]) -> Option<PolygonClip> {
    let matrix = pdfcraft_content::Matrix(ctm);
    matrix.invert()?;
    let (points, reason) = match shape {
        Clip::Convex(points, _) => (points.clone(), shape.reason()),
        Clip::Rect(r) if ctm[1] != 0. || ctm[2] != 0. => (
            vec![[r[0], r[1]], [r[2], r[1]], [r[2], r[3]], [r[0], r[3]]],
            "text_edit_clip_turned",
        ),
        _ => return None,
    };
    let points: Vec<_> = points.into_iter().map(|[x, y]| {
        let (x, y) = matrix.apply(x, y); [x, y]
    }).collect();
    let sign = convex_sign(&points)?;
    let bounds = points.iter().fold([f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY], |r, p| {
        [r[0].min(p[0]), r[1].min(p[1]), r[2].max(p[0]), r[3].max(p[1])]
    });
    Some(PolygonClip { points, sign, bounds, reason })
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct TextClips {
    rectangles: Vec<[f64; 4]>,
    polygons: Vec<PolygonClip>,
}

impl TextClips {
    fn guard(&self, old: [f64; 4], new: [f64; 4]) -> Result<(), ErrorBody> {
        clip_guard(&self.rectangles, old, new)?;
        for clip in &self.polygons {
            if intersection(clip.bounds, old) <= 0. { continue; }
            if !clip.contains(old) {
                return Err(refused(clip.reason, "The selected text is not fully inside a proven region of its clip."));
            }
            if !clip.contains(new) {
                return Err(refused("text_edit_clip_text", "The new text would cross the proven interior of its clip."));
            }
        }
        Ok(())
    }

    fn over(&self, rect: [f64; 4]) -> Self {
        Self {
            rectangles: clips_over(&self.rectangles, rect),
            polygons: self.polygons.iter().filter(|clip| intersection(clip.bounds, rect) > 0.).cloned().collect(),
        }
    }
}

/// Where text is drawn inside a clip: the clip rectangles in page space, outermost intersected.
/// A rectangle is plain state (hyperref, figures, Word's headers and table cells): text under it
/// may be edited while it stays inside (`clip_guard`). Text under any other clip is named by `kept`.
pub(crate) fn text_clips(ops: &[pdfcraft_content::Op]) -> Result<TextClips, ErrorBody> {
    #[derive(Clone)]
    struct State {
        ctm: [f64; 6],
        clip: Option<[f64; 4]>,
        polygons: Vec<PolygonClip>,
    }
    let numbers = |op: &pdfcraft_content::Op, n: usize| {
        (0..n)
            .map(|i| op.num(i).filter(|v| v.is_finite()))
            .collect::<Option<Vec<f64>>>()
    };
    let mut state = State {
        ctm: [1., 0., 0., 1., 0., 0.],
        clip: None,
        polygons: Vec::new(),
    };
    let (mut saved, mut found) = (Vec::new(), TextClips::default());
    for (at, op) in ops.iter().enumerate() {
        match op.op.as_slice() {
            b"q" => {
                if saved.len() >= 64 { return Err(limit()); }
                saved.push(state.clone());
            }
            b"Q" => state = saved.pop().unwrap_or(state),
            b"cm" => {
                let m = numbers(op, 6).ok_or_else(unsupported)?;
                let c = state.ctm;
                state.ctm = [
                    m[0] * c[0] + m[1] * c[2],
                    m[0] * c[1] + m[1] * c[3],
                    m[2] * c[0] + m[3] * c[2],
                    m[2] * c[1] + m[3] * c[3],
                    m[4] * c[0] + m[5] * c[2] + c[4],
                    m[4] * c[1] + m[5] * c[3] + c[5],
                ];
            }
            b"W" | b"W*" => {
                let c = state.ctm;
                let shape = clip_shape(ops, at);
                if let Clip::Rect(r) = &shape
                    && c[1] == 0.
                    && c[2] == 0.
                {
                    let (x0, x1) = (r[0] * c[0] + c[4], r[2] * c[0] + c[4]);
                    let (y0, y1) = (r[1] * c[3] + c[5], r[3] * c[3] + c[5]);
                    let b = [x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)];
                    state.clip = Some(state.clip.map_or(b, |a| {
                        [a[0].max(b[0]), a[1].max(b[1]), a[2].min(b[2]), a[3].min(b[3])]
                    }));
                } else if let Some(clip) = polygon_clip(&shape, c) {
                    if state.polygons.len() >= 64 { return Err(limit()); }
                    state.polygons.push(clip);
                }
            }
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                if let Some(clip) = state.clip
                    && !found.rectangles.contains(&clip)
                {
                    found.rectangles.push(clip);
                }
                for clip in &state.polygons {
                    if !found.polygons.contains(clip) {
                        if found.polygons.len() >= 4096 { return Err(limit()); }
                        found.polygons.push(clip.clone());
                    }
                }
            }
            _ => {}
        }
    }
    Ok(found)
}

/// Text may not grow out of the clip it is drawn in: the part outside would vanish.
fn clip_guard(clips: &[[f64; 4]], old: [f64; 4], new: [f64; 4]) -> Result<(), ErrorBody> {
    let area = |r: [f64; 4]| (r[2] - r[0]).max(0.) * (r[3] - r[1]).max(0.);
    for c in clips {
        let shared = [
            c[0].max(old[0]),
            c[1].max(old[1]),
            c[2].min(old[2]),
            c[3].min(old[3]),
        ];
        // A neighbouring cell's clip may graze the line; its own covers most of it.
        if area(shared) * 2. > area(old)
            && (new[0] < c[0].min(old[0]) - 0.5
                || new[1] < c[1].min(old[1]) - 0.5
                || new[2] > c[2].max(old[2]) + 0.5
                || new[3] > c[3].max(old[3]) + 0.5)
        {
            return Err(refused(
                "text_edit_clip_text",
                "The new text would not fit the area this text is drawn in, and part of it would be hidden. Nothing was changed.",
            ));
        }
    }
    Ok(())
}

/// The clips that hold most of `rect` (page space).
fn clips_over(clips: &[[f64; 4]], rect: [f64; 4]) -> Vec<[f64; 4]> {
    let far = [f64::MIN / 4., f64::MIN / 4., f64::MAX / 4., f64::MAX / 4.];
    clips
        .iter()
        .copied()
        .filter(|c| clip_guard(&[*c], rect, far).is_err())
        .collect()
}

/// Whether the rows of one block are all drawn under the same clips, so they can be rewritten
/// together where the first one is drawn.
pub(crate) fn share_clips(
    document: &Document,
    page: &Page,
    rows: &[[f64; 4]],
    control: Option<&ExecutionControl>,
) -> Result<bool, ErrorBody> {
    let clips = text_clips(&parsed(document, page, control)?.ops)?;
    let mut sets = rows.iter().map(|r| clips.over(*r));
    let first = sets.next().unwrap_or_default();
    Ok(sets.all(|set| set == first))
}

/// Rewritten text stays inside the clips its old text was drawn in.
pub(crate) fn stays_in_clips(
    before: &Document,
    page: &Page,
    old: [f64; 4],
    new: [f64; 4],
) -> Result<(), ErrorBody> {
    text_clips(&parsed(before, page, None)?.ops)?.guard(old, new)
}

/// The properties of a `BDC`, written in place or named in the page's resources.
pub(crate) fn tag_properties(document: &Document, resources: &Dict, op: &pdfcraft_content::Op) -> Option<Dict> {
    match op.operands.get(1)? {
        Object::Dict(d) => Some(d.clone()),
        Object::Name(n) => {
            let names = document.dict(resources.get(b"Properties")?)?;
            document.dict(names.get(n)?)
        }
        _ => None,
    }
}

/// Whether a tag makes its text something else than what is drawn: an optional layer, or
/// replacement text other than blanks and invisible marks (Word's tabs and soft hyphens).
pub(crate) fn tag_replaces(document: &Document, resources: &Dict, op: &pdfcraft_content::Op) -> bool {
    if op.name(0) == Some(b"OC") {
        return true;
    }
    let Some(properties) = tag_properties(document, resources, op) else {
        return op.is("BDC");
    };
    match properties.get(b"ActualText").map(|v| document.resolve(v)) {
        None => false,
        Some(v) => v.as_string().is_none_or(|text| {
            text.to_text().chars().any(|c| {
                !c.is_whitespace()
                    && !matches!(c, '\u{AD}' | '\u{200B}'..='\u{200F}' | '\u{2060}' | '\u{FEFF}')
            })
        }),
    }
}

/// Graphics states that keep the font, and drawn images and forms, leave the page's own text as it is.
pub(crate) fn plain_state(
    document: &Document,
    resources: &Dict,
    op: &pdfcraft_content::Op,
) -> bool {
    let entry = |kind: &[u8]| -> Option<Object> {
        let names = document.dict(resources.get(kind)?)?;
        Some((*document.resolve(names.get(op.name(0)?)?)).clone())
    };
    match op.op.as_slice() {
        b"gs" => entry(b"ExtGState")
            .is_some_and(|o| o.as_dict().is_some_and(|d| !d.contains(b"Font"))),
        b"Do" => matches!(entry(b"XObject"), Some(Object::Stream(_))),
        _ => true,
    }
}

pub(crate) fn check_state(
    document: &Document,
    page: &Page,
    ops: &[pdfcraft_content::Op],
) -> Result<(), ErrorBody> {
    let resources = resources_of(document, page);
    if ops.iter().all(|op| plain_state(document, &resources, op)) {
        Ok(())
    } else {
        Err(unsupported())
    }
}

fn resources_of(document: &Document, page: &Page) -> Dict {
    page.dict
        .get(b"Resources")
        .and_then(|v| document.dict(v))
        .unwrap_or_default()
}

/// The page's tags, images and graphics states in drawing order, for before/after comparison.
fn wrappers(document: &Document, page: &Page) -> Result<Vec<(Vec<u8>, Vec<Object>)>, ErrorBody> {
    Ok(pieces(document, page, None)?
        .parse()
        .ops
        .into_iter()
        .filter(|op| {
            matches!(
                op.op.as_slice(),
                b"BMC" | b"BDC" | b"EMC" | b"DP" | b"MP" | b"gs" | b"Do" | b"W" | b"W*"
            )
        })
        .map(|op| (op.op, op.operands))
        .collect())
}

/// An edit keeps every tag, image, clip and graphics state, in order. Redrawn text may stand in one more tag or
/// artifact (`tagging::follow`), which `tagging::kept` checks against the document's tags.
pub(crate) fn wrappers_kept(
    before: &Document,
    after: &Document,
    page: usize,
) -> Result<(), ErrorBody> {
    let of = |d: &Document| {
        let pages = pdfcraft_model::pages(d);
        wrappers(d, pages.get(page).ok_or_else(unsupported)?)
    };
    let (old, new) = (of(before)?, of(after)?);
    let mut left = old.iter().peekable();
    // For each open marked sequence, whether it is an added one.
    let mut open = Vec::new();
    let mut same = true;
    for op in &new {
        let added = match (op.0.as_slice(), op.1.as_slice()) {
            (b"BMC" | b"BDC", operands) => {
                let ours = match operands {
                    [Object::Name(n)] => n == b"Artifact",
                    [_, Object::Dict(d)] => d.iter().count() == 1 && d.contains(b"MCID"),
                    _ => false,
                };
                let added = ours && left.peek() != Some(&op);
                open.push(added);
                added
            }
            (b"EMC", _) => open.pop() == Some(true),
            _ => false,
        };
        same &= added || left.next() == Some(op);
    }
    if !same || left.next().is_some() {
        return Err(failure(
            "text_edit_structure",
            "Text editing changed the page's tags, images or graphics state.",
        ));
    }
    Ok(())
}

/// Why a show is never rewritten.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kept {
    /// Drawn under a rotated, mirrored or sheared matrix (a chart axis, a side note), by why, and by how many
    /// quarter turns to the left when that is all it is.
    Tilted(&'static str, Option<u8>),
    /// In an optional layer, or standing for other text than it draws.
    Replaced,
    /// Cut to a shape that is not a plain rectangle.
    Cut(&'static str),
}

/// The quarter turns to the left (1 to 3) that `m` draws text by, if it neither mirrors nor shears it.
fn quarter(m: [f64; 6]) -> Option<u8> {
    let scale = m[0].hypot(m[1]);
    let flat = |v: f64| v.abs() <= 1e-6 * scale;
    match m {
        _ if m[0] * m[3] - m[1] * m[2] <= 0. => None,
        [a, b, c, d, ..] if flat(a) && flat(d) && b * c < 0. => Some(if b > 0. { 1 } else { 3 }),
        [a, b, c, ..] if flat(b) && flat(c) && a < 0. => Some(2),
        _ => None,
    }
}

/// The quarter turns some text of the page is drawn by. `form_scope` edits such text on an upright view.
pub(crate) fn quarter_turns(document: &Document, page: &Page, control: Option<&ExecutionControl>) -> Result<std::collections::BTreeSet<u8>, ErrorBody> {
    let read = parsed(document, page, control)?;
    let ops = &read.ops;
    Ok(kept(document, page, ops)?.into_iter().filter_map(|(_, why)| if let Kept::Tilted(_, turns) = why { turns } else { None }).collect())
}

/// The typed reason for text drawn under the matrix `m` that is not upright.
// shortcut: a line at any other angle, mirrored or sheared is only named, not edited: a page cannot be shown at
// such an angle, so the view that makes a quarter turn upright would need every command coordinate mapped.
fn turn(m: [f64; 6], page_turned: bool) -> &'static str {
    let scale = m[0].hypot(m[1]).max(f64::MIN_POSITIVE);
    let flat = |a: f64, b: f64| a.abs() <= 1e-6 * scale && b.abs() <= 1e-6 * scale;
    match (flat(m[1], m[2]) || flat(m[0], m[3]), page_turned) {
        (true, true) => "text_edit_page_turned",
        (true, false) => "text_edit_text_turned",
        (false, _) => "text_edit_text_slanted",
    }
}

/// Where such text starts, in page space. A page may hold some beside text that is edited.
fn kept(
    document: &Document,
    page: &Page,
    ops: &[pdfcraft_content::Op],
) -> Result<Vec<([f64; 2], Kept)>, ErrorBody> {
    let resources = resources_of(document, page);
    type M = [f64; 6];
    let mul = |m: M, c: M| -> M {
        [
            m[0] * c[0] + m[1] * c[2],
            m[0] * c[1] + m[1] * c[3],
            m[2] * c[0] + m[3] * c[2],
            m[2] * c[1] + m[3] * c[3],
            m[4] * c[0] + m[5] * c[2] + c[4],
            m[4] * c[1] + m[5] * c[3] + c[5],
        ]
    };
    let n = |op: &pdfcraft_content::Op, i: usize| {
        op.num(i).filter(|v| v.is_finite()).ok_or_else(unsupported)
    };
    let matrix = |op: &pdfcraft_content::Op| -> Result<M, ErrorBody> {
        Ok([n(op, 0)?, n(op, 1)?, n(op, 2)?, n(op, 3)?, n(op, 4)?, n(op, 5)?])
    };
    const ONE: M = [1., 0., 0., 1., 0., 0.];
    let (mut ctm, mut line, mut leading, mut cut) = (ONE, ONE, 0., None::<&'static str>);
    let mut polygons = Vec::<PolygonClip>::new();
    let mut tags = Vec::new();
    let (mut saved, mut found) = (Vec::new(), Vec::new());
    for (at, op) in ops.iter().enumerate() {
        match op.op.as_slice() {
            b"q" => {
                if saved.len() >= 64 { return Err(limit()); }
                saved.push((ctm, leading, cut, polygons.clone()));
            }
            b"Q" => {
                if let Some(state) = saved.pop() { (ctm, leading, cut, polygons) = state; }
            }
            b"BMC" | b"BDC" => tags.push(tag_replaces(document, &resources, op)),
            b"EMC" => {
                tags.pop();
            }
            b"W" | b"W*" => {
                let shape = clip_shape(ops, at);
                let turned = ctm[1] != 0. || ctm[2] != 0.;
                if let Some(clip) = polygon_clip(&shape, ctm) {
                    if polygons.len() >= 64 { return Err(limit()); }
                    polygons.push(clip);
                } else if cut.is_none() && (turned || !matches!(shape, Clip::Rect(_))) {
                    cut = Some(if turned { "text_edit_clip_turned" } else { shape.reason() });
                }
            }
            b"cm" => ctm = mul(matrix(op)?, ctm),
            b"BT" => line = ONE,
            b"Tm" => line = matrix(op)?,
            b"TL" => leading = n(op, 0)?,
            b"Td" | b"TD" => {
                if op.is("TD") {
                    leading = -n(op, 1)?;
                }
                line = mul([1., 0., 0., 1., n(op, 0)?, n(op, 1)?], line);
            }
            b"T*" => line = mul([1., 0., 0., 1., 0., -leading], line),
            b"Tj" | b"TJ" | b"'" | b"\"" => {
                if matches!(op.op.as_slice(), b"'" | b"\"") {
                    line = mul([1., 0., 0., 1., 0., -leading], line);
                }
                let m = mul(line, ctm);
                // The simulated-italic lean (|c| <= a/2) is upright text, and so is a turn under 0.01 rad
                // (the paragraph reader's own limit, `reflow::select`): the string is replaced where it is drawn.
                let upright =
                    m[0] > 0. && m[3] > 0. && m[1].abs() <= 0.01 * m[0] && m[2].abs() <= m[0] / 2.;
                let why = if !upright {
                    Kept::Tilted(turn(m, page.rotation(document) != 0), quarter(m))
                } else if tags.contains(&true) {
                    Kept::Replaced
                } else if let Some(reason) = cut.or_else(|| {
                    let point = [m[4], m[5], m[4], m[5]];
                    polygons.iter().find(|p| !p.contains(point)).map(|p| p.reason)
                }) {
                    Kept::Cut(reason)
                } else {
                    continue;
                };
                found.push(([m[4], m[5]], why));
            }
            _ => {}
        }
    }
    Ok(found)
}

/// Refuses text that is never rewritten, or has a tilted piece (a turned list marker) beside it.
pub(crate) fn rewritable(
    document: &Document,
    page: &Page,
    rect: [f64; 4],
    size: f64,
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    rewritable_with(document, page, rect, size, control, &[])
}

/// `rewritable`, where turned text that starts inside one of `own` (the boxes of the item's own turned
/// list marker, wholly left of the text) is no collision: the marker is never rewritten or moved.
pub(crate) fn rewritable_with(
    document: &Document,
    page: &Page,
    rect: [f64; 4],
    size: f64,
    control: Option<&ExecutionControl>,
    own: &[[f64; 4]],
) -> Result<(), ErrorBody> {
    let read = parsed(document, page, control)?;
    let ops = &read.ops;
    for ([x, y], why) in kept(document, page, ops)? {
        let tilted = matches!(why, Kept::Tilted(..));
        if tilted && own.iter().any(|b| contains([b[0] - 0.5, b[1] - 0.5, b[2] + 0.5, b[3] + 0.5], x, y)) {
            continue;
        }
        let before = if tilted { size * 4. } else { 0.5 };
        let margin = if tilted { size } else { 0.5 };
        if x < rect[0] - before
            || x > rect[2] + margin
            || y < rect[1] - margin
            || y > rect[3] + margin
        {
            continue;
        }
        return Err(match why {
            // Its start inside the line's own box: the line itself is the turned text.
            Kept::Tilted(reason, _) if x >= rect[0] - 0.5 && x <= rect[2] + 0.5 && y >= rect[1] - 0.5 && y <= rect[3] + 0.5 => refused(
                reason,
                match reason {
                    "text_edit_page_turned" => "This page is shown turned, so its text is drawn turned in the file; it could not be read upright for editing and nothing was changed.",
                    "text_edit_text_turned" => "This text is drawn turned by a quarter turn or mirrored (an axis label, a side table) and could not be read upright for editing; nothing was changed.",
                    _ => "This text is drawn at a slant or turned by an angle that is not a quarter turn; editing it needs a rotation adapter and nothing was changed.",
                },
            ),
            Kept::Tilted(..) => refused(
                "text_edit_turned_beside",
                "Text drawn turned, mirrored or sheared (a turned list marker or label) lies beside this line, so a change here could collide with it; nothing was changed.",
            ),
            Kept::Replaced => refused(
                "text_edit_replacement_text",
                "This text is in an optional layer or carries separate replacement text, so a change here would not match it. Nothing was changed.",
            ),
            Kept::Cut(reason) => refused(
                reason,
                match reason {
                    "text_edit_clip_curved" => "This text is cut to a shape with curved edges (a rounded box); the editor cannot tell what part of new text it would hide. Nothing was changed.",
                    "text_edit_clip_compound" => "This text is cut to several shapes at once; the editor cannot tell what part of new text it would hide. Nothing was changed.",
                    "text_edit_clip_turned" => "This text is cut to a rectangle that is turned or sheared; the editor cannot tell what part of new text it would hide. Nothing was changed.",
                    _ => "This text is cut to a shape that is not a plain rectangle; the editor cannot tell what part of new text it would hide. Nothing was changed.",
                },
            ),
        });
    }
    text_clips(&ops)?.guard(rect, rect)
}

/// No hidden glyphs, marked replacements or graphics-state font changes
/// are silently flattened for writing. Stream boundaries and font objects stay owned.
pub(crate) fn preflight(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    let parsed = parsed(document, page, control)?;
    if parsed.skipped != 0 || parsed.ops.len() > 100_000 {
        return Err(unsupported());
    }
    let mut depth = 0usize;
    let all = &parsed.ops;
    text_clips(all)?;
    check_state(document, page, all)?;
    for op in all {
        checkpoint(control)?;
        if op.is("Tr") && !matches!(op.num(0), Some(0.) | Some(2.)) {
            return Err(unsupported());
        }
        if op.is("q") {
            depth += 1;
            if depth > 64 {
                return Err(limit());
            }
        } else if op.is("Q") {
            depth = depth.checked_sub(1).ok_or_else(unsupported)?;
        }
    }
    if depth != 0 {
        return Err(unsupported());
    }
    Ok(())
}

/// The `bold`, `italic` and `color` of a `text.style` command.
fn style_args(command: &Map<String, Value>) -> Result<(bool, bool, Option<[f64; 3]>), ErrorBody> {
    let flag = |key: &str| command.get(key).and_then(Value::as_bool).unwrap_or(false);
    let color = command
        .get("color")
        .filter(|v| !v.is_null())
        .map(|value| {
            let bad_color = || bad("A text colour is three finite values from zero to one.");
            let a = value
                .as_array()
                .filter(|a| a.len() == 3)
                .ok_or_else(bad_color)?;
            let mut color = [0.; 3];
            for (i, v) in a.iter().enumerate() {
                color[i] = v
                    .as_f64()
                    .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
                    .ok_or_else(bad_color)?;
            }
            Ok(color)
        })
        .transpose()?;
    Ok((flag("bold"), flag("italic"), color))
}

/// The selection inside one show operator of a line.
#[derive(Clone)]
struct CutRun {
    /// The show operator when the line is drawn by several; `None` for a line drawn by one.
    op: Option<usize>,
    /// The line character where the operator's text begins.
    off: usize,
    /// The selected entries `[lo, hi)` of the operator.
    lo: usize,
    hi: usize,
}

/// The selected part of one source line.
#[derive(Clone)]
struct Cut {
    line: usize,
    old: TextLine,
    bbox: [f64; 4],
    /// The line's show operators holding the selection, in drawing order.
    runs: Vec<CutRun>,
    /// The sibling face resource drawing the selection, or `None` when none is needed.
    swap: Option<String>,
    sim_bold: bool,
    want: (bool, bool),
}
impl Cut {
    fn changes(&self, color: Option<[f64; 3]>) -> bool {
        self.swap.is_some() || self.sim_bold || color.is_some_and(|c| c != self.old.color)
    }
}

/// Room made on a full line, in page space.
#[derive(Clone)]
struct Squeeze {
    /// What each counted word space gives up.
    per_space: f64,
    /// The width change of the edited words alone.
    change: f64,
    /// The show that holds them, and every show of the visual line with its counted spaces, in order.
    edited: usize,
    shows: Vec<(usize, usize)>,
    /// For each other line piece: how far its left and right edges move.
    moves: Vec<(usize, f64, f64)>,
}
impl Squeeze {
    /// Each show's own width change, and where it starts relative to the source.
    fn plan(&self) -> (sim_style::Shifts, sim_style::Shifts) {
        let (mut gains, mut wants, mut at) = (Default::default(), sim_style::Shifts::new(), 0.);
        for (show, spaces) in &self.shows {
            let own = if *show == self.edited { self.change } else { 0. };
            let gain = own - self.per_space * *spaces as f64;
            wants.insert(*show, at);
            sim_style::Shifts::insert(&mut gains, *show, gain);
            at += gain;
        }
        (gains, wants)
    }
}

#[derive(Clone)]
enum Action {
    /// A line replaced by shaped glyphs under its logical `/ActualText`.
    Shaped(Box<shaped::Replacement>),
    /// A column of a vertical font, rewritten in its own show operator.
    Vertical(Box<vertical::Replacement>),
    Replace {
        full: String,
        /// A page-owned widened copy of the source font, when its encoding lacks a letter.
        extension: Option<Extension>,
    },
    Style {
        block: usize,
        font: String,
        color: Option<[f64; 3]>,
        bold: bool,
        italic: bool,
    },
    /// Words of a kerned line (pdfTeX): the entries `[lo, hi)` of its single show operator are replaced by
    /// `middle`, and the kerning before and after them is kept as it is.
    Word {
        full: String,
        extension: Option<Extension>,
        /// The shows that draw the rest of the visual line and move by `advance` with it.
        followers: Vec<usize>,
        /// Set when the line is full: its word spaces give up the room the longer words need.
        squeeze: Option<Squeeze>,
        /// Where the changed words ended, in page space: only text from there on can be in the way.
        from: f64,
        lo: usize,
        hi: usize,
        middle: Vec<Object>,
        /// How far the operator's own advance changes (text space times the matrix scale), to tell runs
        /// that follow on the line and carry on from it from runs placed independently.
        advance: f64,
        /// A line that fills the text column is kept at its width: every word gap of the operator is
        /// scaled by this ratio, as TeX sets the glue of a justified line, so nothing after it moves.
        ratio: Option<f64>,
        /// The show operator to edit when the line is drawn by several; `None` is the line's own (last) one.
        op: Option<usize>,
    },
    /// Part of one or more lines: the show operators holding the selection are split and only the selected
    /// slices are restyled. `cuts` is in line order; `request` is the bold and italic asked for.
    Partial {
        cuts: Vec<Cut>,
        color: Option<[f64; 3]>,
        request: (bool, bool),
        notes: Vec<String>,
    },
    /// Whole-line bold/italic drawn by the content stream because the document has no such face.
    Simulate {
        bold: bool,
        italic: bool,
        color: Option<[f64; 3]>,
        notes: Vec<String>,
    },
}
pub struct TextMutation {
    kind: String,
    pub page: usize,
    line: usize,
    old: TextLine,
    source_box: [f64; 4],
    action: Action,
    allow_shift: bool,
}
impl TextMutation {
    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        rendered: &PageText,
        control: Option<&ExecutionControl>,
    ) -> Result<Self, ErrorBody> {
        checkpoint(control)?;
        let kind = command.get("kind").and_then(Value::as_str).unwrap_or("");
        let page = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| bad("Give a valid text-edit page."))?;
        let pages = pdfcraft_model::pages(document);
        let p = pages
            .get(page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let (width, height) = p.display_size(document);
        if !width.is_finite()
            || !height.is_finite()
            || width.ceil() * height.ceil() > MAX_PIXELS as f64
        {
            return Err(page_size());
        }
        preflight(document, p, control)?;
        let lines = source_lines(document, page)?;
        let overlay = crate::overlay::own_text(document, page, rendered, control)?;
        let spans = overlay["spans"].as_array().ok_or_else(unsupported)?;
        if spans.len() != lines.len() {
            return Err(unsupported());
        }
        let rects = command
            .get("rects")
            .filter(|v| !v.is_null())
            .map(|value| {
                let values = value
                    .as_array()
                    .filter(|a| !a.is_empty() && a.len() <= 400)
                    .ok_or_else(|| bad("Give a nonempty bounded selection."))?;
                values.iter().map(box_value).collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        let mut hits = Vec::new();
        for (index, span) in spans.iter().enumerate() {
            if span["bbox"].is_null() {
                // A line the page could not match to its glyphs is not editable, and says why when clicked.
                let under_point = box_value(&span["source_box"]).is_ok_and(|b| {
                    matches!((command.get("x").and_then(Value::as_f64), command.get("y").and_then(Value::as_f64)),
                        (Some(x), Some(y)) if contains(b, x, y))
                });
                if under_point && rects.is_none() {
                    // A vertical font without a readable column names its own reason.
                    if fallback::font_dict(document, p, &lines[index].font).is_ok_and(|f| vertical::is_vertical(document, &f)) {
                        vertical::route(document, p, &lines[index], command, control)?;
                    }
                    return Err(unmatched_line(
                        span["unmatched"]
                            .as_str()
                            .unwrap_or("overlay_source_mismatch"),
                    ));
                }
                continue;
            }
            let r = box_value(&span["bbox"])?;
            let selected = if kind == "text.style" && rects.is_some() {
                rects
                    .as_ref()
                    .is_some_and(|rects| rects.iter().any(|sel| intersection(*sel, r) > 0.))
            } else {
                let x = number(command, "x")?;
                let y = number(command, "y")?;
                if x < 0. || y < 0. || x > width || y > height {
                    return Err(bad("The text-edit point is outside the displayed page."));
                }
                contains(r, x, y)
            };
            if selected {
                hits.push((index, r));
            }
        }
        if kind == "text.style"
            && hits.len() > 1
            && let Some(rects) = &rects
        {
            // A selection over several lines keeps only the lines holding selected characters; one such
            // line is the single-line case below, several are styled together.
            let style = style_args(command)?;
            let (kept, planned) = styled_lines(document, p, &lines, hits, rects, style, control)?;
            if let Some((cuts, notes)) = planned {
                let first = &cuts[0];
                return Ok(Self {
                    kind: kind.to_owned(),
                    page,
                    line: first.line,
                    old: first.old.clone(),
                    source_box: first.bbox,
                    action: Action::Partial {
                        notes,
                        cuts,
                        color: style.2,
                        request: (style.0, style.1),
                    },
                    allow_shift: command
                        .get("allow_shift")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                });
            }
            hits = kept;
        }
        hits.sort_by(|a, b| area(a.1).total_cmp(&area(b.1)));
        let (mut index, mut source_box) = hits.first().copied().ok_or_else(|| {
            refused(
                "no_editable_text",
                "No editable source text was found at that selection.",
            )
        })?;
        if hits.len() > 1 && intersection(hits[0].1, hits[1].1) > 0. {
            return Err(refused(
                "text_edit_ambiguous",
                "Overlapping source runs need an ownership adapter before editing.",
            ));
        }
        if rects.is_some() && hits.len() != 1 {
            return Err(selection_unsupported());
        }
        let target = &lines[index];
        // Vertical text has its own writer, and every refusal about it.
        if fallback::font_dict(document, p, &target.font).is_ok_and(|f| vertical::is_vertical(document, &f)) {
            let replacement = vertical::route(document, p, target, command, control)?;
            return Ok(Self {
                kind: kind.to_owned(),
                page,
                line: index,
                old: target.clone(),
                source_box,
                action: Action::Vertical(Box::new(replacement)),
                allow_shift: false,
            });
        }
        // Shaped text is decided first: its line carries replacement text the plain path refuses.
        if kind == "text.replace"
            && !formula_run(&lines, target)
            && let Some(replacement) = shaped::route(document, p, target, command, control)?
        {
            return Ok(Self {
                kind: kind.to_owned(),
                page,
                line: index,
                old: target.clone(),
                source_box,
                action: Action::Shaped(Box::new(replacement)),
                allow_shift: false,
            });
        }
        // A turned marker of the list this line hangs in, wholly left of it, stays where it is (as in `flow::find`).
        let turned = crate::reflow::marker_pairs(&lines)
            .into_iter()
            .filter(|(m, n)| lines[*m].rect[2] <= target.rect[0] - 0.5 && (lines[*n].rect[0] - target.rect[0]).abs() < target.size)
            .map(|(m, _)| lines[m].rect)
            .collect::<Vec<_>>();
        rewritable_with(document, p, target.rect, target.size, control, &turned)?;
        let marker = if kind == "list.remove_marker" {
            let marker = marker_at(document, p, &lines, index, control)?.ok_or_else(|| {
                refused(
                    "marker_source_unsupported",
                    "No supported bullet or number begins this source item; nothing was changed.",
                )
            })?;
            index = marker.0;
            source_box = box_value(&spans[index]["bbox"])?;
            Some(marker)
        } else {
            None
        };
        let partial = rects.as_ref().is_some_and(|rects| {
            rects
                .iter()
                .map(|r| intersection(*r, source_box))
                .sum::<f64>()
                < area(source_box) * 0.95
        });
        let old = lines.get(index).cloned().ok_or_else(unsupported)?;
        if marker.is_none() && formula_run(&lines, &old) && !(kind == "text.style" && char_style::body_script(&lines, &old)) {
            return Err(refused(
                "formula_not_editable",
                "That is part of a formula (math symbols, scripts or operators); the editor changes the text beside it, not the formula.",
            ));
        }
        if !old.decodable || old.text.len() > MAX_TEXT {
            return Err(unsupported());
        }
        // A line that reaches the right edge of the text column is justified: an edit keeps its width.
        let justified =
            (old.rect[2] - lines.iter().map(|l| l.rect[2]).fold(f64::MIN, f64::max)).abs() <= 0.5;
        let allow_shift = kind == "list.remove_marker"
            || command
                .get("allow_shift")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let action = if matches!(kind, "text.replace" | "list.remove_marker") {
            let new = if marker.is_some() {
                ""
            } else {
                command
                    .get("new_text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| bad("Give replacement text."))?
            };
            if new.len() > MAX_TEXT {
                return Err(limit());
            }
            let new: String = new.nfc().collect();
            if new
                .chars()
                .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}')
            {
                return Err(refused(
                    "text_edit_line_break",
                    "A line replacement cannot introduce line breaks or control characters; use paragraph reflow.",
                ));
            }
            let full = if let Some((_, end, _, _)) = marker {
                old.text[end..].to_owned()
            } else if let Some(expected) = command.get("expect_old").and_then(Value::as_str) {
                if expected.len() > MAX_TEXT {
                    return Err(limit());
                }
                let start=old.text.find(expected).ok_or_else(||refused("expected_text_mismatch","The selected source no longer contains the expected text; nothing was replaced."))?;
                let mut full = old.text.clone();
                full.replace_range(start..start + expected.len(), &new);
                full
            } else {
                new
            };
            // Blanks left of a deleted word draw no line, so nothing could be read back for them.
            let full = if full.trim().is_empty() { String::new() } else { full };
            if full.len() > MAX_TEXT {
                return Err(limit());
            }
            if let Some(word) = Self::word_action(document, p, &lines, &old, &full, justified, control)? {
                return Ok(Self {
                    kind: kind.to_owned(),
                    page,
                    line: index,
                    old,
                    source_box,
                    action: word,
                    allow_shift,
                });
            }
            if full.contains(' ') && !fallback::draws_space(document, p, &old.font)? {
                return Err(refused(
                    "text_edit_word_split",
                    "This line leaves gaps between its words instead of drawing spaces, so it cannot be written as one run; edit one word at a time.",
                ));
            }
            let extension = match fallback::prove(document, p, &old.font, &full) {
                Ok(_) => None,
                Err(error) if error.reason == "missing_glyph" => {
                    let Some(extension) = Extension::plan(document, p, &old.font, &full)? else {
                        // Only the space is missing: a pdfTeX line spaces words with kerns, so the word was
                        // not in the one run word editing reaches; the glyph is not the real obstacle.
                        if error.details.get("missing") == Some(&json!([" "]))
                            && old.text.contains(' ')
                        {
                            return Err(refused(
                                "text_edit_word_split",
                                "That word is in a separately drawn run of this line (a different font, size or position); edit it as a whole line or edit another word.",
                            ));
                        }
                        return Err(error);
                    };
                    let mut staged = document.clone();
                    extension.install(&mut staged, p)?;
                    let widened = pdfcraft_model::pages(&staged).remove(page);
                    fallback::prove(&staged, &widened, &old.font, &full)?;
                    Some(extension)
                }
                Err(error) => return Err(error),
            };
            Action::Replace { full, extension }
        } else {
            let (bold, italic, color) = style_args(command)?;
            if partial
                && let Some(action) = partial_action(
                    document,
                    p,
                    (index, &old, source_box),
                    rects.as_deref().unwrap_or_default(),
                    (bold, italic, color),
                    control,
                )?
            {
                return Ok(Self {
                    kind: kind.to_owned(),
                    page,
                    line: index,
                    old,
                    source_box,
                    action,
                    allow_shift,
                });
            }
            // A line already drawn with simulated styling keeps it only through plain replacement
            // or further simulation; a real face or colour would rewrite around it.
            let leaning = sim_style::locate(document, p, &old, control)
                .is_ok_and(|site| site.bold() || site.italic());
            if leaning
                && color.is_some()
                && !command.contains_key("bold")
                && !command.contains_key("italic")
            {
                return Ok(Self {
                    kind: kind.to_owned(),
                    page,
                    line: index,
                    old,
                    source_box,
                    action: Action::Simulate {
                        bold: false,
                        italic: false,
                        color,
                        notes: Vec::new(),
                    },
                    allow_shift,
                });
            }
            let simulated_line = || {
                refused(
                    "text_style_simulated_line",
                    "This line already carries simulated bold or italic; undo it before choosing a real face or colour.",
                )
            };
            let font = match fallback::sibling(document, p, &old.font, &old.text, bold, italic) {
                Ok(font) => {
                    if leaning && (bold != old.bold || italic != old.italic || color.is_some()) {
                        return Err(simulated_line());
                    }
                    font
                }
                Err(error)
                    if error.reason == "source_style_face_unavailable"
                        && !(old.bold && !bold || old.italic && !italic) =>
                {
                    let site = sim_style::locate(document, p, &old, control)?;
                    if leaning && color.is_some() {
                        return Err(simulated_line());
                    }
                    let (bold, italic) = (bold && !site.bold(), italic && !site.italic());
                    if italic && let Err(message) = &site.slant {
                        return Err(refused("text_style_slant_unsafe", message));
                    }
                    let family = fallback::family(&old.base_font);
                    let family = if family.is_empty() {
                        "face"
                    } else {
                        family.as_str()
                    };
                    let subset = error.details.get("subset") == Some(&json!(true));
                    let mut notes = Vec::new();
                    if subset {
                        notes.push(format!("{family} does have this style in the document, but only as a subset without the letters in this run, so it is simulated instead."));
                    }
                    if bold {
                        notes.push(if subset {
                            "The bold is drawn by outlining the letters as well as filling them.".to_owned()
                        } else {
                            format!("This document embeds no bold {family} face, so the bold is drawn by outlining the letters as well as filling them.")
                        });
                    }
                    if italic {
                        notes.push(if subset {
                            "The italic is drawn by slanting the letters.".to_owned()
                        } else {
                            format!("This document embeds no italic {family} face, so the italic is drawn by slanting the letters.")
                        });
                    }
                    return Ok(Self {
                        kind: kind.to_owned(),
                        page,
                        line: index,
                        old,
                        source_box,
                        action: Action::Simulate {
                            bold,
                            italic,
                            color,
                            notes,
                        },
                        allow_shift,
                    });
                }
                Err(error) => return Err(error),
            };
            let blocks =
                pdfcraft_edit::text::text_blocks(document, page).map_err(|_| unsupported())?;
            let Some(block) = blocks.iter().position(|block| block.lines == [index]) else {
                // One full line of a longer paragraph is styled as a line of a selection over several.
                if let Some(rects) = &rects
                    && let Some((cut, notes)) = plan_cut(document, p, (index, &old, source_box), &pick(document, p, &old, rects, control)?, (bold, italic), false)?
                {
                    return Ok(Self {
                        kind: kind.to_owned(),
                        page,
                        line: index,
                        old,
                        source_box,
                        action: Action::Partial { cuts: vec![cut], color, request: (bold, italic), notes },
                        allow_shift,
                    });
                }
                return Err(refused("text_style_block_unsupported","This source line belongs to a multi-line or mixed-style block that needs the paragraph adapter."));
            };
            if blocks[block].text != old.text || blocks[block].editor_text != old.text {
                return Err(unsupported());
            }
            Action::Style {
                block,
                font,
                color,
                bold,
                italic,
            }
        };
        Ok(Self {
            kind: kind.to_owned(),
            page,
            line: index,
            old,
            source_box,
            action,
            allow_shift,
        })
    }
    /// A replacement inside a line drawn as one kerned `TJ` (pdfTeX) changes only the words that differ;
    /// every other word keeps its kerning. A line drawn by several show operators (font changes, links,
    /// a label and its body) is searched for the one run that holds the word. `None` when the line is not
    /// of either shape (the whole-line replacement then applies as before).
    fn word_action(
        document: &Document,
        page: &Page,
        lines: &[TextLine],
        old: &TextLine,
        full: &str,
        justified: bool,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Action>, ErrorBody> {
        let (a, b): (Vec<char>, Vec<char>) = (old.text.chars().collect(), full.chars().collect());
        let pre = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let suf = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(x, y)| x == y)
            .count()
            .min(a.len().min(b.len()) - pre);
        // Widen to whole words: kerning inside an unchanged word is never rebuilt.
        let mut lo = pre;
        while lo > 0 && a[lo - 1] != ' ' {
            lo -= 1;
        }
        let mut hi = a.len() - suf;
        while hi < a.len() && a[hi] != ' ' {
            hi += 1;
        }
        let single = sim_style::locate_in(document, page, old, control, true)
            .ok()
            .and_then(|site| {
                Parts::new(document, page, old, &site, true)
                    .ok()
                    .map(|parts| (site, parts))
            })
            .filter(|(_, parts)| parts.kerned());
        if let Some((site, parts)) = single {
            let mut action = Self::word_in_run(
                document,
                page,
                &site,
                &parts,
                [lo, hi],
                (&a, &b),
                0,
                justified,
                None,
            )?;
            Self::take_along(document, page, lines, old, vec![], &mut action, control)?;
            return Ok(Some(action));
        }
        Self::multi_run_action(document, page, lines, old, [lo, hi], (&a, &b), control)
    }

    /// The show operators that draw `old`, found backwards from the line's last one by matching each run's
    /// text to the end of the line's text (a single space may sit between two runs). The run holding
    /// `[lo, hi)` is then edited on its own. Anything that does not line up exactly is left to the caller.
    fn multi_run_action(
        document: &Document,
        page: &Page,
        lines: &[TextLine],
        old: &TextLine,
        [lo, hi]: [usize; 2],
        (a, b): (&[char], &[char]),
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Action>, ErrorBody> {
        if b.is_empty() || lo >= hi && a == b {
            return Ok(None);
        }
        let Some(runs) = Self::line_runs(document, page, old, control, true)? else {
            return Ok(None);
        };
        let ends: Vec<usize> = runs.iter().skip(1).map(|r| r.3).chain([a.len()]).collect();
        // A change that spans runs (the probe's empty replacement of a whole line, or a word cut by a font
        // change) is left to the whole-line path and its read-back guards, as before.
        let whole = runs
            .iter()
            .zip(&ends)
            .position(|((_, _, _, start), end)| *start <= lo && hi <= *end);
        // A word cut across shows (Acrobat and InDesign split after a kern: "T|owards") is edited inside the
        // one show that holds the change; its other part keeps its own place and kerning.
        let (pre, suf) = (
            a.iter().zip(b).take_while(|(x, y)| x == y).count(),
            a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count(),
        );
        let change_end = a.len() - suf.min(a.len().min(b.len()) - pre);
        let Some(k) = whole.or_else(|| {
            runs.iter()
                .zip(&ends)
                .position(|((_, _, _, start), end)| *start <= pre && change_end <= *end)
        }) else {
            return Ok(None);
        };
        let (lo, hi) = (lo.max(runs[k].3), hi.min(ends[k]));
        let (index, site, parts, start) = &runs[k];
        let mut action = Self::word_in_run(
            document,
            page,
            site,
            parts,
            [lo, hi],
            (a, b),
            *start,
            false,
            Some(*index),
        )?;
        let rest = runs[k + 1..].iter().map(|r| r.0).collect();
        Self::take_along(document, page, lines, old, rest, &mut action, control)?;
        Ok(Some(action))
    }

    /// Names the shows that move with a word edit: `rest`, the line's own later ones, and those of
    /// the pieces that read on from it.
    fn take_along(
        document: &Document,
        page: &Page,
        lines: &[TextLine],
        old: &TextLine,
        rest: Vec<usize>,
        action: &mut Action,
        control: Option<&ExecutionControl>,
    ) -> Result<(), ErrorBody> {
        let Action::Word {
            followers, from, ..
        } = action
        else {
            return Ok(());
        };
        *followers = rest;
        let mates = Self::row_mates(document, page, lines, old, control)?;
        for line in Self::same_sentence(lines, old, *from, &mates) {
            // A piece that cannot be read stays, and the check for room beside the edit sees it.
            let Some(runs) = Self::line_runs(document, page, line, control, true)? else {
                break;
            };
            followers.extend(runs.iter().map(|r| r.0));
        }
        Self::make_room(document, page, lines, old, action, control)
    }

    /// When longer words would push a line past the text column, its word spaces close up to make
    /// room, by at most 0.08 em each (about a third of a normal space). More is left to the
    /// overrun refusal: the text needs another line then.
    fn make_room(
        document: &Document,
        page: &Page,
        lines: &[TextLine],
        old: &TextLine,
        action: &mut Action,
        control: Option<&ExecutionControl>,
    ) -> Result<(), ErrorBody> {
        let Action::Word {
            advance,
            from,
            lo,
            hi,
            middle,
            ratio: None,
            op,
            squeeze,
            ..
        } = action
        else {
            return Ok(());
        };
        let column = line_limit_in(document, page, lines, old);
        let mates = Self::row_mates(document, page, lines, old, control)?;
        let sentence: Vec<&TextLine> = std::iter::once(old)
            .chain(Self::same_sentence(lines, old, *from, &mates))
            .collect();
        let edge = sentence
            .iter()
            .map(|l| visible_end(l))
            .fold(f64::MIN, f64::max);
        // A line that already passes the column keeps its own end.
        let column = column.max(edge);
        let excess = edge + *advance - column;
        if *advance <= 0. || excess <= 0.3 {
            return Ok(());
        }
        let (mut shows, mut pieces, mut edited, mut em) = (vec![], vec![], None, f64::MAX);
        for (n, line) in sentence.iter().enumerate() {
            let Some(runs) = Self::line_runs(document, page, line, control, true)? else {
                return Ok(());
            };
            if n == 0 {
                edited = (*op).or((runs.len() == 1).then(|| runs[0].0));
            }
            pieces.push((shows.len(), shows.len() + runs.len()));
            for (index, site, parts, _) in &runs {
                let mut items = parts.split(0, parts.len()).concat();
                if Some(*index) == edited {
                    let [head, _, tail] = parts.split_replace(*lo, *hi);
                    items = [head, middle.clone(), tail].concat();
                }
                let Some(space) = Self::spaces(document, page, site)? else {
                    return Ok(());
                };
                em = em.min(space.size * space.scale);
                shows.push((*index, space.tighten(&mut items, 0.)));
            }
        }
        let Some(edited) = edited else {
            return Ok(());
        };
        let count: usize = shows.iter().map(|s| s.1).sum();
        let per_space = excess / count.max(1) as f64;
        if count == 0 || per_space > 0.08 * em {
            return Ok(());
        }
        let mut plan = Squeeze {
            per_space,
            change: *advance,
            edited,
            shows,
            moves: vec![],
        };
        let (gains, wants) = plan.plan();
        for (n, (line, (first, end))) in sentence.iter().zip(pieces).enumerate() {
            let (first, last) = (plan.shows[first].0, plan.shows[end - 1].0);
            let right = wants[&last] + gains[&last];
            if n == 0 {
                *advance = right;
            } else if let Some(i) = lines.iter().position(|l| std::ptr::eq(l, *line)) {
                plan.moves.push((i, wants[&first], right));
            }
        }
        *squeeze = Some(plan);
        Ok(())
    }

    /// What is needed to close up the word spaces of the show at `site`.
    fn spaces(
        document: &Document,
        page: &Page,
        site: &sim_style::Site,
    ) -> Result<Option<partial::Spaces>, ErrorBody> {
        let Some((name, size)) = site.font() else {
            return Ok(None);
        };
        let name = std::str::from_utf8(name).map_err(|_| unsupported())?;
        let font = fallback::font_dict(document, page, name)?;
        let scale = site.tm()[0] * site.ctm()[0] * site.spacing().2;
        Ok((scale > 0.).then(|| partial::Spaces {
            metrics: pdfcraft_fonts::pdf::Metrics::from_dict(document, &font),
            size: *size,
            scale,
        }))
    }

    /// The lines after `from` that read on from `old`: each starts inside it (a footnote mark in its
    /// middle) or within one text size of where the last one ended (a bold word). A wider gap is a
    /// column or a tab stop.
    fn same_sentence<'a>(lines: &'a [TextLine], old: &TextLine, from: f64, mates: &[bool]) -> Vec<&'a TextLine> {
        let mut right: Vec<&TextLine> = lines
            .iter()
            .zip(mates)
            .filter(|(l, mate)| **mate && Self::beside(old, l) && l.rect[0] >= from - old.size * 0.2)
            .map(|(l, _)| l)
            .collect();
        right.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
        let mut edge = old.rect[2];
        right
            .into_iter()
            .take_while(|l| {
                let joined = l.rect[0] - edge <= old.size;
                edge = edge.max(l.rect[2]);
                joined
            })
            .collect()
    }

    /// The links on the part of the line that moves, at their new places.
    fn carried_links(
        &self,
        document: &Document,
        page: &Page,
        lines: &[TextLine],
    ) -> Result<Vec<(usize, Dict)>, ErrorBody> {
        let Action::Word { op, hi, advance, ratio: None, squeeze: None, .. } = &self.action else {
            return Ok(vec![]);
        };
        let old = &self.old;
        let middle = old.baseline()[1] + old.size * 0.25;
        let mut links = crate::flow::links_of(document, page)?;
        links.retain(|(_, _, r)| {
            (r[1]..r[3]).contains(&middle) && r[3] - r[1] < old.size * 2.5 && r[2] > old.rect[0]
        });
        if links.is_empty() {
            return Ok(vec![]);
        }
        // Where the change ends. Linked words are often drawn on from the text before them, so their
        // place is counted from the start of the line.
        let index = match op {
            Some(index) => *index,
            None => match sim_style::locate_in(document, page, old, None, true) {
                Ok(site) => site.index(),
                Err(_) => return Ok(vec![]),
            },
        };
        let (_, _, shows, ..) = sim_style::scan(document, page, None)?;
        let show = shows.iter().find(|s| s.index == index);
        // Where the place of the words cannot be read, the click areas stay: a little off is no reason to
        // refuse the edit.
        let Some((at, parts)) = show.and_then(|s| Some((s.at?, s.parts.as_ref()?))) else {
            return Ok(vec![]);
        };
        let from = &(at[4] + parts.advance(0, *hi) * at[0]);
        // Click areas reach a little past their words, or stop a little short of them.
        let near = old.size * 0.15;
        let mates = Self::row_mates(document, page, lines, old, None)?;
        let end = Self::same_sentence(lines, old, *from, &mates).iter().map(|l| l.rect[2]).fold(old.rect[2], f64::max);
        let links = links.into_iter().filter(|(_, _, r)| {
            r[0] < end
                && r[2] > *from - near
                && r[2] < end + old.size
        });
        Ok(links
            .map(|(n, link, r)| {
                // A link around the changed words only gets longer.
                let left = if r[0] > *from - near { r[0] + advance } else { r[0] };
                (n, crate::flow::placed_link(&link, [left, r[1], r[2] + advance, r[3]]))
            })
            .collect())
    }
    /// Which of `lines` may be read on from `old`. A piece raised or lowered beside it that the row reader
    /// attaches to another row (a limit or numerator of the formula below or above) may not.
    fn row_mates(
        document: &Document,
        page: &Page,
        lines: &[TextLine],
        old: &TextLine,
        control: Option<&ExecutionControl>,
    ) -> Result<Vec<bool>, ErrorBody> {
        let off = |l: &TextLine| {
            Self::beside(old, l) && (l.baseline()[1] - old.baseline()[1]).abs() > old.size * 0.1
        };
        if !lines.iter().any(off) {
            return Ok(vec![true; lines.len()]);
        }
        let homes = match crate::flow::home_rows(document, page, lines, control) {
            Ok(homes) => homes,
            Err(_) => {
                // A page the row reader cannot read keeps the geometric rule.
                checkpoint(control)?;
                return Ok(vec![true; lines.len()]);
            }
        };
        Ok(lines
            .iter()
            .zip(homes)
            .map(|(l, home)| !off(l) || (home - old.baseline()[1]).abs() < old.size * 0.1)
            .collect())
    }

    /// Whether `other` starts right of `line` on its baseline, or raised or lowered beside it.
    fn beside(line: &TextLine, other: &TextLine) -> bool {
        other.baseline()[0] > line.baseline()[0]
            && (other.baseline()[1] - line.baseline()[1]).abs() < line.size * 0.5
    }

    /// The show operators that draw `old` (`words` as `Parts::run` reads them), each with the character
    /// offset where its text begins in the line; `None` when they do not line up exactly with the line's text.
    fn line_runs(
        document: &Document,
        page: &Page,
        old: &TextLine,
        control: Option<&ExecutionControl>,
        words: bool,
    ) -> Result<Option<Vec<(usize, sim_style::Site, Parts, usize)>>, ErrorBody> {
        let a: Vec<char> = old.text.chars().collect();
        let indices = sim_style::show_indices(document, page, old, control)?;
        let mut end = a.len();
        let mut runs = vec![];
        for index in indices.iter().rev().take(64) {
            checkpoint(control)?;
            // A cancelled read is not a line the profile cannot read.
            let Ok(site) = sim_style::locate_run(document, page, old, control, *index) else {
                checkpoint(control)?;
                return Ok(None);
            };
            let Ok(parts) = Parts::run(document, page, &site, words) else {
                checkpoint(control)?;
                return Ok(None);
            };
            let text: Vec<char> = parts.whole_text().chars().collect();
            // A single space between two runs may belong to neither (pdfTeX word gaps) or to the earlier one.
            let fits =
                |e: usize| !text.is_empty() && text.len() <= e && a[e - text.len()..e] == text[..];
            if !fits(end) {
                if end == 0 || a[end - 1] != ' ' || !fits(end - 1) {
                    return Ok(None);
                }
                end -= 1;
            }
            let start = end - text.len();
            runs.push((*index, site, parts, start));
            end = start;
            if end == 0 {
                break;
            }
        }
        if end != 0 || runs.is_empty() {
            return Ok(None);
        }
        runs.reverse();
        Ok(Some(runs))
    }

    /// The word edit inside one show operator whose text begins at character `off` of the line.
    #[allow(clippy::too_many_arguments)]
    fn word_in_run(
        document: &Document,
        page: &Page,
        site: &sim_style::Site,
        parts: &Parts,
        [lo, hi]: [usize; 2],
        (a, b): (&[char], &[char]),
        off: usize,
        justified: bool,
        op: Option<usize>,
    ) -> Result<Action, ErrorBody> {
        let font_name = site
            .font()
            .and_then(|f| std::str::from_utf8(&f.0).ok())
            .ok_or_else(unsupported)?
            .to_owned();
        let (lo_line, hi_line) = (lo, hi);
        let (lo, hi) = (lo - off, hi - off);
        if !parts.boundary(lo) || !parts.boundary(hi) {
            return Err(refused(
                "text_edit_ligature",
                "The change touches part of a ligature (fi, fl, ff); edit the whole word instead.",
            ));
        }
        if hi > parts.len() {
            return Err(refused(
                "text_edit_word_split",
                "That word continues in a separately drawn run (a different font, size or position); edit it as a whole line or edit another word.",
            ));
        }
        let mid: String = b[lo_line..b.len() - (a.len() - hi_line)].iter().collect();
        let full: String = b.iter().collect();
        let font = fallback::font_dict(document, page, &font_name)?;
        let metrics = crate::edit_metrics::Metrics::from_dict(document, &font);
        // A subset without a space outline may still map code 32: written, it shows as an empty box.
        let spaced = metrics.encode(" ").is_some() && fallback::draws_space(document, page, &font_name)?;
        let required = if spaced { mid.clone() } else { mid.replace(' ', "") };
        let extension = match fallback::prove(document, page, &font_name, &required) {
            Ok(_) => None,
            Err(error) if error.reason == "missing_glyph" => {
                Some(Extension::plan(document, page, &font_name, &required)?.ok_or(error)?)
            }
            Err(error) => return Err(error),
        };
        let mut staged = None;
        let mut widened_page = None;
        if let Some(extension) = &extension {
            let mut candidate = document.clone();
            extension.install(&mut candidate, page)?;
            let widened = pdfcraft_model::pages(&candidate).into_iter().find(|p| p.obj == page.obj).ok_or_else(unsupported)?;
            fallback::prove(&candidate, &widened, &font_name, &required)?;
            widened_page = Some(widened);
            staged = Some(candidate);
        }
        let document = staged.as_ref().unwrap_or(document);
        let page = widened_page.as_ref().unwrap_or(page);
        let font = fallback::font_dict(document, page, &font_name)?;
        let metrics = crate::edit_metrics::Metrics::from_dict(document, &font);
        let encode = |text: &str| -> Result<Object, ErrorBody> {
            fallback::prove(document, page, &font_name, text)?;
            metrics
                .encode(text)
                .map(partial::string)
                .ok_or_else(unsupported)
        };
        let mut middle = vec![];
        if !mid.is_empty() {
            if spaced {
                middle.push(encode(&mid)?);
            } else {
                // No space glyph: a word gap is a kerning number, the one the line already uses.
                let gap = parts.gap_near(lo).unwrap_or(-250.);
                for (i, word) in mid.split(' ').enumerate() {
                    if word.is_empty() {
                        return Err(refused(
                            "text_edit_space_run",
                            "This line has no space glyph, so a space can only be a single gap between two words.",
                        ));
                    }
                    if i > 0 {
                        middle.push(pdfcraft_content::num(gap));
                    }
                    middle.push(encode(word)?);
                }
            }
        }
        let (tc, tw, th) = site.spacing();
        let size = site.font().map_or(0., |f| f.1);
        let mut new_advance = 0.;
        for object in &middle {
            match object {
                Object::String(s) => {
                    for (code, len) in metrics.codes(&s.bytes) {
                        new_advance += (metrics.width(code) * size
                            + tc
                            + if metrics.is_space(code, len) { tw } else { 0. })
                            * th;
                    }
                }
                other => new_advance -= other.as_f64().unwrap_or(0.) / 1000. * size * th,
            }
        }
        let tm = site.tm();
        let scale = tm[0].hypot(tm[1]) * site.ctm()[0].hypot(site.ctm()[1]);
        let change = new_advance - parts.advance(lo, hi);
        let ratio = if justified && change.abs() > 1e-6 {
            let [head, _, tail] = parts.split_replace(lo, hi);
            gap_ratio(head.iter().chain(&middle).chain(&tail), change, size, th)
        } else {
            None
        };
        Ok(Action::Word {
            full,
            extension,
            followers: vec![],
            squeeze: None,
            from: tm[4] * site.ctm()[0] + site.ctm()[4] + parts.advance(0, hi) * scale,
            lo,
            hi,
            middle,
            advance: if ratio.is_some() { 0. } else { change * scale },
            ratio,
            op,
        })
    }
    fn expected_text(&self) -> &str {
        match &self.action {
            Action::Replace { full, .. } | Action::Word { full, .. } => full,
            Action::Shaped(replacement) => replacement.text(),
            Action::Vertical(replacement) => &replacement.full,
            Action::Style { .. } | Action::Simulate { .. } | Action::Partial { .. } => {
                &self.old.text
            }
        }
    }
    fn target_font(&self) -> &str {
        match &self.action {
            Action::Replace { .. }
            | Action::Word { .. }
            | Action::Simulate { .. }
            | Action::Partial { .. }
            | Action::Shaped(_)
            | Action::Vertical(_) => &self.old.font,
            Action::Style { font, .. } => font,
        }
    }
    fn result_line<'a>(&self, lines: &'a [TextLine]) -> Result<Option<&'a TextLine>, ErrorBody> {
        if self.expected_text().is_empty() {
            return Ok(None);
        }
        let line = lines
            .get(self.line)
            .ok_or_else(|| failure("text_edit_readback", "The edited source line is missing."))?;
        if line.text != self.expected_text()
            || line.font != self.target_font()
            || !(near(line.size, self.old.size)
                // The reader reports a leaning text matrix as the scaled size.
                || matches!(&self.action, Action::Simulate { italic: true, .. })
                    && near(line.size, self.old.size * sim_style::SHEAR.hypot(1.)))
            || !near(line.baseline()[0], self.old.baseline()[0])
            || !near(line.baseline()[1], self.old.baseline()[1])
        {
            let differs = [
                ("text", line.text != self.expected_text()),
                ("font", line.font != self.target_font()),
                ("size", !near(line.size, self.old.size)),
                ("x", !near(line.baseline()[0], self.old.baseline()[0])),
                ("y", !near(line.baseline()[1], self.old.baseline()[1])),
            ]
            .into_iter()
            .filter_map(|(name, off)| off.then_some(name))
            .collect::<Vec<_>>();
            return Err(failure(
                "text_edit_readback",
                "The edited text, source face, size or baseline did not read back exactly.",
            )
            .detail("differs", json!(differs)));
        }
        Ok(Some(line))
    }
}

/// A paragraph of one row whose whole text was deleted: the line writer removes it and checks that, and the preview
/// is told what a paragraph preview shows.
pub(crate) struct Emptied {
    pub(crate) line: Box<dyn Mutation>,
    pub(crate) shown: Value,
}
impl Mutation for Emptied {
    fn label(&self) -> &str {
        self.line.label()
    }
    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        Ok(self.line.apply(document, control)?.map(|mut staged| {
            staged.fields.insert("flow".into(), self.shown.clone());
            staged.fields.insert("block_id".into(), Value::Null);
            staged
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        self.line.check(before, after)
    }
}

pub(crate) fn unchanged_line(before: &TextLine, after: &TextLine) -> bool {
    before.text == after.text
        && before.font == after.font
        && before.base_font == after.base_font
        && before.bold == after.bold
        && before.italic == after.italic
        && before.color == after.color
        && near(before.size, after.size)
        && before.rect.iter().zip(after.rect).all(|(a, b)| near(*a, b))
        && before
            .baseline()
            .iter()
            .zip(after.baseline())
            .all(|(a, b)| near(*a, b))
}
impl Mutation for TextMutation {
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
        let page = pages
            .get(self.page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        preflight(document, page, control)?;
        let lines = source_lines(document, self.page)?;
        let selected = lines.get(self.line).ok_or_else(unsupported)?;
        if !unchanged_line(&self.old, selected) {
            return Err(refused(
                "text_edit_source_changed",
                "The source text changed before editing; nothing was applied.",
            ));
        }
        let mates = Self::row_mates(document, page, &lines, &self.old, control)?;
        match &self.action {
            Action::Shaped(replacement) => return self.apply_shaped(replacement, document, page, control),
            Action::Vertical(replacement) => return self.apply_vertical(replacement, document, page, control),
            Action::Replace { full, extension } => {
                if full == &self.old.text {
                    return Ok(None);
                }
                if let Some(extension) = extension {
                    extension.install(document, page)?;
                }
                let edit = pdfcraft_edit::text::replace_line(document, self.page, self.line, full)
                    .map_err(|e| {
                        refused(
                            "text_edit_source_unsupported",
                            "This source structure needs a dedicated ownership/paint adapter; the text was left unchanged.",
                        )
                        .detail("engine", json!(e.to_string()))
                    })?;
                if edit.substituted.is_some() {
                    return Err(refused(
                        "source_font_substitution",
                        "The upstream editor requested another font; the candidate was discarded.",
                    ));
                }
            }
            Action::Word {
                full,
                lo,
                hi,
                middle,
                ratio,
                op,
                extension,
                followers,
                advance,
                squeeze,
                ..
            } => {
                if full == &self.old.text {
                    return Ok(None);
                }
                if let Some(extension) = extension {
                    extension.install(document, page)?;
                }
                let fresh = pdfcraft_model::pages(document);
                let page = fresh.get(self.page).ok_or_else(unsupported)?;
                let (site, parts) = if let Some(index) = op {
                    let site = sim_style::locate_run(document, page, &self.old, control, *index)?;
                    let parts = Parts::run(document, page, &site, true)?;
                    (site, parts)
                } else {
                    let site = sim_style::locate_in(document, page, &self.old, control, true)?;
                    let parts = Parts::new(document, page, &self.old, &site, true)?;
                    (site, parts)
                };
                let [mut head, _, mut tail] = parts.split_replace(*lo, *hi);
                let mut middle = middle.clone();
                // Kerning alone before the words (the gap that makes a run start with a space) stays in the
                // same operator as them; on its own it would no longer read as part of this run.
                if head.iter().all(|o| !matches!(o, Object::String(_))) {
                    head.append(&mut middle);
                    middle = std::mem::take(&mut head);
                }
                if let Some(r) = ratio {
                    let size = site.font().map_or(0., |f| f.1);
                    let th = site.spacing().2;
                    for items in [&mut head, &mut middle, &mut tail] {
                        scale_gaps(items, *r, size, th);
                    }
                }
                let (gains, wants) = match squeeze {
                    Some(plan) => plan.plan(),
                    None => (
                        [(site.index(), *advance)].into_iter().collect(),
                        followers.iter().map(|i| (*i, *advance)).collect(),
                    ),
                };
                let mut shows = vec![];
                if let Some(plan) = squeeze {
                    for (index, spaces) in plan.shows.iter().filter(|s| s.1 > 0) {
                        let other = sim_style::locate_run(document, page, &self.old, control, *index);
                        let place = if *index == site.index() {
                            &site
                        } else {
                            // Raised pieces are not on the line's baseline; read them where they are.
                            match &other {
                                Ok(found) => found,
                                Err(_) => {
                                    return Err(refused(
                                        "text_edit_overrun",
                                        "The new text would run past the right edge of the text column. Nothing was changed.",
                                    ));
                                }
                            }
                        };
                        let space = Self::spaces(document, page, place)?.ok_or_else(unsupported)?;
                        let kern = plan.per_space / (space.scale * space.size) * 1000.;
                        let done = if *index == site.index() {
                            // The three pieces are one show: only its very last space stays.
                            let mut all = [
                                std::mem::take(&mut head),
                                std::mem::take(&mut middle),
                                std::mem::take(&mut tail),
                            ]
                            .concat();
                            let done = space.tighten(&mut all, kern);
                            middle = all;
                            done
                        } else {
                            let parts = Parts::run(document, page, place, true)?;
                            let mut items = parts.split(0, parts.len()).concat();
                            let done = space.tighten(&mut items, kern);
                            shows.push((*index, partial::show_any(items).into_iter().collect()));
                            done
                        };
                        if done != *spaces {
                            return Err(unsupported());
                        }
                    }
                }
                let ops = [
                    partial::show_any(head),
                    partial::show_any(middle),
                    partial::show_any(tail),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                shows.push((site.index(), ops));
                sim_style::replace_and_carry(document, page, &site, shows, &gains, &wants)?;
            }
            Action::Style {
                block,
                font,
                color,
                bold,
                italic,
            } => {
                if *bold == self.old.bold
                    && *italic == self.old.italic
                    && color.is_none_or(|c| c == self.old.color)
                {
                    return Ok(None);
                }
                let style = BlockStyle {
                    resource: Some(font.clone()),
                    color: *color,
                    ..Default::default()
                };
                let edit =
                    pdfcraft_edit::text::rewrite_block(document, self.page, *block, None, &style)
                        .map_err(|_| unsupported())?;
                if edit.substituted.is_some() {
                    return Err(refused(
                        "source_font_substitution",
                        "The upstream editor requested another font; the candidate was discarded.",
                    ));
                }
            }
            Action::Simulate {
                bold,
                italic,
                color,
                ..
            } => {
                if !bold && !italic && color.is_none_or(|c| c == self.old.color) {
                    return Ok(None);
                }
                let site = sim_style::locate(document, page, &self.old, control)?;
                sim_style::apply(document, page, &site, &self.old, *bold, *italic, *color)?;
            }
            Action::Partial { cuts, color, .. } => {
                if !cuts.iter().any(|cut| cut.changes(*color)) {
                    return Ok(None);
                }
                // Every site is read from the unchanged page and the operators replaced in one pass.
                let mut sites: Vec<(sim_style::Site, Vec<pdfcraft_content::Op>)> = Vec::new();
                for cut in cuts.iter().filter(|cut| cut.changes(*color)) {
                    let current = lines.get(cut.line).ok_or_else(unsupported)?;
                    if !unchanged_line(&cut.old, current) {
                        return Err(refused(
                            "text_edit_source_changed",
                            "The source text changed before editing; nothing was applied.",
                        ));
                    }
                    for run in &cut.runs {
                        checkpoint(control)?;
                        let (site, parts) = if let Some(index) = run.op {
                            let site =
                                sim_style::locate_run(document, page, &cut.old, control, index)?;
                            let parts = Parts::run(document, page, &site, false)?;
                            (site, parts)
                        } else {
                            let site = sim_style::locate(document, page, &cut.old, control)?;
                            let parts = Parts::new(document, page, &cut.old, &site, false)?;
                            (site, parts)
                        };
                        let ops = restyle_run(document, page, cut, run, &site, &parts, *color)?;
                        sites.push((site, ops));
                    }
                }
                sim_style::replace_many(document, page, &mut sites)?;
            }
        }
        checkpoint(control)?;
        let after = source_lines(document, self.page)?;
        let groups = if matches!(self.action, Action::Partial { .. }) {
            Some(self.partial_groups(&lines, &after)?)
        } else {
            None
        };
        let target = if groups.is_some() {
            None
        } else {
            self.result_line(&after)?
        };
        // How far each edited line's width changed, with the line.
        let moves: Vec<(&TextLine, usize, f64)> = match (&self.action, &groups) {
            (Action::Partial { cuts, .. }, Some(groups)) => cuts
                .iter()
                .zip(groups)
                .map(|(cut, group)| {
                    let (x0, x1) = after[group.clone()]
                        .iter()
                        .fold((f64::MAX, f64::MIN), |(a, b), l| {
                            (a.min(l.rect[0]), b.max(l.rect[2]))
                        });
                    (
                        &cut.old,
                        cut.line,
                        (x1 - x0) - (cut.old.rect[2] - cut.old.rect[0]),
                    )
                })
                .collect(),
            (Action::Simulate { .. }, _) => vec![(&self.old, self.line, 0.)], // outlining and leaning keep every advance
            _ => vec![(
                &self.old,
                self.line,
                target.map_or(-self.old.rect[2] + self.old.rect[0], |l| {
                    (l.rect[2] - l.rect[0]) - (self.old.rect[2] - self.old.rect[0])
                }),
            )],
        };
        let delta = moves.iter().map(|m| m.2).sum::<f64>();
        // A removed line leaves a gap, not a shift: the check still wants every other run exactly where it was.
        if !self.allow_shift
            && !(self.expected_text().is_empty() && matches!(self.action, Action::Replace { .. } | Action::Word { .. }))
            && let Some((old, _, delta)) = moves.iter().find(|(old, line, delta)| {
                if matches!(self.action, Action::Word { .. }) {
                    return self.crowds(&lines, &after, *delta, &mates);
                }
                delta.abs() > 0.01
                    && lines.iter().enumerate().any(|(i, l)| {
                        i != *line
                            && l.baseline()[0] > old.baseline()[0]
                            && (l.baseline()[1] - old.baseline()[1]).abs() < old.size * 0.2
                    })
            })
        {
            return Err(refused(
                "text_advance_shift",
                "The replacement changes advance before another separately positioned run on this baseline; explicit shift consent is required.",
            )
            .detail("advance_delta", json!((delta * 100.).round() / 100.))
            .detail("font", json!(old.base_font))
            .detail("tier", json!("B")));
        }
        let moved = self.carried_links(document, page, &lines)?;
        let objects = crate::flow::relink(document, page, moved, vec![])?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects,
                new_objects: true,
                pages: [self.page].into_iter().collect(),
                moves_text: matches!(&self.action, Action::Replace { .. } | Action::Word { .. })
                    || matches!(&self.action, Action::Simulate { italic: true, .. })
                    || matches!(&self.action, Action::Partial { cuts, .. } if cuts.iter().any(|c| c.swap.is_some()))
                    || self.target_font() != self.old.font
                    || delta.abs() > 0.01,
                ..Default::default()
            },
            fields: Map::from_iter([
                ("reason".into(), json!(self.reason())),
                (
                    "font".into(),
                    json!(target.map_or(self.old.base_font.as_str(), |l| l.base_font.as_str())),
                ),
                ("delta".into(), json!((delta * 100.).round() / 100.)),
                (
                    "notes".into(),
                    json!(match &self.action {
                        Action::Simulate { notes, .. } | Action::Partial { notes, .. } =>
                            notes.clone(),
                        Action::Replace { extension: Some(x), .. }
                        | Action::Word { extension: Some(x), .. } => vec![format!(
                            "The font's encoding was widened on this page for: {}. The original font object is unchanged.",
                            x.chars()
                                .iter()
                                .map(char::to_string)
                                .collect::<Vec<_>>()
                                .join(" ")
                        )],
                        _ => vec![],
                    }),
                ),
            ]),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        match &self.action {
            Action::Shaped(replacement) => self.check_shaped(replacement, before, after),
            Action::Vertical(replacement) => self.check_vertical(replacement, before, after),
            _ => self.check_all(before, after),
        }
    }
}
impl TextMutation {
    /// The reference's wording: `Applied bold and colour to this run.` followed by its notes.
    fn reason(&self) -> String {
        let (bold, italic, color, notes, whole) = match &self.action {
            Action::Shaped(_) => return "Text replaced with shaped glyphs.".to_owned(),
            Action::Vertical(_) => return "Vertical text replaced in its source font.".to_owned(),
            Action::Replace { .. } => {
                if self.kind == "list.remove_marker" {
                    let standalone = format!("{} body", self.old.text.trim());
                    if let Some((_, label, kind)) =
                        marker_prefix(&self.old.text).or_else(|| marker_prefix(&standalone))
                    {
                        return format!("Removed the {kind} {label:?}.");
                    }
                }
                return "Text replaced in its source font.".to_owned();
            }
            Action::Word { .. } => {
                return "Words replaced in their source font; the kerning around them is kept."
                    .to_owned();
            }
            Action::Style {
                bold,
                italic,
                color,
                ..
            } => (*bold, *italic, color.is_some(), &[][..], true),
            Action::Simulate {
                bold,
                italic,
                color,
                notes,
            } => (*bold, *italic, color.is_some(), notes.as_slice(), true),
            Action::Partial {
                request,
                color,
                notes,
                ..
            } => (
                request.0,
                request.1,
                color.is_some(),
                notes.as_slice(),
                false,
            ),
        };
        let words = [(bold, "bold"), (italic, "italic"), (color, "colour")]
            .into_iter()
            .filter_map(|(on, word)| on.then_some(word))
            .collect::<Vec<_>>();
        let words = if words.is_empty() {
            "the requested style".to_owned()
        } else {
            words.join(" and ")
        };
        std::iter::once(format!(
            "Applied {words} to {}.",
            if whole {
                "this run"
            } else {
                "the selected text"
            }
        ))
        .chain(notes.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
    }

    /// After a partial edit, the lines each cut became (in cut order): a cut line is read back as the
    /// pieces that together spell its text, every other line exactly as before.
    fn partial_groups(
        &self,
        old: &[TextLine],
        new: &[TextLine],
    ) -> Result<Vec<std::ops::Range<usize>>, ErrorBody> {
        let Action::Partial { cuts, .. } = &self.action else {
            return Ok(Vec::new());
        };
        read_groups(old, new, cuts)
    }

    /// One cut read back: the selected pieces carry the requested style, the rest the old one.
    fn check_cut(
        &self,
        cut: &Cut,
        color: Option<[f64; 3]>,
        pieces: &[TextLine],
    ) -> Result<(), ErrorBody> {
        let bad = |message: &str| failure("text_edit_style", message);
        if !cut.changes(color) {
            return match pieces {
                [one] if unchanged_line(&cut.old, one) => Ok(()),
                _ => Err(bad("A line the style leaves as it is changed.")),
            };
        }
        let strip = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
        let chars = cut.old.text.chars().collect::<Vec<_>>();
        let count = |n: usize| {
            strip(&chars[..n].iter().collect::<String>())
                .chars()
                .count()
        };
        // The selected stretches in readable characters, neighbouring ones joined.
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for run in &cut.runs {
            let (lo, hi) = (count(run.off + run.lo), count(run.off + run.hi));
            match ranges.last_mut() {
                Some(last) if lo <= last.1 => last.1 = last.1.max(hi),
                _ => ranges.push((lo, hi)),
            }
        }
        let mut seen = 0;
        for line in pieces {
            let n = strip(&line.text).chars().count();
            let (a, b) = (seen, seen + n);
            seen = b;
            if n == 0 {
                continue;
            }
            let inside = ranges.iter().any(|r| a >= r.0 && b <= r.1);
            // Outlined bold alone changes no face or colour, so the reader joins the selection to its
            // neighbours; the outline count below proves it.
            let joined = cut.swap.is_none() && color.is_none_or(|c| c == cut.old.color);
            if !inside && !joined && !ranges.iter().all(|r| b <= r.0 || a >= r.1) {
                return Err(bad("A styled piece straddles the selection boundary."));
            }
            let (font, bold, italic, colour) = if inside {
                (
                    cut.swap.as_deref().unwrap_or(&cut.old.font),
                    if cut.swap.is_some() {
                        cut.want.0
                    } else {
                        cut.old.bold
                    },
                    if cut.swap.is_some() {
                        cut.want.1
                    } else {
                        cut.old.italic
                    },
                    color.unwrap_or(cut.old.color),
                )
            } else {
                (
                    cut.old.font.as_str(),
                    cut.old.bold,
                    cut.old.italic,
                    cut.old.color,
                )
            };
            if line.font != font
                || line.bold != bold
                || line.italic != italic
                || line.color != colour
                || !near(line.size, cut.old.size)
                || !near(line.baseline()[1], cut.old.baseline()[1])
            {
                return Err(bad(
                    "The requested partial style did not read back exactly.",
                ));
            }
        }
        if !near(pieces[0].baseline()[0], cut.old.baseline()[0]) {
            return Err(bad("The styled line moved."));
        }
        Ok(())
    }

    fn check_partial(
        &self,
        before: &Document,
        after: &Document,
        old: &[TextLine],
        new: &[TextLine],
        new_pages: &[Page],
    ) -> Result<(), ErrorBody> {
        let Action::Partial { cuts, color, .. } = &self.action else {
            return Ok(());
        };
        let groups = self.partial_groups(old, new)?;
        for (cut, group) in cuts.iter().zip(&groups) {
            self.check_cut(cut, *color, &new[group.clone()])?;
        }
        let strokes = |document: &Document| -> Result<usize, ErrorBody> {
            let page = &pdfcraft_model::pages(document)[self.page];
            Ok(pieces(document, page, None)?
                .parse()
                .ops
                .iter()
                .filter(|op| op.is("Tr") && op.num(0) == Some(2.))
                .count())
        };
        let outlined = cuts
            .iter()
            .filter(|cut| cut.sim_bold)
            .map(|cut| cut.runs.len())
            .sum::<usize>();
        if strokes(after)? != strokes(before)? + outlined {
            return Err(failure(
                "text_edit_style",
                "The simulated bold did not read back exactly.",
            ));
        }
        let mut renderer = None;
        let layer = crate::render::extract_text(after, &mut renderer, self.page, None)?;
        let overlay = crate::overlay::page_overlay(after, self.page, &layer, "", false, None)?;
        let (w, h) = new_pages[self.page].display_size(after);
        let outside = |r: [f64; 4]| (-r[0]).max(r[2] - w).max(-r[1]).max(r[3] - h).max(0.);
        // Pixels outside every edited line (before and after) stay as they were.
        let mut total = self.source_box;
        for (cut, group) in cuts.iter().zip(groups) {
            let mut region = cut.bbox;
            for i in group {
                region = union(region, span_box(&overlay, i)?);
            }
            if outside(region) > outside(cut.bbox) + 0.5 {
                return Err(refused(
                    "text_edit_overflow",
                    "The restyled text would be drawn outside the page. Nothing was changed.",
                ));
            }
            total = union(total, region);
        }
        pixel_guard(before, after, self.page, total)
    }

    /// `b` is `a` moved right by `dx` along the edited line's baseline, nothing else changed.
    fn carried_line(&self, a: &TextLine, b: &TextLine, dx: f64, mate: bool) -> bool {
        let close = |x: f64, y: f64| (x - y).abs() < 0.05;
        mate
            && Self::beside(&self.old, a)
            && a.text == b.text
            && a.font == b.font
            && a.base_font == b.base_font
            && a.bold == b.bold
            && a.italic == b.italic
            && a.color == b.color
            && close(a.size, b.size)
            && close(a.rect[0] + dx, b.rect[0])
            && close(a.rect[2] + dx, b.rect[2])
            && close(a.rect[1], b.rect[1])
            && close(a.rect[3], b.rect[3])
            && close(a.baseline()[0] + dx, b.baseline()[0])
            && close(a.baseline()[1], b.baseline()[1])
    }

    /// Whether a line piece moved exactly as planned with a word edit that changed its line by `dx`.
    fn moved_along(&self, i: usize, a: &TextLine, b: &TextLine, dx: f64, mates: &[bool]) -> bool {
        let planned = match &self.action {
            Action::Word {
                squeeze: Some(plan),
                ..
            } => plan.moves.iter().find(|m| m.0 == i),
            _ => None,
        };
        let Some((_, left, right)) = planned else {
            return self.carried_line(a, b, dx, mates[i]);
        };
        let close = |x: f64, y: f64| (x - y).abs() < 0.08;
        a.text == b.text
            && a.font == b.font
            && a.bold == b.bold
            && a.italic == b.italic
            && a.color == b.color
            && near(a.size, b.size)
            && close(a.rect[0] + left, b.rect[0])
            && close(a.rect[2] + right, b.rect[2])
            && close(a.rect[1], b.rect[1])
            && close(a.rect[3], b.rect[3])
            && close(a.baseline()[1], b.baseline()[1])
    }

    /// Whether a word edit that moved its line by `dx` now meets text that stayed (a column), or
    /// left text that read on from it behind.
    fn crowds(&self, before: &[TextLine], after: &[TextLine], dx: f64, mates: &[bool]) -> bool {
        let Action::Word { from, squeeze, .. } = &self.action else {
            return false;
        };
        let (from, dx) = (*from, squeeze.as_ref().map_or(dx, |plan| plan.change));
        if dx.abs() <= 0.01 || before.len() != after.len() {
            return false;
        }
        let sentence: Vec<f64> = Self::same_sentence(before, &self.old, from, mates)
            .iter()
            .map(|l| l.rect[0])
            .collect();
        let (mut edge, mut stayed) = (after[self.line].rect[2], vec![]);
        for (i, (a, b)) in before.iter().zip(after).enumerate() {
            if i == self.line
                || !mates[i]
                || !Self::beside(&self.old, a)
                || a.rect[0] < from - self.old.size * 0.2
            {
                continue;
            }
            if self.moved_along(i, a, b, dx, mates) {
                edge = edge.max(b.rect[2]);
            } else {
                stayed.push((a.rect[0], sentence.contains(&a.rect[0])));
            }
        }
        stayed
            .into_iter()
            .any(|(x, reads_on)| reads_on || dx > 0. && x < edge + self.old.size * 0.2)
    }

    fn check_all(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let old_pages = pdfcraft_model::pages(before);
        let new_pages = pdfcraft_model::pages(after);
        if old_pages.len() != new_pages.len() {
            return Err(failure(
                "text_edit_pages",
                "Text editing changed the page structure.",
            ));
        }
        let (a, b) = (&old_pages[self.page], &new_pages[self.page]);
        let moved = self.carried_links(before, a, &source_lines(before, self.page)?)?;
        crate::flow::links_kept((before, a), (after, b), moved, vec![])?;
        for (index, (a, b)) in old_pages.iter().zip(&new_pages).enumerate() {
            if a.obj != b.obj {
                return Err(failure(
                    "text_edit_pages",
                    "Text editing changed a page identity.",
                ));
            }
            let mut ad = a.dict.clone();
            let mut bd = b.dict.clone();
            if index == self.page {
                ad.remove(b"Contents");
                bd.remove(b"Contents");
                ad.remove(b"Resources");
                bd.remove(b"Resources");
                // The links on the line may have moved; that is compared below, one by one.
                ad.remove(b"Annots");
                bd.remove(b"Annots");
                let widened = matches!(&self.action, Action::Replace { extension: Some(x), .. } | Action::Word { extension: Some(x), .. }
                    if x.preserved(before, a, after, b));
                if !widened
                    && fallback::resource_snapshot(before, a)
                        != fallback::resource_snapshot(after, b)
                {
                    return Err(failure(
                        "text_edit_fonts",
                        "Text editing changed a source font or unrelated resource.",
                    ));
                }
            }
            if !crate::subset_extend::same_dict(ad, bd) {
                return Err(failure(
                    "text_edit_page_attributes",
                    "Text editing changed unrelated page attributes.",
                ));
            }
        }
        let old = source_lines(before, self.page)?;
        let mates = Self::row_mates(before, &old_pages[self.page], &old, &self.old, None)?;
        let new = source_lines(after, self.page)?;
        wrappers_kept(before, after, self.page)?;
        if old.len() == new.len() {
            let clips = text_clips(&pieces(before, &old_pages[self.page], None)?.parse().ops)?;
            for (a, b) in old.iter().zip(&new) {
                clips.guard(a.rect, b.rect)?;
            }
        }
        if matches!(self.action, Action::Partial { .. }) {
            return self.check_partial(before, after, &old, &new, &new_pages);
        }
        let removed = usize::from(self.expected_text().is_empty());
        if old.len() != new.len() + removed {
            return Err(failure(
                "text_edit_runs",
                "Text editing added or removed an unrelated source run.",
            ));
        }
        // Words changing width carry the rest of their baseline along: runs drawn after the edited one
        // continue from where it ends. Those may move by exactly that change and no further than the
        // text column (the widest line on the page) reaches.
        let shift = match &self.action {
            Action::Word { .. } => self
                .result_line(&new)?
                .map(|t| (t.rect[2] - t.rect[0]) - (self.old.rect[2] - self.old.rect[0])),
            _ => None,
        };
        let right_limit = line_limit_in(before, &old_pages[self.page], &old, &self.old);
        let overruns = |l: &TextLine, before: f64| visible_end(l) > right_limit.max(before) + 0.5;
        let mut carried = vec![];
        let mut carried_ink = f64::MIN; // the carried runs' boxes also span blanks at their end
        // A whole-line replacement (a word cut across shows) can grow past the column as well.
        if matches!(self.action, Action::Word { .. } | Action::Replace { .. })
            && let Some(t) = self.result_line(&new)?
            && overruns(t, visible_end(&self.old))
        {
            return Err(refused(
                "text_edit_overrun",
                "The new text would run past the right edge of the text column. Nothing was changed.",
            ));
        }
        for (i, a) in old.iter().enumerate() {
            if i == self.line {
                continue;
            }
            let j = if removed == 1 && i > self.line {
                i - 1
            } else {
                i
            };
            if let (Some(dx), Some(b)) = (shift, new.get(j))
                && !unchanged_line(a, b)
                && self.moved_along(i, a, b, dx, &mates)
            {
                if overruns(b, visible_end(a)) {
                    return Err(refused(
                        "text_edit_overrun",
                        "A run after the edit would be carried past the right edge of the text column. Nothing was changed.",
                    ));
                }
                carried.push((a.rect, b.rect));
                carried_ink = carried_ink.max(visible_end(b));
                continue;
            }
            if !new.get(j).is_some_and(|b| unchanged_line(a, b)) {
                return Err(failure(
                    "text_edit_runs",
                    "Text editing moved or restyled unrelated text.",
                ));
            }
        }
        let target = self.result_line(&new)?;
        // Where the line now reaches further right, the page must have been empty: no box edge,
        // picture or other text.
        if let Some(t) = target
            && matches!(self.action, Action::Word { .. } | Action::Replace { .. })
        {
            let ends = |one: f64, at: usize| {
                carried.iter().map(|c: &([f64; 4], [f64; 4])| [c.0[2], c.1[2]][at]).fold(one, f64::max)
            };
            let (from, to) = (ends(visible_end(&self.old), 0), ends(visible_end(t), 1));
            if to > from + 0.5 {
                let [y, size] = [t.baseline()[1], self.old.size];
                let page = &old_pages[self.page];
                let area = |x0: f64, x1: f64| {
                    crate::overlay::displayed_box(page, before, [x0, y - size * 0.15, x1, y + size * 0.65])
                };
                // From past the pixel the last letter itself ends in, and its slant, to the last pixel the new
                // end fills by half: ink stops a little before the advance, and a title may just fit its bar.
                let (left, right) = (from + (size * 0.2).max(1.5), to - size * 0.05 - 0.5);
                let strip = area(left, right)?;
                let drawn = rgba(before, self.page)?;
                if left < right
                    && !crate::flow::one_colour(&drawn, strip)
                    && !goes_on(&drawn, &background(before, page, self.page)?, area(self.old.rect[0], from)?, strip)
                {
                    return Err(refused(
                        "text_edit_overrun",
                        "The longer text would run into something drawn beside it. Nothing was changed.",
                    ));
                }
                // Something painted later (the white ground of the next chart) may cover the new end.
                let ink = visible_end(t).max(carried_ink);
                let end = area(left.max(ink - size), ink)?;
                if left < ink - size * 0.05 - 0.5
                    && same_pixels(&drawn, &rgba(after, self.page)?, end)
                    && !same_pixels(&drawn, &background(before, page, self.page)?, area(self.old.rect[0], from)?)
                {
                    return Err(refused(
                        "text_edit_overrun",
                        "The end of the longer text would be hidden behind something drawn over it. Nothing was changed.",
                    ));
                }
            }
        }
        if let (Some(target), Action::Word { advance, .. }) = (target, &self.action)
            && ((target.rect[2] - target.rect[0]) - (self.old.rect[2] - self.old.rect[0]) - advance)
                .abs()
                > 0.05
        {
            return Err(refused(
                "text_edit_followers",
                "Text later on this line is positioned independently of the words changed, so it would overlap or leave a gap. Nothing was changed.",
            ));
        }
        if let Some(target) = target {
            match &self.action {
                // Shaped and vertical lines have their own checks.
                Action::Partial { .. } | Action::Shaped(_) | Action::Vertical(_) => {}
                Action::Replace { .. } | Action::Word { .. } => {
                    if target.color != self.old.color
                        || target.bold != self.old.bold
                        || target.italic != self.old.italic
                    {
                        return Err(failure(
                            "text_edit_style",
                            "Replacement changed the source style.",
                        ));
                    }
                }
                Action::Style {
                    color,
                    bold,
                    italic,
                    ..
                } => {
                    if target.color != color.unwrap_or(self.old.color)
                        || target.bold != *bold
                        || target.italic != *italic
                    {
                        return Err(failure(
                            "text_edit_style",
                            "The requested source style did not read back exactly.",
                        ));
                    }
                }
                Action::Simulate {
                    bold,
                    italic,
                    color,
                    ..
                } => {
                    // The face stays the source's own; only the drawing operators changed.
                    let site = sim_style::locate(after, &new_pages[self.page], target, None)?;
                    if target.color != color.unwrap_or(self.old.color)
                        || target.bold != self.old.bold
                        || target.italic != self.old.italic
                        || *bold && !site.bold()
                        || *italic && !site.italic()
                    {
                        return Err(failure(
                            "text_edit_style",
                            "The simulated source style did not read back exactly.",
                        ));
                    }
                }
            }
        }
        let mut renderer = None;
        let layer = crate::render::extract_text(after, &mut renderer, self.page, None)?;
        let overlay = crate::overlay::page_overlay(after, self.page, &layer, "", false, None)?;
        let region = if removed == 1 {
            self.source_box
        } else {
            let edited = span_box(&overlay, self.line)?;
            // A wider line may only be drawn where the page shows it: clipped glyphs still read
            // back from the content stream but vanish for every reader.
            let (w, h) = new_pages[self.page].display_size(after);
            let outside = |r: [f64; 4]| (-r[0]).max(r[2] - w).max(-r[1]).max(r[3] - h).max(0.);
            let over = outside(edited);
            if over > outside(self.source_box) + 0.5 {
                return Err(refused(
                    "text_edit_overflow",
                    "The replacement would be drawn outside the page; shorten it or use paragraph reflow. Nothing was changed.",
                )
                .detail("overflow", json!((over * 100.).round() / 100.)));
            }
            let lean = if matches!(&self.action, Action::Simulate { italic: true, .. }) {
                self.old.size * sim_style::SHEAR
            } else {
                0.
            };
            let mut region = union(self.source_box, edited);
            for (was, now) in &carried {
                region = union(
                    region,
                    crate::overlay::displayed_box(&old_pages[self.page], before, *was)?,
                );
                region = union(
                    region,
                    crate::overlay::displayed_box(&new_pages[self.page], after, *now)?,
                );
            }
            let [x0, y0, x1, y1] = region;
            [x0, y0, x1 + lean, y1]
        };
        pixel_guard(before, after, self.page, region)?;
        Ok(())
    }
}

pub(crate) fn rgba(document: &Document, page: usize) -> Result<(u32, u32, Vec<u8>), ErrorBody> {
    let selected = pdfcraft_model::pages(document)
        .into_iter()
        .nth(page)
        .ok_or_else(unsupported)?;
    let size = selected.display_size(document);
    if size.0.ceil() * size.1.ceil() > MAX_PIXELS as f64 {
        return Err(page_size());
    }
    crate::render::pixels(document, page, size)
}
/// The page in both documents, drawn at the same time.
fn both(before: &Document, after: &Document, page: usize) -> Result<[(u32, u32, Vec<u8>); 2], ErrorBody> {
    std::thread::scope(|scope| {
        let old = scope.spawn(|| rgba(before, page));
        let new = rgba(after, page);
        Ok([old.join().map_err(|_| unsupported())??, new?])
    })
}
pub(crate) fn pixel_guard(
    before: &Document,
    after: &Document,
    page: usize,
    region: [f64; 4],
) -> Result<(), ErrorBody> {
    let [(w, h, a), (aw, ah, b)] = both(before, after, page)?;
    if w != aw || h != ah || a.len() != b.len() {
        return Err(failure(
            "text_edit_pixels",
            "The text edit changed the page raster dimensions.",
        ));
    }
    let rect = [
        region[0] - 3.,
        region[1] - 3.,
        region[2] + 3.,
        region[3] + 3.,
    ];
    // The whole outside area is read, so a refusal can say where and how much changed.
    let (mut count, mut bounds) = (0u32, [f64::MAX, f64::MAX, f64::MIN, f64::MIN]);
    for (y, (old, new)) in a
        .chunks_exact(w as usize * 4)
        .zip(b.chunks_exact(w as usize * 4))
        .enumerate()
    {
        for (x, (old, new)) in old
            .as_chunks::<4>()
            .0
            .iter()
            .zip(new.as_chunks::<4>().0)
            .enumerate()
        {
            if !contains(rect, x as f64 + 0.5, y as f64 + 0.5) && old != new {
                count += 1;
                bounds = [
                    bounds[0].min(x as f64),
                    bounds[1].min(y as f64),
                    bounds[2].max(x as f64 + 1.),
                    bounds[3].max(y as f64 + 1.),
                ];
            }
        }
    }
    if count > 0 {
        return Err(failure(
            "text_edit_pixels",
            "Pixels outside the selected source line changed.",
        )
        .detail("changed_pixels", json!(count))
        .detail("changed_box", json!(bounds)));
    }
    Ok(())
}

/// The page inside `region` (padded as in `pixel_guard`) differs only where `ink` (displayed space) lies: what a
/// background shows between and around the old and new glyphs is exactly what it showed before.
pub(crate) fn pixel_guard_inside(
    before: &Document,
    after: &Document,
    page: usize,
    region: [f64; 4],
    ink: &[[f64; 4]],
) -> Result<(), ErrorBody> {
    let [(w, h, a), (aw, ah, b)] = both(before, after, page)?;
    if w != aw || h != ah || a.len() != b.len() {
        return Err(failure("text_edit_pixels", "The text edit changed the page raster dimensions."));
    }
    let clip = |v: f64, max: u32| v.floor().clamp(0., f64::from(max)) as usize;
    let rect = [region[0] - 3., region[1] - 3., region[2] + 3., region[3] + 3.];
    let (x0, y0, x1, y1) = (clip(rect[0], w), clip(rect[1], h), clip(rect[2].ceil(), w), clip(rect[3].ceil(), h));
    // A mask of the pixels the glyphs may change, so the pass over the region stays one pass.
    let mut allowed = vec![false; (x1.saturating_sub(x0)) * (y1.saturating_sub(y0))];
    for r in ink {
        let (a0, b0, a1, b1) = (clip(r[0], w).max(x0), clip(r[1], h).max(y0), clip(r[2].ceil(), w).min(x1), clip(r[3].ceil(), h).min(y1));
        for y in b0..b1 {
            allowed[(y - y0) * (x1 - x0) + (a0 - x0)..(y - y0) * (x1 - x0) + a1.max(a0) - x0].fill(true);
        }
    }
    let mut count = 0u32;
    for y in y0..y1 {
        for x in x0..x1 {
            let at = (y * w as usize + x) * 4;
            if a[at..at + 4] != b[at..at + 4] && !allowed[(y - y0) * (x1 - x0) + (x - x0)] {
                count += 1;
            }
        }
    }
    if count > 0 {
        return Err(failure("text_edit_pixels", "A background behind the paragraph changed where no text is drawn.")
            .detail("changed_pixels", json!(count)));
    }
    Ok(())
}

/// `partial_groups` for any set of cuts.
fn read_groups(
    old: &[TextLine],
    new: &[TextLine],
    cuts: &[Cut],
) -> Result<Vec<std::ops::Range<usize>>, ErrorBody> {
    let split = || failure("text_edit_runs", "The styled line was split unexpectedly.");
    let stripped = |s: &str| s.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let (mut groups, mut at) = (Vec::new(), 0);
    for (i, line) in old.iter().enumerate() {
        let Some(cut) = cuts.iter().find(|cut| cut.line == i) else {
            if !new.get(at).is_some_and(|b| unchanged_line(line, b)) {
                return Err(failure(
                    "text_edit_runs",
                    "Text editing moved or restyled unrelated text.",
                ));
            }
            at += 1;
            continue;
        };
        let want = stripped(&cut.old.text);
        if want.is_empty() {
            return Err(split());
        }
        let (start, mut seen) = (at, String::new());
        while seen.len() < want.len() {
            let piece = new.get(at).ok_or_else(split)?;
            seen.push_str(&stripped(&piece.text));
            at += 1;
        }
        // A piece of only spaces beside the styled text belongs to it, unless it is the next old line.
        while let Some(piece) = new.get(at)
            && stripped(&piece.text).is_empty()
            && !old.get(i + 1).is_some_and(|n| unchanged_line(n, piece))
        {
            at += 1;
        }
        if seen != want {
            return Err(failure(
                "text_edit_style",
                "The styled line's text did not read back exactly.",
            ));
        }
        groups.push(start..at);
    }
    if at != new.len() {
        return Err(split());
    }
    Ok(groups)
}

/// The operators that draw one show operator with its selected slice styled and the rest as it was.
fn restyle_run(
    document: &Document,
    page: &Page,
    cut: &Cut,
    run: &CutRun,
    site: &sim_style::Site,
    parts: &Parts,
    color: Option<[f64; 3]>,
) -> Result<Vec<pdfcraft_content::Op>, ErrorBody> {
    let [head, mid, tail] = parts.split(run.lo, run.hi);
    let (name, size) = site.font().cloned().ok_or_else(unsupported)?;
    let (mut before, mut after) = sim_style::wrap(site, size, cut.sim_bold, false, color);
    let mut middle = mid;
    if let Some(resource) = &cut.swap {
        let font = fallback::font_dict(document, page, resource)?;
        let codes = crate::edit_metrics::Metrics::from_dict(document, &font)
            .encode(&parts.text(run.lo, run.hi))
            .ok_or_else(unsupported)?;
        middle = vec![partial::string(codes)];
        before.insert(0, partial::font_op(resource.as_bytes(), size));
        after.push(partial::font_op(&name, size));
    }
    // Kerning alone still moves the text matrix for what follows, so it is kept.
    Ok([partial::show_any(head)]
        .into_iter()
        .flatten()
        .chain(before)
        .chain(partial::show(middle))
        .chain(after)
        .chain(partial::show_any(tail))
        .collect())
}

fn selection_unsupported() -> ErrorBody {
    refused(
        "text_style_selection_unsupported",
        "This native style profile styles a selection only when each selected line is drawn by plain text-showing operators in its own face and size, each character one plain code.",
    )
}

/// A selected run drawn in a face or size other than its line's, which this profile cannot style; names it.
fn run_face(site: &sim_style::Site, text: &str) -> ErrorBody {
    let font = site.font().map_or_else(String::new, |f| String::from_utf8_lossy(&f.0).into_owned());
    refused(
        "text_style_run_face",
        "A selected run of this line is drawn in another face or size than the rest of the line, so it cannot take this style; nothing was changed.",
    )
    .detail("font", json!(font))
    .detail("run", json!(text))
}

/// A show operator holding selected characters, read with the graphics state it is drawn in.
struct Picked {
    site: sim_style::Site,
    parts: Parts,
    run: CutRun,
}

/// The show operators of `old` that hold characters inside `rects`, each with its selected entries;
/// empty when no character of the line is selected.
fn pick(
    document: &Document,
    page: &Page,
    old: &TextLine,
    rects: &[[f64; 4]],
    control: Option<&ExecutionControl>,
) -> Result<Vec<Picked>, ErrorBody> {
    let single = sim_style::locate(document, page, old, control)
        .and_then(|site| Parts::new(document, page, old, &site, false).map(|parts| (site, parts)));
    let mut picked = Vec::new();
    match single {
        Ok((site, parts)) => {
            if let Some((lo, hi)) = parts.select(document, page, &site, rects)? {
                let run = CutRun {
                    op: None,
                    off: 0,
                    lo,
                    hi,
                };
                picked.push(Picked { site, parts, run });
            }
        }
        // A line drawn by several show operators: each operator the selection touches must be drawn in the
        // line's own face and size, and its text is proved to be its slice of the line.
        Err(error) => {
            let runs = TextMutation::line_runs(document, page, old, control, false)?
                .filter(|runs| runs.len() > 1)
                .ok_or(error)?;
            let size = runs[0].1.font().map(|f| f.1);
            let mut carried = 0.;
            let mut previous: Option<(usize, f64)> = None;
            for (index, site, mut parts, start) in runs {
                // `locate_run` gives the text matrix without the advance of the shows before it.
                carried = match previous {
                    Some((from, advance)) if !site.repositioned_since(from) => carried + advance,
                    _ => 0.,
                };
                previous = Some((index, parts.total_advance()));
                parts.shift(carried);
                if let Some((lo, hi)) = parts.select(document, page, &site, rects)? {
                    // The reader joins a space drawn in another subset or size to its line; that space is
                    // styled in its own state. A letter in another face keeps the line's profile out.
                    let own = site
                        .font()
                        .is_some_and(|f| f.0 == old.font.as_bytes() && Some(f.1) == size);
                    if !own && !parts.text(lo, hi).trim().is_empty() {
                        return Err(run_face(&site, &parts.text(lo, hi)));
                    }
                    let run = CutRun {
                        op: Some(index),
                        off: start,
                        lo,
                        hi,
                    };
                    picked.push(Picked { site, parts, run });
                }
            }
        }
    }
    Ok(picked)
}

/// Plan the styling of `picked`, the selection inside one line, and the notes to show; `None` when the
/// selection is the whole of a line drawn by one operator and `whole_ok` leaves that to whole-line styling.
fn plan_cut(
    document: &Document,
    page: &Page,
    (line, old, bbox): (usize, &TextLine, [f64; 4]),
    picked: &[Picked],
    (bold, italic): (bool, bool),
    whole_ok: bool,
) -> Result<Option<(Cut, Vec<String>)>, ErrorBody> {
    if whole_ok
        && let [one] = picked
        && one.run.op.is_none()
        && (one.run.lo, one.run.hi) == (0, one.parts.len())
    {
        return Ok(None);
    }
    if picked.iter().any(|p| p.site.bold() || p.site.italic()) {
        return Err(refused(
            "text_style_simulated_line",
            "This line already carries simulated bold or italic; undo it before choosing a real face or colour.",
        ));
    }
    // Additive, as the reference's: a request names what to add, never what to remove.
    let want = (bold || old.bold, italic || old.italic);
    let (mut swap, mut sim_bold, mut notes) = (None, false, Vec::new());
    if want != (old.bold, old.italic) {
        let text = picked
            .iter()
            .map(|p| p.parts.text(p.run.lo, p.run.hi))
            .collect::<String>();
        match fallback::sibling(document, page, &old.font, &text, want.0, want.1) {
            Ok(face) => swap = Some(face),
            Err(error) if error.reason == "source_style_face_unavailable" => {
                if want.1 && !old.italic {
                    return Err(refused(
                        "text_style_slant_unsafe",
                        "This document embeds no italic face for this text, so the italic would have to be drawn by slanting it -- and slanting part of a run would move the words either side of it. Select the whole run, or use bold or a colour instead.",
                    ));
                }
                sim_bold = true;
                let family = fallback::family(&old.base_font);
                let family = if family.is_empty() {
                    "face"
                } else {
                    family.as_str()
                };
                if error.details.get("subset") == Some(&json!(true)) {
                    notes.push(format!("{family} does have this style in the document, but only as a subset without the letters in this run, so it is simulated instead."));
                    notes.push(
                        "The bold is drawn by outlining the letters as well as filling them."
                            .to_owned(),
                    );
                } else {
                    notes.push(format!("This document embeds no bold {family} face, so the bold is drawn by outlining the letters as well as filling them."));
                }
            }
            Err(error) => return Err(error),
        }
    }
    let cut = Cut {
        line,
        old: old.clone(),
        bbox,
        runs: picked.iter().map(|p| p.run.clone()).collect(),
        swap,
        sim_bold,
        want,
    };
    Ok(Some((cut, notes)))
}

/// Plan styling of a selection inside one line; `None` when the selection is the whole line.
fn partial_action(
    document: &Document,
    page: &Page,
    line: (usize, &TextLine, [f64; 4]),
    rects: &[[f64; 4]],
    (bold, italic, color): (bool, bool, Option<[f64; 3]>),
    control: Option<&ExecutionControl>,
) -> Result<Option<Action>, ErrorBody> {
    let picked = pick(document, page, line.1, rects, control)?;
    if picked.is_empty() {
        return Err(refused(
            "no_editable_text",
            "No editable text in that selection.",
        ));
    }
    Ok(
        plan_cut(document, page, line, &picked, (bold, italic), true)?.map(|(cut, notes)| {
            Action::Partial {
                cuts: vec![cut],
                color,
                request: (bold, italic),
                notes,
            }
        }),
    )
}

/// The most show operators one multi-line style may rewrite.
const MAX_STYLED_RUNS: usize = 96;

/// Plan a selection that overlaps several lines. Lines with no selected character drop out; the lines
/// left are returned as `(kept, None)` when at most one remains (for the single-line path), otherwise
/// every one of them is planned whole or in part, with the notes to show.
#[allow(clippy::type_complexity)]
fn styled_lines(
    document: &Document,
    page: &Page,
    lines: &[TextLine],
    mut hits: Vec<(usize, [f64; 4])>,
    rects: &[[f64; 4]],
    (bold, italic, _): (bool, bool, Option<[f64; 3]>),
    control: Option<&ExecutionControl>,
) -> Result<(Vec<(usize, [f64; 4])>, Option<(Vec<Cut>, Vec<String>)>), ErrorBody> {
    hits.sort_by_key(|h| h.0);
    // Neighbouring lines' boxes touch; boxes that mostly cover each other are overprinted runs.
    for (i, a) in hits.iter().enumerate() {
        if hits[i + 1..]
            .iter()
            .any(|b| intersection(a.1, b.1) > 0.5 * area(a.1).min(area(b.1)))
        {
            return Err(refused(
                "text_edit_ambiguous",
                "Overlapping source runs need an ownership adapter before editing.",
            ));
        }
    }
    let mut kept = Vec::new();
    for hit in hits {
        checkpoint(control)?;
        let old = lines.get(hit.0).ok_or_else(unsupported)?;
        if !pick(document, page, old, rects, control)?.is_empty() {
            kept.push(hit);
        }
    }
    if kept.len() < 2 {
        return Ok((kept, None));
    }
    let mut cuts = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    for (index, bbox) in kept {
        checkpoint(control)?;
        let old = &lines[index];
        if formula_run(lines, old) && !char_style::body_script(lines, old) {
            return Err(refused(
                "formula_not_editable",
                "That is part of a formula (math symbols, scripts or operators); the editor changes the text beside it, not the formula.",
            ));
        }
        if !old.decodable || old.text.len() > MAX_TEXT {
            return Err(unsupported());
        }
        let picked = pick(document, page, old, rects, control)?;
        if let Some((cut, found)) = plan_cut(
            document,
            page,
            (index, old, bbox),
            &picked,
            (bold, italic),
            false,
        )? {
            for note in found {
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
            cuts.push(cut);
        }
        if cuts.iter().map(|c| c.runs.len()).sum::<usize>() > MAX_STYLED_RUNS {
            return Err(limit());
        }
    }
    Ok((Vec::new(), Some((cuts, notes))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Dict, Stream};

    /// A one-page document whose content is these stream pieces, one stream each.
    pub(super) fn page_of(pieces: &[&[u8]]) -> (Document, Page) {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300.0, 300.0).unwrap();
        let streams = pieces
            .iter()
            .map(|p| {
                Object::Ref(doc.add(Object::Stream(Stream::from_raw(Dict::new(), p.to_vec()))))
            })
            .collect();
        doc.update_dict(page, |d| {
            d.set(b"Contents".to_vec(), Object::Array(streams))
        })
        .unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        (doc, page)
    }
    fn verdict(pieces: &[&[u8]]) -> Result<(), String> {
        let (doc, page) = page_of(pieces);
        preflight(&doc, &page, None).map_err(|e| e.reason.into_owned())
    }

    #[test]
    fn a_plain_rectangle_clip_without_text_is_graphics_state() {
        assert_eq!(
            verdict(&[b"q 20 20 40 40 re W n Q BT /F1 9 Tf 1 0 0 1 5 5 Tm (a) Tj ET"]),
            Ok(())
        );
        // Pieces may be cut between any two tokens (PDF 7.8.2).
        assert_eq!(
            verdict(&[b"q 20 20 40 40 re", b" W n Q BT /F1 9 Tf (a) Tj ET"]),
            Ok(())
        );
    }

    /// Whether text starting at (5, 5) may be rewritten.
    fn target(body: &str) -> Result<(), String> {
        let (doc, page) = page_of(&[body.as_bytes()]);
        rewritable(&doc, &page, [4., 4., 20., 14.], 9., None).map_err(|e| e.reason.into_owned())
    }

    #[test]
    fn every_other_clip_is_refused_by_its_shape() {
        let text = "BT /F1 9 Tf 1 0 0 1 5 5 Tm (a) Tj ET";
        for (body, reason) in [
            (format!("q 0 0 m 10 10 l 0 10 l W n {text} Q"), "text_edit_clip_polygon"),
            (format!("q 0 0 m 12 0 l 12 9 l 0 9 l 3 3 l h W n {text} Q"), "text_edit_clip_polygon"),
            (format!("q 0 0 9 9 re 20 20 9 9 re W n {text} Q"), "text_edit_clip_compound"),
            (format!("q 0 0 m 9 0 l 9 9 l 0 9 l h 20 20 m 29 20 l 29 29 l 20 29 l h W n {text} Q"), "text_edit_clip_compound"),
            (format!("q 0 0 m 9 0 9 9 0 9 c h W n {text} Q"), "text_edit_clip_curved"),
            (format!("q 0 0 9 9 re W {text} Q"), "text_edit_clip_polygon"),
            (format!("q 0 1 -1 0 0 0 cm 0 0 300 300 re W n 0 -1 1 0 0 0 cm {text} Q"), "text_edit_clip_turned"),
        ] {
            assert_eq!(target(&body), Err(reason.to_owned()), "{body}");
        }
        // The same shapes cover no text here, and a rectangle over text is checked per edit.
        for body in [
            "q 0 0 m 10 10 l 0 10 l W n Q BT /F1 9 Tf (a) Tj ET",
            "20 20 40 40 re W n BT /F1 9 Tf (a) Tj ET",
            "q 0 0 300 300 re W n q BT /F1 9 Tf (a) Tj ET Q Q",
        ] {
            assert_eq!(verdict(&[body.as_bytes()]), Ok(()), "{body}");
        }
    }

    #[test]
    fn turned_text_is_refused_by_how_it_is_turned_and_a_hair_of_tilt_is_upright() {
        let at = |tm: &str| target(&format!("BT /F1 9 Tf {tm} Tm (a) Tj ET"));
        assert_eq!(at("1 0.004 -0.004 1 5 5"), Ok(()));
        assert_eq!(at("1 0.2 -0.2 1 5 5"), Err("text_edit_text_slanted".to_owned()));
        assert_eq!(at("0 1 -1 0 5 5"), Err("text_edit_text_turned".to_owned()));
        assert_eq!(at("-1 0 0 1 5 5"), Err("text_edit_text_turned".to_owned()));
        // A turned piece that starts beside the line, not in it, is named as beside.
        assert_eq!(at("0 1 -1 0 -20 5"), Err("text_edit_turned_beside".to_owned()));
        // On a page shown turned, all text is drawn turned in the file.
        let (mut doc, page) = page_of(&[b"BT /F1 9 Tf 0 1 -1 0 5 5 Tm (a) Tj ET"]);
        doc.update_dict(page.obj, |d| d.set(b"Rotate".to_vec(), Object::Int(90))).unwrap();
        let page = pdfcraft_model::pages(&doc).remove(0);
        assert_eq!(
            rewritable(&doc, &page, [4., 4., 20., 14.], 9., None).unwrap_err().reason,
            "text_edit_page_turned"
        );
    }

    #[test]
    fn a_rectangle_drawn_as_straight_edges_is_a_plain_clip() {
        let text = "BT /F1 9 Tf 1 0 0 1 5 5 Tm (a) Tj ET";
        // Excel and R draw a plot area as `m l l l h`; a closing `l`, a turned start corner and `re h` are the same rectangle.
        for clip in [
            "0 0 m 20 0 l 20 20 l 0 20 l h",
            "20 20 m 20 0 l 0 0 l 0 20 l h",
            "0 0 m 20 0 l 20 20 l 0 20 l 0 0 l",
            "0 0 20 20 re h",
        ] {
            assert_eq!(target(&format!("q {clip} W n {text} Q")), Ok(()), "{clip}");
            let parsed = pdfcraft_content::parse(format!("q 2 0 0 1 10 0 cm {clip} W n {text} Q").as_bytes());
            assert_eq!(text_clips(&parsed.ops).unwrap().rectangles, vec![[10., 0., 50., 20.]], "{clip}");
        }
        // Growing past it is still caught by the clip guard.
        assert_eq!(
            clip_guard(&[[0., 0., 20., 20.]], [4., 4., 20., 14.], [4., 4., 30., 14.]).unwrap_err().reason,
            "text_edit_clip_text"
        );
    }

    #[test]
    fn convex_and_rounded_clips_bound_replacement_to_the_proven_interior() {
        for (path, inside, outside) in [
            ("0 0 m 100 0 l 90 60 l 10 60 l h", [20., 10., 50., 20.], [20., 10., 100., 20.]),
            ("10 0 m 90 0 l 100 0 100 10 100 10 c 100 50 l 100 60 90 60 90 60 c 10 60 l 0 60 0 50 0 50 c 0 10 l 0 0 10 0 10 0 c h", [20., 10., 50., 20.], [20., 10., 105., 20.]),
        ] {
            let data = format!("q {path} W n BT /F1 9 Tf 1 0 0 1 20 15 Tm (word) Tj ET Q");
            let clips = text_clips(&pdfcraft_content::parse(data.as_bytes()).ops).unwrap();
            assert_eq!(clips.polygons.len(), 1);
            assert!(clips.guard(inside, inside).is_ok());
            assert_eq!(clips.guard(inside, outside).unwrap_err().reason, "text_edit_clip_text");
        }
        let parsed = pdfcraft_content::parse(b"q 0 1 -1 0 100 0 cm 0 0 80 50 re W n 0 -1 1 0 0 0 cm BT /F1 9 Tf (a) Tj ET Q");
        let clips = text_clips(&parsed.ops).unwrap();
        assert_eq!(clips.polygons.len(), 1);
        assert!(clips.guard([60., 10., 70., 20.], [60., 10., 80., 30.]).is_ok());
        assert_eq!(clips.guard([60., 10., 70., 20.], [40., 10., 80., 30.]).unwrap_err().reason, "text_edit_clip_text");
    }

    #[test]
    fn clip_rectangles_follow_the_matrix_and_bound_the_new_text() {
        let parsed = pdfcraft_content::parse(
            b"q 2 0 0 2 10 20 cm 5 5 50 10 re W n 0 0 20 100 re W n BT (a) Tj ET Q BT (b) Tj ET",
        );
        let clips = text_clips(&parsed.ops).unwrap();
        assert_eq!(clips.rectangles, vec![[20., 30., 50., 50.]]);
        let line = [21., 32., 40., 44.];
        assert!(clips.guard(line, [21., 32., 50., 44.]).is_ok());
        assert_eq!(
            clips.guard(line, [21., 32., 60., 44.]).unwrap_err().reason,
            "text_edit_clip_text"
        );
        let elsewhere = [200., 32., 240., 44.];
        assert!(clips.guard(elsewhere, [200., 32., 300., 44.]).is_ok());
    }

    #[test]
    fn layers_and_replacement_text_protect_only_their_own_text() {
        let text = "BT /F1 9 Tf 1 0 0 1 5 5 Tm (a) Tj ET";
        let refused = Err("text_edit_replacement_text".to_owned());
        for tag in [
            "/Span <</ActualText (b)>> BDC",
            "/OC /L1 BDC",
            "/OC BMC",
            "/OC BMC /P <</MCID 0>> BDC",
        ] {
            assert_eq!(target(&format!("{tag} {text} EMC")), refused, "{tag}");
            // The same tag closed before the text leaves it alone.
            assert_eq!(target(&format!("{tag} EMC EMC {text}")), Ok(()), "{tag}");
        }
        // Word marks tabs and soft hyphens this way; they stand for no letters.
        for tag in ["/P <</MCID 0>> BDC", "/Span <</ActualText <FEFF00AD>>> BDC"] {
            assert_eq!(target(&format!("{tag} {text} EMC")), Ok(()), "{tag}");
        }
        for body in ["/X1 Do", "/G1 gs"] {
            assert_eq!(
                verdict(&[body.as_bytes()]),
                Err("text_edit_source_unsupported".to_owned()),
                "{body}"
            );
        }
    }

    #[test]
    fn nesting_beyond_the_limit_and_unbalanced_state_refuse() {
        let deep = "q ".repeat(65);
        assert_eq!(
            verdict(&[deep.as_bytes()]),
            Err("text_edit_limit".to_owned())
        );
        assert_eq!(
            verdict(&[b"Q"]),
            Err("text_edit_source_unsupported".to_owned())
        );
        assert_eq!(
            verdict(&[b"q q Q"]),
            Err("text_edit_source_unsupported".to_owned())
        );
    }
}

#[cfg(test)]
mod marker_tests {
    use super::*;
    use pdfcraft_cos::{Dict, Stream};

    fn separate_marker(base: &str, marker: &[u8], body_x: f64, body_y: f64) -> (Document, Page) {
        separate_marker_at(base, marker, body_x, body_y, "12 Tf 1 0 0 1 10 100 Tm")
    }

    /// `mark` is the marker's size and matrix operators.
    fn separate_marker_at(base: &str, marker: &[u8], body_x: f64, body_y: f64, mark: &str) -> (Document, Page) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., 300.).unwrap();
        let mut font = Dict::new();
        font.set(b"Type".to_vec(), Object::name("Font"));
        font.set(b"Subtype".to_vec(), Object::name("Type1"));
        font.set(b"BaseFont".to_vec(), Object::name(base));
        let mut encoding = Dict::new();
        encoding.set(b"BaseEncoding".to_vec(), Object::name("WinAnsiEncoding"));
        encoding.set(b"Differences".to_vec(), Object::Array(vec![Object::Int(183), Object::name("bullet")]));
        font.set(b"Encoding".to_vec(), Object::Dict(encoding));
        font.set(b"FirstChar".to_vec(), Object::Int(0));
        font.set(b"LastChar".to_vec(), Object::Int(255));
        font.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
        let mut body = font.clone();
        body.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
        let mut fonts = Dict::new();
        fonts.set(b"Mark".to_vec(), Object::Dict(font));
        fonts.set(b"Body".to_vec(), Object::Dict(body));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        let mut content = format!("BT /Mark {mark} (").into_bytes();
        content.extend_from_slice(marker);
        content.extend_from_slice(format!(") Tj ET BT /Body 12 Tf 1 0 0 1 {body_x} {body_y} Tm (Body text) Tj ET").as_bytes());
        let stream = document.add(Object::Stream(Stream::from_raw(Dict::new(), content)));
        document.update_dict(page, |d| {
            d.set(b"Resources".to_vec(), Object::Dict(resources));
            d.set(b"Contents".to_vec(), Object::Ref(stream));
        }).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        (document, page)
    }

    #[test]
    fn independently_owned_alternate_face_markers_are_recognized() {
        for (base, marker) in [
            ("Times-Roman", b"1.".as_slice()),
            ("Symbol", b"\\267".as_slice()),
            ("ABCDEF+CMSY10", b"\\267".as_slice()),
        ] {
            let (document, page) = separate_marker(base, marker, 40., 100.);
            let lines = source_lines(&document, 0).unwrap();
            assert_eq!(lines.len(), 2);
            assert_ne!(lines[0].font, lines[1].font);
            for index in 0..2 {
                let found = marker_at(&document, &page, &lines, index, None).unwrap().unwrap();
                assert_eq!(found.0, 0);
                assert_eq!(found.1, lines[0].text.len());
            }
            if base.ends_with("CMSY10") {
                assert!(formula_run(&lines, &lines[0]));
            }
        }
    }

    /// "Hello " and "brave new world" are two show operators of one source line (6 pt per character).
    fn two_runs() -> (Document, PageText) {
        use pdfcraft_render::text::TextGlyph;
        let (mut document, page) = separate_marker("Helvetica", b"x", 40., 100.);
        let content = b"BT /Body 12 Tf 1 0 0 1 10 100 Tm (Hello ) Tj (brave new world) Tj ET";
        let stream = document.add(Object::Stream(Stream::from_raw(Dict::new(), content.to_vec())));
        document.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Ref(stream))).unwrap();
        // Verification compares reopened bytes, so start from reopened bytes too.
        let bytes = pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let document = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        let lines = source_lines(&document, 0).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "Hello brave new world");
        let [x0, y0, x1, y1] =
            crate::overlay::displayed_box(&page, &document, lines[0].rect).unwrap().map(|v| v as f32);
        let glyph = TextGlyph {
            text: lines[0].text.clone(),
            rect: [x0, y0, x1, y1],
            quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
            direction: [1., 0.],
        };
        (document, PageText { line_of: vec![0], space_before: vec![false], glyphs: vec![glyph] })
    }

    fn style(document: &Document, rendered: &PageText, x: [f64; 2]) -> Result<TextMutation, ErrorBody> {
        let command = json!({"kind":"text.style","page":0,"rects":[[x[0], 185., x[1], 210.]],"color":[1.,0.,0.]});
        TextMutation::parse(document, command.as_object().unwrap(), rendered, None)
    }

    #[test]
    fn selection_inside_one_of_several_show_operators_is_styled_there() {
        use crate::transaction::Mutation;
        let (before, rendered) = two_runs();
        let mutation = style(&before, &rendered, [83., 99.]).unwrap();
        let Action::Partial { cuts, .. } = &mutation.action else { panic!("not a partial style") };
        let run = &cuts[0].runs[0];
        assert_eq!((cuts.len(), cuts[0].runs.len(), run.lo, run.hi, run.op.is_some(), run.off), (1, 1, 6, 9, true, 6));
        let mut candidate = before.clone();
        mutation.apply(&mut candidate, None).unwrap().unwrap();
        let bytes = pdfcraft_cos::write_incremental(&candidate, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        mutation.check(&before, &after).unwrap();
        let lines = source_lines(&after, 0).unwrap();
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<String>().replace(' ', ""), "Hellobravenewworld");
        assert!(lines.iter().any(|l| l.text.trim() == "new" && l.color == [1., 0., 0.]));
        assert!(lines.iter().filter(|l| l.color == [1., 0., 0.]).all(|l| l.text.trim() == "new"));
    }

    #[test]
    fn a_change_outside_the_edited_line_is_refused_with_its_place() {
        let (before, _) = lined("BT /Body 12 Tf 20 100 Td (kept) Tj ET", 300., false);
        let (after, _) = lined("BT /Body 12 Tf 20 100 Td (kept) Tj ET 0 0 0 rg 20 200 50 20 re f", 300., false);
        let error = pixel_guard(&before, &after, 0, [15., 85., 80., 105.]).unwrap_err();
        assert_eq!(error.reason, "text_edit_pixels");
        assert!(error.details["changed_pixels"].as_u64().unwrap() > 0);
        assert!(error.details["changed_box"][1].as_f64().unwrap() < 120.);
    }

    #[test]
    fn a_line_emptied_to_blanks_goes_and_the_cell_beside_it_stays() {
        let (before, layer) = lined("BT /Body 12 Tf 20 100 Td (gone) Tj ET BT /Body 12 Tf 150 100 Td (kept) Tj ET", 300., false);
        let command = json!({"kind": "text.replace", "page": 0, "x": 30., "y": 196., "expect_old": "gone", "new_text": " "});
        let edit = TextMutation::parse(&before, command.as_object().unwrap(), &layer, None).unwrap();
        let after = written(&before, &edit);
        assert_eq!(source_lines(&after, 0).unwrap().iter().map(|l| l.text.as_str()).collect::<Vec<_>>(), ["kept"]);
    }

    #[test]
    fn a_page_up_to_eight_megapixels_is_proofed_and_a_larger_one_refused_by_size() {
        let blank = |side: f64| {
            let mut d = Document::new_empty();
            let page = pdfcraft_organize::insert_blank_page(&mut d, 0, side, side).unwrap();
            let stream = d.add(Object::Stream(Stream::from_raw(Dict::new(), b"0 0 40 40 re f".to_vec())));
            d.update_dict(page, |p| {
                p.set(b"Contents".to_vec(), Object::Ref(stream));
                p.set(b"Resources".to_vec(), Object::Dict(Dict::new()));
            })
            .unwrap();
            // The renderer reads the document's bytes, so start from reopened bytes.
            let bytes = pdfcraft_cos::write_incremental(&d, &pdfcraft_cos::SaveOptions::default()).unwrap();
            Document::open(std::sync::Arc::new(bytes)).unwrap()
        };
        let (w, h, _) = rgba(&blank(2600.), 0).unwrap();
        assert_eq!((w, h), (2600, 2600));
        assert_eq!(rgba(&blank(3000.), 0).unwrap_err().reason, "text_edit_page_size");
    }

    /// A 300 x `height` page of Helvetica (`/Body`, and `/BodyB` Helvetica-Bold when asked), 6 pt per
    /// character at 12 pt, with this content; one synthetic glyph per source line.
    fn lined(content: &str, height: f64, bold_face: bool) -> (Document, PageText) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., height).unwrap();
        let face = |base: &str| {
            let mut font = Dict::new();
            font.set(b"Type".to_vec(), Object::name("Font"));
            font.set(b"Subtype".to_vec(), Object::name("Type1"));
            font.set(b"BaseFont".to_vec(), Object::name(base));
            font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
            font.set(b"FirstChar".to_vec(), Object::Int(0));
            font.set(b"LastChar".to_vec(), Object::Int(255));
            font.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
            Object::Dict(font)
        };
        let mut fonts = Dict::new();
        fonts.set(b"Body".to_vec(), face("Helvetica"));
        if bold_face {
            fonts.set(b"BodyB".to_vec(), face("Helvetica-Bold"));
        }
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        let stream = document.add(Object::Stream(Stream::from_raw(Dict::new(), content.as_bytes().to_vec())));
        document.update_dict(page, |d| {
            d.set(b"Resources".to_vec(), Object::Dict(resources));
            d.set(b"Contents".to_vec(), Object::Ref(stream));
        }).unwrap();
        // Verification compares reopened bytes, so start from reopened bytes too.
        let bytes = pdfcraft_cos::write_incremental(&document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let document = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        let rendered = synthetic_text(&document, &page);
        (document, rendered)
    }

    fn style_rects(
        document: &Document,
        rendered: &PageText,
        rects: &[[f64; 4]],
        more: Value,
    ) -> Result<TextMutation, ErrorBody> {
        let mut command = json!({"kind": "text.style", "page": 0, "rects": rects});
        command.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        TextMutation::parse(document, command.as_object().unwrap(), rendered, None)
    }

    /// Apply, write, reopen and check; the reopened document.
    fn written(before: &Document, mutation: &TextMutation) -> Document {
        use crate::transaction::Mutation;
        let mut candidate = before.clone();
        mutation.apply(&mut candidate, None).unwrap().unwrap();
        let bytes = pdfcraft_cos::write_incremental(&candidate, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let after = Document::open(std::sync::Arc::new(bytes)).unwrap();
        mutation.check(before, &after).unwrap();
        after
    }

    /// Every show operator of the page as (text, fill colour, font resource), read from the content
    /// operators alone: no source-line reader is involved.
    fn shows(document: &Document) -> Vec<(String, Vec<f64>, String)> {
        let page = pdfcraft_model::pages(document).remove(0);
        let (mut fill, mut font, mut out) = (vec![0.], String::new(), vec![]);
        for op in pieces(document, &page, None).unwrap().parse().ops {
            match op.op.as_slice() {
                b"g" => fill = vec![op.num(0).unwrap()],
                b"rg" => fill = (0..3).map(|i| op.num(i).unwrap()).collect(),
                b"Tf" => font = String::from_utf8_lossy(op.name(0).unwrap()).into_owned(),
                b"Tj" | b"TJ" => {
                    let strings: Vec<&Object> = match op.operands.as_slice() {
                        [Object::Array(a)] => a.iter().collect(),
                        other => other.iter().collect(),
                    };
                    let text: String = strings
                        .into_iter()
                        .filter_map(|o| if let Object::String(s) = o { Some(String::from_utf8_lossy(&s.bytes).into_owned()) } else { None })
                        .collect();
                    out.push((text, fill.clone(), font.clone()));
                }
                _ => {}
            }
        }
        out
    }

    const RED: [f64; 3] = [1., 0., 0.];
    const THREE_LINES: &str = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line of text) Tj 1 0 0 1 10 180 Tm (Second line here) Tj 1 0 0 1 10 160 Tm (Third untouched) Tj ET";
    /// From "line of text" on line one to "Second lin" on line two (centres at x = 13 + 6 i).
    const TWO_LINE_SELECTION: [[f64; 4]; 2] = [[47., 90., 200., 105.], [0., 110., 70., 125.]];

    #[test]
    fn selection_across_two_lines_is_styled_on_both() {
        let (before, rendered) = lined(THREE_LINES, 300., false);
        let mutation = style_rects(&before, &rendered, &TWO_LINE_SELECTION, json!({"color": RED})).unwrap();
        let Action::Partial { cuts, .. } = &mutation.action else { panic!("not a partial style") };
        assert_eq!(cuts.iter().map(|c| c.line).collect::<Vec<_>>(), [0, 1]);
        let after = written(&before, &mutation);
        // Operator-level readback: text, colour and order of every show; line three is the same bytes.
        let red = RED.to_vec();
        assert_eq!(
            shows(&after).into_iter().map(|(t, c, _)| (t, c)).collect::<Vec<_>>(),
            [
                ("First ".to_owned(), vec![0.]),
                ("line of text".to_owned(), red.clone()),
                ("Second lin".to_owned(), red),
                ("e here".to_owned(), vec![0.]),
                ("Third untouched".to_owned(), vec![0.]),
            ]
        );
        let (old, new) = (source_lines(&before, 0).unwrap(), source_lines(&after, 0).unwrap());
        assert!(unchanged_line(&old[2], new.last().unwrap()));
        assert_eq!(new.iter().map(|l| l.text.as_str()).collect::<String>(), "First line of textSecond line hereThird untouched");
        assert!(new.iter().filter(|l| l.color == RED).all(|l| ["line of text", "Second lin"].contains(&l.text.as_str())));
        // The third line's operator survives byte for byte.
        let page = pdfcraft_model::pages(&after).remove(0);
        let raw = pieces(&after, &page, None).unwrap().parse();
        assert!(raw.ops.iter().any(|o| o.is("Tj") && matches!(&o.operands[..], [Object::String(s)] if s.bytes == b"Third untouched")));
    }

    #[test]
    fn one_full_line_of_a_longer_paragraph_is_styled_alone() {
        // Lines 14 pt apart in one face: one block of three lines.
        let content = "BT /Body 12 Tf 14 TL 10 200 Td (First line of text) Tj T* (Second line here) Tj T* (Third untouched) Tj ET";
        for (bold_face, more) in [(false, json!({"color": RED})), (true, json!({"color": RED})), (true, json!({"bold": true}))] {
            let (before, rendered) = lined(content, 300., bold_face);
            assert!(pdfcraft_edit::text::text_blocks(&before, 0).unwrap().iter().any(|b| b.lines.len() == 3));
            let mutation = style_rects(&before, &rendered, &[[0., 90., 200., 104.]], more.clone()).unwrap();
            let (was, now) = (shows(&before), shows(&written(&before, &mutation)));
            assert_eq!(now.iter().map(|s| &s.0).collect::<Vec<_>>(), was.iter().map(|s| &s.0).collect::<Vec<_>>(), "{more}");
            assert_ne!(now[0], was[0], "{more}");
            assert_eq!(now[1..], was[1..], "{more}");
        }
    }

    #[test]
    fn whole_lines_in_the_middle_of_a_selection_are_styled_whole() {
        let (before, rendered) = lined(THREE_LINES, 300., false);
        // From the end of line one through all of line two into the start of line three.
        let rects = [[100., 90., 200., 105.], [0., 110., 200., 125.], [0., 130., 30., 145.]];
        let mutation = style_rects(&before, &rendered, &rects, json!({"color": RED})).unwrap();
        let after = written(&before, &mutation);
        let colours = shows(&after)
            .into_iter()
            .map(|(t, c, _)| (t, c == RED.to_vec()))
            .collect::<Vec<_>>();
        assert_eq!(
            colours,
            [
                ("First line of t".to_owned(), false),
                ("ext".to_owned(), true),
                ("Second line here".to_owned(), true),
                ("Thi".to_owned(), true),
                ("rd untouched".to_owned(), false),
            ]
        );
    }

    #[test]
    fn selection_across_show_operators_of_one_line_is_styled_in_each() {
        let (before, rendered) = two_runs();
        // From the space ending "Hello " into "brave".
        let mutation = style(&before, &rendered, [40., 60.]).unwrap();
        let Action::Partial { cuts, .. } = &mutation.action else { panic!("not a partial style") };
        assert_eq!(cuts.len(), 1);
        assert_eq!(cuts[0].runs.iter().map(|r| (r.lo, r.hi)).collect::<Vec<_>>(), [(5, 6), (0, 2)]);
        let after = written(&before, &mutation);
        assert_eq!(
            shows(&after).into_iter().map(|(t, c, _)| (t, c == RED.to_vec())).collect::<Vec<_>>(),
            [
                ("Hello".to_owned(), false),
                (" ".to_owned(), true),
                ("br".to_owned(), true),
                ("ave new world".to_owned(), false),
            ]
        );
        let lines = source_lines(&after, 0).unwrap();
        assert_eq!(lines.iter().map(|l| l.text.as_str()).collect::<String>().replace(' ', ""), "Hellobravenewworld");
    }

    /// Pieces of one visual line at different sizes (a word set smaller after a size change) are lines of
    /// their own to the reader; a whole-line colour reaches every one of them, a short smaller one included.
    const MIXED_SIZES: &str = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (Hello) Tj /Body 8 Tf (big) Tj /Body 12 Tf (world) Tj ET";

    #[test]
    fn a_whole_line_after_a_partial_size_change_is_styled_in_every_run() {
        let (before, rendered) = lined(MIXED_SIZES, 300., false);
        assert_eq!(source_lines(&before, 0).unwrap().len(), 3);
        let mutation = style_rects(&before, &rendered, &[[0., 90., 200., 110.]], json!({"color": RED})).unwrap();
        let after = written(&before, &mutation);
        assert!(shows(&after).iter().all(|(_, c, _)| *c == RED.to_vec()), "{:?}", shows(&after));
        // The sizes were not touched by a colour.
        assert_eq!(source_lines(&after, 0).unwrap().iter().map(|l| l.size as u32).collect::<Vec<_>>(), [12, 8, 12]);
    }

    #[test]
    fn a_space_drawn_in_another_face_inside_a_line_takes_the_style_in_its_own_face() {
        let content = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (Hello) Tj /BodyB 12 Tf ( ) Tj /Body 12 Tf (world) Tj ET";
        let (before, rendered) = lined(content, 300., true);
        let mutation = style_rects(&before, &rendered, &[[0., 90., 200., 110.]], json!({"color": RED})).unwrap();
        let after = written(&before, &mutation);
        let drawn = shows(&after);
        assert!(drawn.iter().all(|(_, c, _)| *c == RED.to_vec()), "{drawn:?}");
        // The space keeps the face it was drawn in.
        assert_eq!(drawn.iter().find(|(t, _, _)| t == " ").map(|(_, _, f)| f.as_str()), Some("BodyB"));
    }

    #[test]
    fn a_bold_face_of_the_family_draws_the_selection_on_every_line() {
        let (before, rendered) = lined(THREE_LINES, 300., true);
        let mutation = style_rects(&before, &rendered, &TWO_LINE_SELECTION, json!({"bold": true})).unwrap();
        let Action::Partial { cuts, .. } = &mutation.action else { panic!("not a partial style") };
        assert!(cuts.iter().all(|c| c.swap.as_deref() == Some("BodyB")));
        let after = written(&before, &mutation);
        assert_eq!(
            shows(&after).into_iter().map(|(t, _, f)| (t, f)).collect::<Vec<_>>(),
            [
                ("First ".to_owned(), "Body".to_owned()),
                ("line of text".to_owned(), "BodyB".to_owned()),
                ("Second lin".to_owned(), "BodyB".to_owned()),
                ("e here".to_owned(), "Body".to_owned()),
                ("Third untouched".to_owned(), "Body".to_owned()),
            ]
        );
        let new = source_lines(&after, 0).unwrap();
        assert!(new.iter().filter(|l| l.bold).all(|l| ["line of text", "Second lin"].contains(&l.text.as_str())));
        assert_eq!(new.iter().filter(|l| l.bold).count(), 2);
    }

    #[test]
    fn without_a_bold_face_each_run_is_outlined_and_noted_once() {
        let (before, rendered) = lined(THREE_LINES, 300., false);
        let mutation = style_rects(&before, &rendered, &TWO_LINE_SELECTION, json!({"bold": true})).unwrap();
        let Action::Partial { notes, cuts, .. } = &mutation.action else { panic!("not a partial style") };
        assert!(cuts.iter().all(|c| c.sim_bold));
        assert_eq!(notes.len(), 1);
        written(&before, &mutation);
    }

    #[test]
    fn a_selection_leaving_one_line_with_characters_is_the_single_line_case() {
        let (before, rendered) = lined(THREE_LINES, 300., false);
        // The second rectangle reaches line two's box but no character centre.
        let rects = [[47., 90., 200., 105.], [0., 112., 4., 113.]];
        let mutation = style_rects(&before, &rendered, &rects, json!({"color": RED})).unwrap();
        let Action::Partial { cuts, .. } = &mutation.action else { panic!("not a partial style") };
        assert_eq!(cuts.iter().map(|c| c.line).collect::<Vec<_>>(), [0]);
    }

    fn refusal(content: &str, height: f64, bold_face: bool, rects: &[[f64; 4]], more: Value) -> String {
        let (document, rendered) = lined(content, height, bold_face);
        match style_rects(&document, &rendered, rects, more) {
            Ok(_) => panic!("accepted: {}", &content[..content.len().min(120)]),
            Err(error) => error.reason.into_owned(),
        }
    }

    #[test]
    fn what_cannot_be_styled_safely_refuses_by_name() {
        // A selected line that already carries simulated bold.
        let outlined = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line of text) Tj 2 Tr 1 0 0 1 10 180 Tm (Second line here) Tj ET";
        assert_eq!(refusal(outlined, 300., false, &TWO_LINE_SELECTION, json!({"color": RED})), "text_style_simulated_line");
        // Italic without an italic face would slant part of a run.
        assert_eq!(refusal(THREE_LINES, 300., false, &TWO_LINE_SELECTION, json!({"italic": true})), "text_style_slant_unsafe");
        // Boxes that mostly cover each other are overprinted runs.
        let over = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line of text) Tj 1 0 0 1 10 199 Tm (Second line here) Tj ET";
        assert_eq!(refusal(over, 300., false, &[[0., 90., 200., 110.]], json!({"color": RED})), "text_edit_ambiguous");
        // Too many operators for one edit.
        let many = (0..100).fold(String::from("BT /Body 8 Tf "), |mut s, i| {
            s.push_str(&format!("1 0 0 1 10 {} Tm (line {i}) Tj ", 1190 - 11 * i));
            s
        }) + "ET";
        assert_eq!(refusal(&many, 1200., false, &[[0., 0., 300., 1200.]], json!({"color": RED})), "text_edit_limit");
        // Nothing selected.
        assert_eq!(refusal(THREE_LINES, 300., false, &[[250., 0., 260., 300.]], json!({"color": RED})), "no_editable_text");
    }

    #[test]
    fn a_selected_letter_run_in_another_face_than_its_line_refuses_naming_the_run() {
        let (document, _) = two_runs();
        let page = pdfcraft_model::pages(&document).remove(0);
        let mut old = source_lines(&document, 0).unwrap().remove(0);
        old.font = "Other".to_owned();
        let error = pick(&document, &page, &old, &[[40., 185., 60., 210.]], None).err().unwrap();
        assert_eq!(error.reason, "text_style_run_face");
        assert_eq!(error.details.get("font"), Some(&json!("Body")));
    }

    #[test]
    fn a_cancelled_read_is_not_an_unsupported_selection() {
        let (document, rendered) = two_runs();
        let page = pdfcraft_model::pages(&document).remove(0);
        let old = source_lines(&document, 0).unwrap().remove(0);
        let _ = rendered;
        let control = ExecutionControl::default();
        control.cancel();
        let error = pick(&document, &page, &old, &[[40., 185., 60., 210.]], Some(&control)).err().unwrap();
        assert_eq!(error.code, dfv_pdf_protocol::errors::CANCELLED);
    }

    #[test]
    fn alternate_face_without_an_adjacent_owned_item_is_not_a_marker() {
        for (marker, x, y) in [
            (b"x".as_slice(), 40., 100.),
            (b"1.".as_slice(), 200., 100.),
            (b"1.".as_slice(), 40., 80.),
        ] {
            let (document, page) = separate_marker("Times-Roman", marker, x, y);
            let lines = source_lines(&document, 0).unwrap();
            for index in 0..lines.len() {
                assert!(marker_at(&document, &page, &lines, index, None).unwrap().is_none());
            }
        }
    }

    /// Lines drawn at half scale (text size 20, seen at 10), as browsers print pages.
    fn scaled_lines(lines: &[(i32, i32, &str)]) -> (Document, Page) {
        let body: String = lines
            .iter()
            .map(|(x, y, show)| format!("BT /F1 20 Tf 0.5 0 0 0.5 {x} {y} Tm {show} ET "))
            .collect();
        let (mut document, page) = super::tests::page_of(&[body.as_bytes()]);
        let font = document.add(Object::Dict(Dict::from_iter([
            (b"Type".to_vec(), Object::name("Font")),
            (b"Subtype".to_vec(), Object::name("Type1")),
            (b"BaseFont".to_vec(), Object::name("Helvetica")),
            (b"Encoding".to_vec(), Object::name("WinAnsiEncoding")),
            (b"FirstChar".to_vec(), Object::Int(0)),
            (b"LastChar".to_vec(), Object::Int(255)),
            (b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256])),
        ])));
        document
            .update_dict(page.obj, |d| {
                let fonts = Dict::from_iter([(b"F1".to_vec(), Object::Ref(font))]);
                d.set(
                    b"Resources".to_vec(),
                    Object::Dict(Dict::from_iter([(b"Font".to_vec(), Object::Dict(fonts))])),
                );
            })
            .unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        (document, page)
    }

    #[test]
    fn the_text_column_ignores_a_page_number_in_the_margin() {
        let body = "(several words of text) Tj";
        let end = |rows: &[(i32, i32, &str)]| {
            let (document, _) = scaled_lines(rows);
            let lines = source_lines(&document, 0).unwrap();
            (column_end(&lines, &lines[0], [0., 0., 300., 300.]), visible_end(&lines[0]))
        };
        // Alone on the page but for its number: as far from the right edge as from the left.
        let (column, _) = end(&[(20, 200, body), (290, 10, "(2/5) Tj")]);
        assert!((column - 280.).abs() < 0.01, "{column}");
        // Four lines within eight line heights decide, whatever else the page holds.
        let wide = "(a much wider line at the far end of this page) Tj";
        let rows = [(20, 200, body), (20, 180, body), (20, 160, body), (20, 140, body), (20, 10, wide)];
        let (column, own) = end(&rows);
        assert!((column - own).abs() < 0.01, "{column} {own}");
    }

    /// Slide-bullet rows at x = 20 (first row is `first`) plus `extra` rows, and the limit of the first.
    fn bullets(first: &str, extra: &[(i32, i32, &str)]) -> (Document, Page, f64, f64) {
        let mut rows = vec![
            (20, 200, first),
            (20, 180, "(a longer second bullet) Tj"),
            (20, 160, "(third one here) Tj"),
            (20, 140, "(and the final point of all) Tj"),
            (20, 120, "(fifth bullet) Tj"),
        ];
        rows.extend_from_slice(extra);
        let (document, page) = scaled_lines(&rows);
        let lines = source_lines(&document, 0).unwrap();
        let first = lines.iter().find(|l| l.rect[0] < 21. && l.baseline()[1] > 195.).unwrap();
        let longest = lines.iter().filter(|l| l.rect[0] < 21.).map(visible_end).fold(f64::MIN, f64::max);
        (document.clone(), page, line_limit(&lines, first, [0., 0., 300., 300.]), longest)
    }

    #[test]
    fn short_bullets_grow_into_the_empty_page_but_not_past_a_neighbour() {
        // Nothing to their right: the page's text edge (as far from the right as the text is from the left).
        let (_, _, limit, longest) = bullets("(xx words yy) Tj", &[]);
        assert!(longest < 200. && (limit - 280.).abs() < 0.01, "{limit} {longest}");
        // The same limit however long the first line is now: lengthened, lengthened again, shortened.
        for first in ["(xx wordsworth yy) Tj", "(xx wordsworthwordsworth yy) Tj", "(xx wo yy) Tj"] {
            assert!((bullets(first, &[]).2 - 280.).abs() < 0.01, "{first}");
        }
        // A second column or a table cell beside the rows: today's limit, the longest bullet.
        for side in [(200, 190, "(second column) Tj"), (150, 170, "(next cell) Tj")] {
            let (_, _, limit, longest) = bullets("(xx words yy) Tj", &[side]);
            assert!((limit - longest).abs() < 0.01, "{side:?} {limit} {longest}");
        }
        // Lines that end together (a justified paragraph) keep their column.
        let same = ["(same words of a line) Tj"; 4].iter().enumerate().map(|(i, t)| (20, 200 - 20 * i as i32, *t)).collect::<Vec<_>>();
        let (document, _) = scaled_lines(&same);
        let lines = source_lines(&document, 0).unwrap();
        assert!((column_end(&lines, &lines[0], [0., 0., 300., 300.]) - visible_end(&lines[0])).abs() < 0.01);
        // Lines that reach most of the way across are a paragraph, not a list.
        let wide = "(a line that fills nearly all of the page width here) Tj";
        let rows = [(20, 200, wide), (20, 180, "(shorter one) Tj"), (20, 160, "(and another) Tj"), (20, 140, "(final) Tj")];
        let (document, _) = scaled_lines(&rows);
        let lines = source_lines(&document, 0).unwrap();
        assert!((column_end(&lines, &lines[1], [0., 0., 300., 300.]) - visible_end(&lines[0])).abs() < 0.01);
    }

    #[test]
    fn a_ragged_paragraph_is_not_a_list_unless_marked_or_set_apart() {
        let end = |rows: &[(i32, i32, &str)]| {
            let (document, _) = scaled_lines(rows);
            let lines = source_lines(&document, 0).unwrap();
            let longest = lines.iter().map(visible_end).fold(f64::MIN, f64::max);
            (line_limit(&lines, &lines[0], [0., 0., 300., 300.]), longest)
        };
        let text = ["(xx words yy) Tj", "(a longer second line) Tj", "(third one here) Tj", "(and the final line of all) Tj"];
        let at = |pitch: i32, rows: &[&str]| rows.iter().enumerate().map(|(i, t)| (20, 200 - pitch * i as i32, t.to_string())).collect::<Vec<_>>();
        let run = |pitch: i32, rows: &[&str]| {
            let owned = at(pitch, rows);
            end(&owned.iter().map(|(x, y, t)| (*x, *y, t.as_str())).collect::<Vec<_>>())
        };
        // Ordinary leading, no markers: a paragraph, today's limit.
        let (limit, longest) = run(12, &text);
        assert!((limit - longest).abs() < 0.01, "{limit} {longest}");
        // Wide gaps, no markers: slide rows grow.
        assert!((run(20, &text).0 - 280.).abs() < 0.01);
        // Ordinary leading but every row marked: list items grow.
        let marked = ["(- xx words yy) Tj", "(- a longer second line) Tj", "(- third one here) Tj", "(- and the final line of all) Tj"];
        assert!((run(12, &marked).0 - 280.).abs() < 0.01);
        // A marker drawn apart just left of each row counts the same.
        let rows = (0..4).flat_map(|i| [(20, 200 - 12 * i, "(-) Tj"), (32, 200 - 12 * i, text[i as usize])]).collect::<Vec<_>>();
        let (document, _) = scaled_lines(&rows);
        let lines = source_lines(&document, 0).unwrap();
        let body = lines.iter().find(|l| l.text.contains("xx")).unwrap();
        assert!((line_limit(&lines, body, [0., 0., 300., 300.]) - 280.).abs() < 0.01);
        // Fewer than four lines never qualify as a short list; the existing page-edge rule still applies.
        let owned = at(20, &text[..3]);
        let (document, _) = scaled_lines(&owned.iter().map(|(x, y, t)| (*x, *y, t.as_str())).collect::<Vec<_>>());
        let lines = source_lines(&document, 0).unwrap();
        assert!(!short_list(&lines, &lines[0], [0., 0., 300., 300.]));
    }

    #[test]
    fn a_short_bullet_may_be_lengthened_to_the_text_edge_and_no_further() {
        let edit = |extra: &[(i32, i32, &str)], new: &str| {
            let (document, page, _, _) = bullets("(xx words yy) Tj", extra);
            let rendered = synthetic_text(&document, &page);
            let r = rendered.glyphs.iter().find(|g| g.rect[0] < 21. && g.text.contains("xx")).unwrap().rect;
            let command = json!({"kind":"text.replace", "page":0, "x":(r[0] + r[2]) / 2.,
                "y":(r[1] + r[3]) / 2., "expect_old":"words", "new_text":new});
            let edit = TextMutation::parse(&document, command.as_object().unwrap(), &rendered, None)?;
            let mut after = document.clone();
            edit.apply(&mut after, None)?;
            edit.check(&document, &after)
        };
        // Past the longest bullet but inside the text edge: the margin check passes (this unembedded test
        // font then cannot be rendered); past the edge or into a second column: refused.
        assert_eq!(edit(&[], &"w".repeat(30)).unwrap_err().reason, "render_failed");
        assert_eq!(edit(&[], &"w".repeat(60)).unwrap_err().reason, "text_edit_overrun");
        assert_eq!(edit(&[(200, 190, "(second column) Tj")], &"w".repeat(30)).unwrap_err().reason, "text_edit_overrun");
    }

    #[test]
    fn a_word_cut_across_shows_is_edited_in_the_show_that_holds_the_change() {
        let row = "(several words) Tj ( of text) Tj";
        let rows = [(20, 200, "(several wo) Tj (rds of text) Tj"), (20, 180, row), (20, 160, row), (20, 140, row)];
        let (document, page) = scaled_lines(&rows);
        let rendered = synthetic_text(&document, &page);
        let r = rendered.glyphs[0].rect;
        let command = json!({"kind":"text.replace", "page":0, "x":(r[0] + r[2]) / 2.,
            "y":(r[1] + r[3]) / 2., "expect_old":"words", "new_text":"word"});
        let edit = TextMutation::parse(&document, command.as_object().unwrap(), &rendered, None).unwrap();
        assert!(matches!(edit.action, Action::Word { .. }));
    }

    #[test]
    fn a_title_is_not_in_the_column_of_the_body_text_below_it() {
        let body = "(several words of text) Tj";
        let rows = [
            (20, 250, "/F1 30 Tf (a short title) Tj"),
            (20, 200, body),
            (20, 180, body),
            (20, 160, body),
            (20, 140, body),
            (80, 100, "/F1 30 Tf (middle) Tj"),
        ];
        let (document, _) = scaled_lines(&rows);
        let lines = source_lines(&document, 0).unwrap();
        let (title, text) = (column_end(&lines, &lines[0], [0., 0., 300., 300.]), column_end(&lines, &lines[1], [0., 0., 300., 300.]));
        // The title has the page's margin, the body lines the end of their own column.
        assert!((title - 270.).abs() < 0.01, "{title}");
        assert!((text - visible_end(&lines[1])).abs() < 0.01, "{text}");
        // A centred title is inside the margin where the body lines start together.
        let middle = column_end(&lines, &lines[5], [0., 0., 300., 300.]);
        assert!((middle - 270.).abs() < 0.01, "{middle}");
        // A line centred on the page keeps two ems at the right edge, not its own left distance.
        let rows = [(130, 100, "(centred) Tj")];
        let (document, _) = scaled_lines(&rows);
        let lines = source_lines(&document, 0).unwrap();
        let (c, own) = (column_end(&lines, &lines[0], [0., 0., 300., 300.]), visible_end(&lines[0]));
        assert!(own > 150. && own < 200. && (c - 280.).abs() < 0.01, "{c} {own}");
    }

    #[test]
    fn a_line_grows_over_what_already_lies_behind_it_and_nothing_new() {
        // 40 x 4 pixels; the line is over 0..20, the strip 24..36.
        let image = |paint: &dyn Fn(usize, usize) -> u8| {
            let bytes = (0..160).flat_map(|i| [paint(i % 40, i / 40); 3].into_iter().chain([255])).collect();
            (40u32, 4u32, bytes)
        };
        let goes = |paint: &dyn Fn(usize, usize) -> u8| goes_on(&image(paint), &image(paint), [0., 0., 20., 4.], [24., 0., 36., 4.]);
        assert!(goes(&|x, _| 200 + (x % 5) as u8 * 8), "a pattern");
        assert!(goes(&|_, y| if y == 3 { 0 } else { 255 }), "an underline below both");
        assert!(!goes(&|x, _| if x < 30 { 120 } else { 220 }), "the end of a title bar");
        assert!(!goes(&|x, _| if x == 30 { 0 } else { 255 }), "a box edge");
        assert!(!goes(&|x, y| if y == 3 && x > 22 { 190 } else { 255 }), "a rule that starts beside it");
        assert!(!goes(&|x, _| if x < 30 { 240 } else { 255 }), "the end of a pale box");
        // Only the region counts when two drawings are compared.
        let (plain, dot) = (image(&|_, _| 255), image(&|x, y| if x == 28 && y == 2 { 0 } else { 255 }));
        assert!(same_pixels(&plain, &dot, [0., 0., 28., 4.]) && !same_pixels(&plain, &dot, [24., 0., 36., 4.]));
        // Text beside the line is on the page but not behind it.
        let white = image(&|_, _| 255);
        assert!(!goes_on(&image(&|x, y| if x == 28 && y == 2 { 0 } else { 255 }), &white, [0., 0., 20., 4.], [24., 0., 36., 4.]));
    }

    #[test]
    fn a_word_cut_across_shows_cannot_grow_past_the_column() {
        let row = "(several words) Tj ( of text) Tj";
        let rows = [(20, 200, "(several wo) Tj (rds of text) Tj"), (20, 180, row), (20, 160, row), (20, 140, row)];
        let (document, page) = scaled_lines(&rows);
        let rendered = synthetic_text(&document, &page);
        let r = rendered.glyphs[0].rect;
        let edit = |new: &str| {
            let command = json!({"kind":"text.replace", "page":0, "x":(r[0] + r[2]) / 2.,
                "y":(r[1] + r[3]) / 2., "expect_old":"words", "new_text":new});
            let edit =
                TextMutation::parse(&document, command.as_object().unwrap(), &rendered, None)?;
            let mut after = document.clone();
            edit.apply(&mut after, None)?;
            edit.check(&document, &after)
        };
        assert_eq!(edit("wordsworth").unwrap_err().reason, "text_edit_overrun");
        // A shorter word passes the margin; this unembedded test font then cannot be rendered.
        assert_eq!(edit("word").unwrap_err().reason, "text_extraction_failed");
    }

    /// Source-matched synthetic glyphs isolate command parsing; D verifies native rendering.
    fn synthetic_text(document: &Document, page: &Page) -> PageText {
        use pdfcraft_render::text::TextGlyph;
        let glyphs: Vec<_> = source_lines(document, 0).unwrap().iter().map(|line| {
            let [x0, y0, x1, y1] = crate::overlay::displayed_box(page, document, line.rect)
                .unwrap().map(|v| v as f32);
            TextGlyph {
                text: line.text.clone(),
                rect: [x0, y0, x1, y1],
                quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
                direction: [1., 0.],
            }
        }).collect();
        PageText {
            line_of: (0..glyphs.len()).map(|i| i as u32).collect(),
            space_before: vec![false; glyphs.len()],
            glyphs,
        }
    }

    #[test]
    fn scaled_or_rotated_marker_refuses_removal_by_name() {
        for (mark, reason) in [("6 Tf 2 0 0 2 10 100 Tm", "marker_source_unsupported"), ("12 Tf 0 1 -1 0 10 100 Tm", "text_edit_text_turned")] {
            let (document, page) = separate_marker_at("Times-Roman", b"1.", 40., 100., mark);
            let rendered = synthetic_text(&document, &page);
            let r = rendered.glyphs[0].rect;
            let command = json!({
                "kind":"list.remove_marker", "page":0,
                "x":(r[0] + r[2]) / 2., "y":(r[1] + r[3]) / 2.
            });
            assert_eq!(
                TextMutation::parse(&document, command.as_object().unwrap(), &rendered, None)
                    .map(|_| ()).unwrap_err().reason,
                reason,
                "{mark}"
            );
        }
    }

    #[test]
    fn owned_math_font_marker_parses_only_as_marker_removal() {
        let (document, page) = separate_marker("ABCDEF+CMSY10", b"\\267", 40., 100.);
        let rendered = synthetic_text(&document, &page);
        let point = rendered.glyphs[0].rect;
        let mut command = json!({
            "kind":"list.remove_marker", "page":0,
            "x":(point[0] + point[2]) / 2., "y":(point[1] + point[3]) / 2.
        }).as_object().unwrap().clone();
        let mutation = TextMutation::parse(&document, &command, &rendered, None).unwrap();
        assert_eq!(mutation.old.text, "•");
        assert!(matches!(mutation.action, Action::Replace { full, .. } if full.is_empty()));

        command.insert("kind".into(), json!("text.replace"));
        command.insert("new_text".into(), json!(""));
        assert_eq!(
            TextMutation::parse(&document, &command, &rendered, None)
                .map(|_| ()).unwrap_err().reason,
            "formula_not_editable"
        );
    }

    #[test]
    fn inline_labels_match_the_reference_without_eating_body_text() {
        for text in [
            "1. Item",
            "(iv) Item",
            "[a] Item",
            "2.3) Item",
            "q: Item",
            "· Item",
            "— Item",
            "  1.   Item",
        ] {
            let (end, _, _) = marker_prefix(text).unwrap();
            assert_eq!(&text[end..], "Item", "{text}");
        }
        for text in [
            "1.1 Introduction",
            "Ordinary text",
            "1. ",
            "1.",
            "α. Item",
            "1234.123] Item",
            "(iv.) Item",
        ] {
            assert!(marker_prefix(text).is_none(), "{text}");
        }
    }
}
