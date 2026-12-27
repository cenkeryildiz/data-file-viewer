//! Read-only source-style overlays using the pinned content editor's public reader.
//! Only source runs whose exact text and position match native glyphs are exposed.
//! Detailed glyph identities require a byte-proven source font program.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, NOT_FOUND, REFUSED, RESOURCE_LIMIT};
use pdfcraft_cos::{Document, Object, Stream};
use pdfcraft_model::Page;
use pdfcraft_render::text::PageText;
use serde_json::{Value, json};
use std::collections::HashSet;
#[path = "overlay_forms.rs"]
mod forms;
#[path = "overlay_trace.rs"]
mod trace;

pub const MAX_CONTENT_BYTES: usize = 2 << 20;
pub const MAX_OVERLAY_SPANS: usize = 10_000;
const MAX_MATCH_WORK: usize = 20_000_000;
const MAX_FONT_GRAPH: usize = 40_000;
const MAX_FONT_DECODED_BYTES: usize = 32 << 20;

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn refused(reason: &'static str, message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason(reason)
}
fn unsupported() -> ErrorBody {
    refused(
        "overlay_source_unsupported",
        "This page uses content the native source-style overlay cannot yet represent faithfully.",
    )
}
fn mismatch() -> ErrorBody {
    refused(
        "overlay_source_mismatch",
        "The source runs could not be matched exactly to the native page glyphs.",
    )
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "The page exceeds the native overlay budget.",
    )
    .reason("overlay_limit")
}
fn rounded(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn decode(stream: &Stream, cap: usize) -> Result<Vec<u8>, ErrorBody> {
    // Reject indirect/malformed filter specifications instead of allowing a lenient
    // metadata decoder to drop a filter and mistake encoded bytes for content.
    match stream.dict.get(b"Filter") {
        None | Some(Object::Null | Object::Name(_)) => {}
        Some(Object::Array(values))
            if values.len() <= 8 && values.iter().all(|v| matches!(v, Object::Name(_))) => {}
        _ => return Err(unsupported()),
    }
    match stream.dict.get(b"DecodeParms") {
        None | Some(Object::Null | Object::Dict(_)) => {}
        Some(Object::Array(values))
            if values.len() <= 8
                && values
                    .iter()
                    .all(|v| matches!(v, Object::Null | Object::Dict(_))) => {}
        _ => return Err(unsupported()),
    }
    if stream.raw.len() > cap {
        return Err(limit());
    }
    pdfcraft_filters::decode(&stream.filters(), &stream.raw, cap).map_err(|_| limit())
}

/// The upstream source reader has a general stream limit; check all referenced font
/// metadata/programs under this adapter's smaller aggregate budget before calling it.
fn font_budget(
    document: &Document,
    font: &Object,
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    let mut stack = vec![(font.clone(), 0usize)];
    let mut seen = HashSet::new();
    let mut work = 0usize;
    let mut decoded_bytes = 0usize;
    while let Some((object, depth)) = stack.pop() {
        checkpoint(control)?;
        work = work.saturating_add(1);
        if depth > 32 || work > MAX_FONT_GRAPH || stack.len() > MAX_FONT_GRAPH {
            return Err(limit());
        }
        match object {
            Object::Ref(reference) => {
                if !seen.insert(reference) {
                    continue;
                }
                let object = document.try_get(reference.num).map_err(|_| unsupported())?;
                stack.push(((*object).clone(), depth + 1));
            }
            Object::Array(values) => {
                if values.len().saturating_add(stack.len()) > MAX_FONT_GRAPH {
                    return Err(limit());
                }
                stack.extend(values.into_iter().map(|value| (value, depth + 1)));
            }
            Object::Dict(dictionary) => {
                if dictionary.len().saturating_add(stack.len()) > MAX_FONT_GRAPH {
                    return Err(limit());
                }
                stack.extend(
                    dictionary
                        .iter()
                        .map(|(_, value)| (value.clone(), depth + 1)),
                );
            }
            Object::Stream(stream) => {
                let data = decode(
                    &stream,
                    (16 << 20).min(MAX_FONT_DECODED_BYTES.saturating_sub(decoded_bytes)),
                )?;
                decoded_bytes = decoded_bytes.saturating_add(data.len());
                if decoded_bytes > MAX_FONT_DECODED_BYTES {
                    return Err(limit());
                }
                stack.extend(
                    stream
                        .dict
                        .iter()
                        .map(|(_, value)| (value.clone(), depth + 1)),
                );
            }
            Object::String(value) if value.bytes.len() > MAX_CONTENT_BYTES => return Err(limit()),
            _ => {}
        }
    }
    Ok(())
}

fn preflight(
    document: &Document,
    page: &Page,
    control: Option<&ExecutionControl>,
) -> Result<(), ErrorBody> {
    let mut stack = page
        .dict
        .get(b"Contents")
        .cloned()
        .into_iter()
        .collect::<Vec<_>>();
    let mut seen = HashSet::new();
    let mut content = Vec::new();
    let mut count = 0usize;
    // Contents can be split between tokens; concatenate exactly as the upstream
    // content reader does, preserving the newline boundaries it inserts.
    let mut pieces = Vec::new();
    while let Some(object) = stack.pop() {
        checkpoint(control)?;
        count = count.saturating_add(1);
        if count > 128 {
            return Err(limit());
        }
        match object {
            Object::Ref(reference) => {
                if !seen.insert(reference) {
                    return Err(unsupported());
                }
                stack.push((*document.try_get(reference.num).map_err(|_| unsupported())?).clone());
            }
            Object::Array(values) => {
                if values.len() > 64 {
                    return Err(limit());
                }
                stack.extend(values.into_iter().rev());
            }
            Object::Stream(stream) => {
                let data = decode(&stream, MAX_CONTENT_BYTES.saturating_sub(content.len()))?;
                content.extend_from_slice(&data);
                pieces.push(data);
            }
            Object::Null => {}
            _ => return Err(unsupported()),
        }
    }
    let joined = pdfcraft_content::Pieces::join(&pieces);
    if joined.len() > MAX_CONTENT_BYTES {
        return Err(limit());
    }
    let parsed = joined.parse();
    if parsed.skipped != 0 || parsed.ops.len() > 100_000 {
        return Err(unsupported());
    }
    let mut depth = 0usize;
    // The same page state the editor accepts, so what reads as editable is what it can edit.
    crate::text_edit::text_clips(&parsed.ops)?;
    crate::text_edit::check_state(document, page, &parsed.ops).map_err(|_| unsupported())?;
    for op in parsed.ops {
        checkpoint(control)?;
        // text_lines cannot report detailed rendering modes without losing state.
        if op.is("Tr") && !matches!(op.num(0), Some(0.0) | Some(2.0)) {
            return Err(unsupported());
        }
        if op.is("q") {
            depth = depth.saturating_add(1);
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
    if let Some(resources) = page.dict.get(b"Resources") {
        let resources = document.resolve(resources);
        if let Some(fonts) = resources.as_dict().and_then(|r| r.get(b"Font")) {
            font_budget(document, fonts, control)?;
        }
    }
    Ok(())
}

pub(crate) fn displayed_box(
    page: &Page,
    document: &Document,
    rect: [f64; 4],
) -> Result<[f64; 4], ErrorBody> {
    let matrix = pdfcraft_content::Matrix(page.view_matrix(document))
        .invert()
        .ok_or_else(mismatch)?;
    let transformed = matrix.bbox(rect);
    let (_, height) = page.display_size(document);
    let [x0, y0, x1, y1] = transformed;
    let result = [x0, height - y1, x1, height - y0];
    if result.iter().any(|n| !n.is_finite()) {
        return Err(mismatch());
    }
    Ok(result)
}

/// Inverse of [`displayed_box`]: displayed page points (top-left origin) to the page's user space.
pub(crate) fn user_box(page: &Page, document: &Document, shown: [f64; 4]) -> Result<[f64; 4], ErrorBody> {
    let (_, height) = page.display_size(document);
    let [x0, t0, x1, t1] = shown;
    let result = pdfcraft_content::Matrix(page.view_matrix(document)).bbox([x0, height - t1, x1, height - t0]);
    if result.iter().any(|n| !n.is_finite()) {
        return Err(mismatch());
    }
    Ok(result)
}

fn near(glyph: &[f32; 4], source: &[f64; 4], tolerance: f64) -> bool {
    let x = (f64::from(glyph[0]) + f64::from(glyph[2])) * 0.5;
    let y = (f64::from(glyph[1]) + f64::from(glyph[3])) * 0.5;
    x >= source[0] - tolerance
        && x <= source[2] + tolerance
        && y >= source[1] - tolerance
        && y <= source[3] + tolerance
}

/// `rendered` must come from the same page/document generation. Output keeps
/// content order, source spelling/font/size, and accepted native glyph em boxes.
pub fn page_overlay(
    document: &Document,
    page: usize,
    rendered: &PageText,
    geo: &str,
    detail: bool,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    // Form resources are local namespaces. Expand only into a temporary source
    // reader document; original native glyphs remain the independent match.
    let expanded = forms::expand(document, page, control)?;
    overlay(document, page, rendered, geo, detail, expanded, control)
}

/// The overlay of the text the page draws itself, span for span what the editor can write;
/// text inside forms is left out.
pub(crate) fn own_text(
    document: &Document,
    page: usize,
    rendered: &PageText,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    overlay(document, page, rendered, "", false, None, control)
}

fn append_match_text(text: &mut String, glyphs: &str, want: &str, detail: bool) {
    for ch in glyphs.chars() {
        // A drawn space and a layout-inferred gap can represent the same word boundary.
        if detail || ch != ' ' || !text.ends_with(' ') || want.as_bytes().get(text.len()) == Some(&b' ') {
            text.push(ch);
        }
    }
}

fn overlay(
    document: &Document,
    page: usize,
    rendered: &PageText,
    geo: &str,
    detail: bool,
    expanded: Option<forms::Expanded>,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    checkpoint(control)?;
    let original_document = document;
    let document = expanded.as_ref().map(|e| &e.document).unwrap_or(document);
    let pages = pdfcraft_model::pages(document);
    let selected = pages
        .get(page)
        .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
    preflight(document, selected, control)?;
    if rendered.glyphs.len() > crate::text::MAX_TEXT_CHARS
        || rendered.glyphs.len() != rendered.line_of.len()
        || rendered.glyphs.len() != rendered.space_before.len()
    {
        return Err(limit());
    }
    let lines = pdfcraft_edit::text::text_lines(document, page).map_err(|_| unsupported())?;
    checkpoint(control)?;
    if lines.len() > MAX_OVERLAY_SPANS {
        return Err(limit());
    }
    let mut used = vec![false; rendered.glyphs.len()];
    // The reader measures vertical lines along x; their spans come from the vertical metrics.
    let columns = if detail { Default::default() } else { crate::text_edit::vertical::columns(document, selected)? };
    let mut unmatched = 0usize;
    let mut work = 0usize;
    let mut bytes = 0usize;
    let mut spans = Vec::with_capacity(lines.len());
    let mut source_fonts = Vec::with_capacity(lines.len());
    for line in lines {
        checkpoint(control)?;
        bytes = bytes.saturating_add(line.text.len());
        if bytes > crate::text::MAX_TEXT_BYTES {
            return Err(limit());
        }
        let source = displayed_box(selected, document, line.rect)?;
        let size = line.size * selected.user_unit(document);
        // A line the page cannot show faithfully is left without a span and says why; it never fails the page.
        let mut skip =
            |reason: &'static str, spans: &mut Vec<Value>, line: &pdfcraft_edit::text::TextLine| {
                unmatched += 1;
                spans.push(
                    json!({"font":line.base_font,"size":rounded(size),"bbox":null,
                "source_box":source.map(rounded),"text":line.text,"unmatched":reason}),
                );
            };
        if let Some(column) = columns.get(&line.paint_pos().1) {
            let bbox = displayed_box(selected, document, column.rect)?;
            for (glyph, used) in rendered.glyphs.iter().zip(&mut used) {
                *used |= near(&glyph.rect, &bbox, 0.5);
            }
            source_fonts.push(line.font);
            spans.push(json!({"font":line.base_font,"size":rounded(size),"bbox":bbox.map(rounded),"text":column.text}));
            continue;
        }
        if !line.decodable
            || !line.size.is_finite()
            || line.size <= 0.0
            || line.base_font.is_empty()
            || !size.is_finite()
            || size > 10_000.0
        {
            skip("overlay_source_unsupported", &mut spans, &line);
            source_fonts.push(line.font);
            continue;
        }
        // Lines after a word gap carry a leading space the rendered glyph text lacks.
        let want = line.text.trim();
        if want.is_empty() {
            skip("overlay_source_blank", &mut spans, &line);
            source_fonts.push(line.font);
            continue;
        }
        let mut matched = None;
        let mut ambiguous = false;
        for start in 0..rendered.glyphs.len() {
            work = work.saturating_add(1);
            if work > MAX_MATCH_WORK {
                return Err(limit());
            }
            let glyph = rendered.glyphs.get(start).ok_or_else(mismatch)?;
            if used.get(start) == Some(&true) || !near(&glyph.rect, &source, size * 0.25 + 0.5) {
                continue;
            }
            let mut text = String::new();
            for end in start..rendered.glyphs.len() {
                work = work.saturating_add(1);
                if work > MAX_MATCH_WORK {
                    return Err(limit());
                }
                if used.get(end) == Some(&true)
                    || rendered.line_of.get(start) != rendered.line_of.get(end)
                {
                    break;
                }
                let glyph = rendered.glyphs.get(end).ok_or_else(mismatch)?;
                if !near(&glyph.rect, &source, size * 0.25 + 0.5) {
                    break;
                }
                if end != start && rendered.space_before.get(end) == Some(&true) {
                    append_match_text(&mut text, " ", want, detail);
                }
                append_match_text(&mut text, &glyph.text, want, detail);
                if text == want {
                    if matched.replace((start, end + 1)).is_some() {
                        ambiguous = true;
                    }
                    break;
                }
                if !want.starts_with(&text) {
                    break;
                }
            }
        }
        let Some((start, end)) = matched.filter(|_| !ambiguous) else {
            skip(
                if ambiguous {
                    "overlay_source_ambiguous"
                } else {
                    "overlay_source_mismatch"
                },
                &mut spans,
                &line,
            );
            source_fonts.push(line.font);
            continue;
        };
        let mut bbox = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for index in start..end {
            let glyph = rendered.glyphs.get(index).ok_or_else(mismatch)?;
            if glyph.rect.iter().any(|v| !v.is_finite()) {
                return Err(mismatch());
            }
            bbox[0] = bbox[0].min(f64::from(glyph.rect[0]));
            bbox[1] = bbox[1].min(f64::from(glyph.rect[1]));
            bbox[2] = bbox[2].max(f64::from(glyph.rect[2]));
            bbox[3] = bbox[3].max(f64::from(glyph.rect[3]));
            *used.get_mut(index).ok_or_else(mismatch)? = true;
        }
        source_fonts.push(line.font);
        spans.push(json!({"font":line.base_font,"size":(size * 1000.0).round()/1000.0,"bbox":bbox.map(rounded),"text":line.text}));
    }
    // Detailed glyph identities are only provable when every line matched and every glyph is claimed.
    let unclaimed = used.iter().filter(|used| !**used).count();
    if detail && (unmatched > 0 || unclaimed > 0) {
        return Err(mismatch());
    }
    let (width, height) = selected.display_size(document);
    if detail {
        trace::enrich(
            original_document,
            document,
            page,
            &source_fonts,
            &mut spans,
            control,
        )?;
    }
    checkpoint(control)?;
    let mut result = json!({"page":page,"width":rounded(width),"height":rounded(height),
        "rotation":selected.rotation(document),"spans":spans,"geo":geo,
        "unmatched_lines":unmatched,"unclaimed_glyphs":unclaimed});
    if let Some(expanded) = expanded.as_ref().filter(|e| !e.blocks.is_empty()) {
        result["blocks"] = json!(expanded.blocks);
    }
    let native = crate::reflow::summaries(original_document, page);
    if !native.is_empty() {
        let blocks = result
            .as_object_mut()
            .ok_or_else(unsupported)?
            .entry("blocks")
            .or_insert_with(|| json!([]));
        blocks
            .as_array_mut()
            .ok_or_else(unsupported)?
            .extend(native);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Dict, PdfString};
    use pdfcraft_render::text::TextGlyph;

    fn fixture(body: &[u8]) -> Document {
        let mut doc = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut doc, 0, 300.0, 300.0).unwrap();
        let mut font = Dict::new();
        font.set(b"Type".to_vec(), Object::name("Font"));
        font.set(b"Subtype".to_vec(), Object::name("Type1"));
        font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
        let font = doc.add(Object::Dict(font));
        let mut fonts = Dict::new();
        fonts.set(b"F1".to_vec(), Object::Ref(font));
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        let stream = doc.add(Object::Stream(Stream::from_raw(Dict::new(), body.to_vec())));
        doc.update_dict(page, |d| {
            d.set(b"Resources".to_vec(), Object::Dict(resources));
            d.set(b"Contents".to_vec(), Object::Ref(stream));
        })
        .unwrap();
        doc
    }
    fn text(value: &str) -> PageText {
        PageText {
            glyphs: vec![TextGlyph {
                text: value.into(),
                rect: [30.0, 40.4, 38.0, 52.4],
                quad: [[30.0, 40.4], [38.0, 40.4], [38.0, 52.4], [30.0, 52.4]],
                direction: [1.0, 0.0],
            }],
            line_of: vec![0],
            space_before: vec![false],
        }
    }
    #[test]
    fn inline_images_and_rectangle_clips_leave_the_text_readable() {
        let refused = |body: &[u8]| {
            page_overlay(&fixture(body), 0, &text("A"), "geo", false, None)
                .map(|_| ())
                .map_err(|e| e.reason.into_owned())
        };
        assert!(
            refused(b"q 20 20 40 40 re W n Q BT /F1 12 Tf 1 0 0 1 30 250 Tm (A) Tj ET").is_ok()
        );
        assert!(
            refused(
                b"BI /W 1 /H 1 /BPC 8 /CS /G ID \0 EI BT /F1 12 Tf 1 0 0 1 30 250 Tm (A) Tj ET"
            )
            .is_ok()
        );
        assert!(
            refused(b"q 0 0 300 300 re W n BT /F1 12 Tf 1 0 0 1 30 250 Tm (A) Tj ET Q").is_ok()
        );
    }
    #[test]
    fn source_font_and_text_are_preserved_with_native_geometry() {
        let doc = fixture(b"BT /F1 12 Tf 1 0 0 1 30 250 Tm (A) Tj ET");
        let value = page_overlay(&doc, 0, &text("A"), "geo", false, None).unwrap();
        assert_eq!(
            value["spans"][0],
            json!({"font":"Helvetica","size":12.0,"bbox":[30.0,40.4,38.0,52.4],"text":"A"})
        );
        assert_eq!(value["geo"], "geo");
        // A line that does not match its glyphs gets no span of its own: the page still answers.
        let other = page_overlay(&doc, 0, &text("B"), "geo", false, None).unwrap();
        assert_eq!(other["spans"][0]["bbox"], Value::Null);
        assert_eq!(other["spans"][0]["unmatched"], "overlay_source_mismatch");
        assert_eq!(other["spans"][0]["text"], "A");
        assert_eq!(
            (
                other["unmatched_lines"].as_u64(),
                other["unclaimed_glyphs"].as_u64()
            ),
            (Some(1), Some(1))
        );
        // Detailed glyph identities stay all-or-nothing.
        assert_eq!(
            page_overlay(&doc, 0, &text("B"), "geo", true, None)
                .unwrap_err()
                .reason,
            "overlay_source_mismatch"
        );
    }
    #[test]
    fn a_leading_word_gap_space_in_the_source_still_matches() {
        let doc = fixture(b"BT /F1 12 Tf 1 0 0 1 30 250 Tm ( A) Tj ET");
        let value = page_overlay(&doc, 0, &text("A"), "g", false, None).unwrap();
        assert_eq!(value["spans"][0]["bbox"], json!([30.0, 40.4, 38.0, 52.4]));
        assert_eq!(value["spans"][0]["text"], " A");
        assert_eq!(value["unmatched_lines"], 0);
    }
    #[test]
    fn duplicate_spaces_match_a_word_boundary_but_missing_spaces_do_not() {
        let doc = fixture(b"BT /F1 12 Tf 1 0 0 1 30 250 Tm (A B) Tj ET");
        let value = page_overlay(&doc, 0, &text("A  B"), "g", false, None).unwrap();
        assert_eq!(value["spans"][0]["text"], "A B");
        assert_eq!(value["unmatched_lines"], 0);
        let value = page_overlay(&doc, 0, &text("AB"), "g", false, None).unwrap();
        assert_eq!(value["unmatched_lines"], 1);
        let detailed = page_overlay(&doc, 0, &text("A  B"), "g", true, None);
        assert_eq!(detailed.unwrap_err().reason, "overlay_source_mismatch");
        let spaced = fixture(b"BT /F1 12 Tf 1 0 0 1 30 250 Tm (A  B) Tj ET");
        let value = page_overlay(&spaced, 0, &text("A B"), "g", false, None).unwrap();
        assert_eq!(value["unmatched_lines"], 1);
        let mut inferred = text("A");
        let mut gap = inferred.glyphs[0].clone();
        gap.text = " ".into();
        gap.rect = [38., 40.4, 41., 52.4];
        let mut last = gap.clone();
        last.text = "B".into();
        last.rect = [41., 40.4, 49., 52.4];
        inferred.glyphs.extend([gap, last]);
        inferred.line_of.extend([0, 0]);
        inferred.space_before.extend([true, false]);
        let value = page_overlay(&doc, 0, &inferred, "g", false, None).unwrap();
        assert_eq!(value["unmatched_lines"], 0);
    }
    #[test]
    fn unsupported_detail_forms_and_metadata_fail_explicitly() {
        let doc = fixture(b"/Form1 Do");
        assert_eq!(
            page_overlay(&doc, 0, &PageText::default(), "g", false, None)
                .unwrap_err()
                .reason,
            "overlay_source_unsupported"
        );
        assert_eq!(
            page_overlay(&doc, 0, &PageText::default(), "g", true, None)
                .unwrap_err()
                .reason,
            "overlay_source_unsupported"
        );
    }
    #[test]
    fn empty_pages_cancel_and_content_budgets_are_checked() {
        let doc = fixture(b"");
        assert_eq!(
            page_overlay(&doc, 0, &PageText::default(), "g", false, None).unwrap()["spans"],
            json!([])
        );
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            page_overlay(&doc, 0, &PageText::default(), "g", false, Some(&control))
                .unwrap_err()
                .code,
            "CANCELLED"
        );
        let doc = fixture(&vec![b' '; MAX_CONTENT_BYTES + 1]);
        assert_eq!(
            page_overlay(&doc, 0, &PageText::default(), "g", false, None)
                .unwrap_err()
                .reason,
            "overlay_limit"
        );
    }
    #[test]
    fn ambiguous_duplicate_source_runs_are_never_assigned_a_style() {
        let doc = fixture(b"BT /F1 12 Tf 1 0 0 1 30 250 Tm (A) Tj ET");
        let mut duplicate = text("A");
        duplicate.glyphs.push(duplicate.glyphs[0].clone());
        duplicate.line_of.push(0);
        duplicate.space_before.push(false);
        let value = page_overlay(&doc, 0, &duplicate, "g", false, None).unwrap();
        assert_eq!(value["spans"][0]["bbox"], Value::Null);
        assert_eq!(value["spans"][0]["unmatched"], "overlay_source_ambiguous");
        // Retain the source PDF string type in this fixture's API coverage.
        assert_eq!(PdfString::text("İ").to_text(), "İ");
    }
}
