//! Read-only selection/search DTOs from native displayed-space text. No editable
//! font/run metadata is invented. Character subdivision preserves the source Unicode.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT, RESOURCE_LIMIT, UNAVAILABLE};
use pdfcraft_render::text::{PageText, TextGlyph};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashSet;
use unicode_normalization::char::is_combining_mark;

pub const MAX_TEXT_CHARS: usize = 100_000;
pub const MAX_TEXT_BYTES: usize = 1 << 20;
pub const MAX_SEARCH_QUADS: usize = 200;

pub fn validate_query(query: &str) -> Result<(), ErrorBody> {
    if query.trim().is_empty() || query.chars().take(257).count() > 256 {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "Search requires between 1 and 256 characters.",
        ));
    }
    Ok(())
}

fn invalid() -> ErrorBody {
    ErrorBody::new(
        UNAVAILABLE,
        "Native text has invalid geometry or line structure.",
    )
    .reason("invalid_text_geometry")
}

fn limit() -> ErrorBody {
    ErrorBody::new(RESOURCE_LIMIT, "The page exceeds the native text budget.").reason("text_limit")
}

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}

fn rounded(value: f64) -> f64 {
    // Round only when multiplication remains finite (source glyphs are f32).
    if value.abs() <= f64::MAX / 100.0 {
        (value * 100.0).round() / 100.0
    } else {
        value
    }
}

fn bbox(quad: [[f32; 2]; 4]) -> [f64; 4] {
    let mut rect = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for [x, y] in quad {
        rect[0] = rect[0].min(f64::from(x));
        rect[1] = rect[1].min(f64::from(y));
        rect[2] = rect[2].max(f64::from(x));
        rect[3] = rect[3].max(f64::from(y));
    }
    rect
}

fn interpolate(a: [f32; 2], b: [f32; 2], fraction: f64) -> [f32; 2] {
    std::array::from_fn(|axis| {
        (f64::from(a[axis]) * (1.0 - fraction) + f64::from(b[axis]) * fraction) as f32
    })
}

/// Search-only equivalences for Latin presentation ligatures. Selection retains
/// the exact source scalars; other compatibility characters are never normalized.
fn search_form(text: &str) -> Cow<'_, str> {
    if !text.chars().any(|c| ('\u{fb00}'..='\u{fb06}').contains(&c)) {
        return Cow::Borrowed(text);
    }
    let mut result = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\u{fb00}' => result.push_str("ff"),
            '\u{fb01}' => result.push_str("fi"),
            '\u{fb02}' => result.push_str("fl"),
            '\u{fb03}' => result.push_str("ffi"),
            '\u{fb04}' => result.push_str("ffl"),
            '\u{fb05}' | '\u{fb06}' => result.push_str("st"),
            _ => result.push(c),
        }
    }
    Cow::Owned(result)
}

fn glyph_text(text: &str, search: bool) -> Cow<'_, str> {
    if search {
        search_form(text)
    } else {
        Cow::Borrowed(text)
    }
}

pub(crate) fn is_rtl(c: char) -> bool {
    matches!(c, '\u{590}'..='\u{8ff}' | '\u{fb1d}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}'
        | '\u{10800}'..='\u{10fff}' | '\u{1e800}'..='\u{1efff}')
}

/// How the first word of a line follows the line before it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Join {
    /// A new word.
    Space,
    /// No space: a compound broken after its own hyphen, or Chinese and Japanese text.
    Tight,
    /// One word broken for the line: the hyphen at `hyphen` is no part of it.
    Split,
}

pub(crate) struct LineStart {
    pub at: usize,
    pub join: Join,
    /// The hyphen ending the line before a `Split`.
    pub hyphen: usize,
}

/// Every line after the first, with how it joins the one before: the paragraph editor's own rule
/// (`flow::splits`/`compound`), with the rest of the page as its evidence.
pub(crate) fn line_joins(page: &PageText) -> Vec<LineStart> {
    let count = page.glyphs.len().min(page.line_of.len()).min(page.space_before.len());
    let blank = |i: usize| page.glyphs[i].text.chars().all(char::is_whitespace);
    // Glyph `i` (≥ 1) continues the word of glyph `i - 1`.
    let joined = |i: usize| {
        page.line_of[i] == page.line_of[i - 1] && !page.space_before[i] && !blank(i) && !blank(i - 1)
    };
    let word = |from: usize, to: usize| page.glyphs[from..to].iter().map(|g| g.text.as_str()).collect::<String>();
    let mut words: Option<HashSet<String>> = None;
    let mut out = Vec::new();
    for at in 1..count {
        if page.line_of[at] == page.line_of[at - 1] {
            continue;
        }
        let mut start = LineStart { at, join: Join::Space, hyphen: 0 };
        let mut end = at;
        while end > 1 && blank(end - 1) && page.line_of[end - 2] == page.line_of[at - 1] {
            end -= 1;
        }
        let mut next = at;
        while next + 1 < count && blank(next) && page.line_of[next + 1] == page.line_of[at] {
            next += 1;
        }
        let edge = page.glyphs[end - 1].text.chars().next_back();
        let first = page.glyphs[next].text.chars().next();
        let cjk = |c: Option<char>| c.is_some_and(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{f900}'..='\u{faff}' | '\u{3000}'..='\u{303f}' | '\u{ff00}'..='\u{ff60}'));
        if edge.is_some_and(|c| crate::flow::HYPHENS.contains(&c)) || (cjk(edge) && cjk(first)) {
            let mut from = end - 1;
            while from > 0 && joined(from) {
                from -= 1;
            }
            let mut to = next + 1;
            while to < count && joined(to) {
                to += 1;
            }
            let (head, tail) = (word(from, end), word(next, to));
            let words = words.get_or_insert_with(|| page_words(page, count));
            if crate::flow::splits(words, &head, &tail) {
                (start.join, start.hyphen) = (Join::Split, end - 1);
            } else if crate::flow::compound(&head, &tail) {
                start.join = Join::Tight;
            }
        }
        out.push(start);
    }
    out
}

/// The page's words, without either half of one broken at a line end: a half is no evidence.
fn page_words(page: &PageText, count: usize) -> HashSet<String> {
    let mut lines = vec![vec![String::new()]];
    for i in 0..count {
        if i > 0 && page.line_of[i] != page.line_of[i - 1] {
            lines.push(vec![String::new()]);
        }
        let line = lines.last_mut().expect("starts with one line");
        let blank = page.glyphs[i].text.chars().all(char::is_whitespace);
        if blank || page.space_before[i] {
            line.push(String::new());
        }
        if !blank {
            line.last_mut().expect("starts with one word").push_str(&page.glyphs[i].text);
        }
    }
    let mut words = HashSet::new();
    let mut broken = false;
    for mut line in lines {
        line.retain(|w| !w.is_empty());
        let tail = usize::from(broken);
        broken = line.pop_if(|w| w.ends_with(crate::flow::HYPHENS)).is_some();
        words.extend(line.iter().skip(tail).map(|w| crate::flow::bare(w)));
    }
    words
}

/// The page's logical text: one entry per character, in the reader's reading order, each with its
/// share of the glyph that drew it along the writing direction (from the other end for right-to-left
/// text; combining marks share their base's). Line ids and gaps survive unchanged.
pub(crate) fn characters(
    page: &PageText,
    search: bool,
    control: Option<&ExecutionControl>,
) -> Result<PageText, ErrorBody> {
    if page.glyphs.len() > MAX_TEXT_CHARS {
        return Err(limit());
    }
    if page.glyphs.len() != page.line_of.len() || page.glyphs.len() != page.space_before.len() {
        return Err(invalid());
    }
    let mut count = 0usize;
    let mut bytes = 0usize;
    for (index, glyph) in page.glyphs.iter().enumerate() {
        if index % 256 == 0 {
            checkpoint(control)?;
        }
        bytes = bytes.saturating_add(glyph.text.len());
        if bytes > MAX_TEXT_BYTES {
            return Err(limit());
        }
        count = count.saturating_add(glyph_text(&glyph.text, search).chars().count());
        if count > MAX_TEXT_CHARS || bytes > MAX_TEXT_BYTES {
            return Err(limit());
        }
        if glyph
            .rect
            .iter()
            .chain(glyph.quad.iter().flatten())
            .chain(glyph.direction.iter())
            .any(|v| !v.is_finite())
            || glyph.rect[0] > glyph.rect[2]
            || glyph.rect[1] > glyph.rect[3]
            || index
                .checked_sub(1)
                .is_some_and(|previous| page.line_of.get(previous) > page.line_of.get(index))
        {
            return Err(invalid());
        }
    }
    let mut output = PageText::default();
    output
        .glyphs
        .try_reserve_exact(count)
        .map_err(|_| limit())?;
    output
        .line_of
        .try_reserve_exact(count)
        .map_err(|_| limit())?;
    output
        .space_before
        .try_reserve_exact(count)
        .map_err(|_| limit())?;
    for (index, glyph) in page.glyphs.iter().enumerate() {
        if index % 256 == 0 {
            checkpoint(control)?;
        }
        let content = glyph_text(&glyph.text, search);
        let base = |i: usize, c: char| i == 0 || !is_combining_mark(c);
        let total = content.chars().enumerate().filter(|(i, c)| base(*i, *c)).count();
        // shortcut: one direction per glyph (the first letter's); a mixed-direction /ActualText
        // span drawn as one glyph is placed approximately, until the reader reports its parts.
        let rtl = content.chars().find(|c| c.is_alphabetic()).is_some_and(is_rtl);
        let mut slot = 0;
        for (part, character) in content.chars().enumerate() {
            slot += usize::from(part > 0 && base(part, character));
            let at = if rtl { total - 1 - slot } else { slot };
            let start = at as f64 / total as f64;
            let end = (at + 1) as f64 / total as f64;
            let [a, b, c, d] = glyph.quad;
            let quad = [
                interpolate(a, b, start),
                interpolate(a, b, end),
                interpolate(d, c, end),
                interpolate(d, c, start),
            ];
            let rect = bbox(quad).map(|v| v as f32);
            output.glyphs.push(TextGlyph {
                text: character.to_string(),
                rect,
                quad,
                direction: glyph.direction,
            });
            output
                .line_of
                .push(*page.line_of.get(index).ok_or_else(invalid)?);
            output
                .space_before
                .push(part == 0 && *page.space_before.get(index).ok_or_else(invalid)?);
        }
    }
    Ok(output)
}

pub fn page_lines(
    text: &PageText,
    page: usize,
    display: (f64, f64),
    geo: &str,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    if !display.0.is_finite() || !display.1.is_finite() || display.0 <= 0.0 || display.1 <= 0.0 {
        return Err(invalid());
    }
    let text = characters(text, false, control)?;
    let mut joins = line_joins(&text).into_iter().peekable();
    let mut join = None;
    let entry = |rect: [f64; 4], chars: Vec<Value>, join: Option<Join>| {
        let mut line = json!({"bbox":rect.map(rounded),"chars":chars});
        match join {
            Some(Join::Tight) => line["join"] = json!("tight"),
            Some(Join::Split) => line["join"] = json!("split"),
            _ => {}
        }
        line
    };
    let mut lines = Vec::new();
    let mut chars = Vec::new();
    let mut line = None;
    let mut rect = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut previous: Option<&TextGlyph> = None;
    for (index, glyph) in text.glyphs.iter().enumerate() {
        if index % 256 == 0 {
            checkpoint(control)?;
        }
        let next_line = text.line_of.get(index).copied();
        if line != next_line && !chars.is_empty() {
            lines.push(entry(rect, std::mem::take(&mut chars), join));
            join = joins.next_if(|s| s.at == index).map(|s| s.join);
            rect = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            previous = None;
        }
        if text.space_before.get(index) == Some(&true)
            && let Some(previous) = previous
            && !previous.text.ends_with(char::is_whitespace)
            && !glyph.text.starts_with(char::is_whitespace)
        {
            // The native layout inferred a word gap; retain it in copy/selection. It lies between
            // the facing edges: in right-to-left text the next glyph is on the other side.
            let along = |p: [f32; 2]| p[0] * glyph.direction[0] + p[1] * glyph.direction[1];
            let gap = bbox(if along(glyph.quad[0]) < along(previous.quad[0]) {
                [glyph.quad[1], previous.quad[0], previous.quad[3], glyph.quad[2]]
            } else {
                [previous.quad[1], glyph.quad[0], glyph.quad[3], previous.quad[2]]
            });
            chars.push(json!({"c":" ","bbox":gap.map(rounded)}));
        }
        let box_ = bbox(glyph.quad);
        rect[0] = rect[0].min(box_[0]);
        rect[1] = rect[1].min(box_[1]);
        rect[2] = rect[2].max(box_[2]);
        rect[3] = rect[3].max(box_[3]);
        chars.push(json!({"c":glyph.text,"bbox":box_.map(rounded)}));
        line = next_line;
        previous = Some(glyph);
    }
    if !chars.is_empty() {
        lines.push(entry(rect, chars, join));
    }
    checkpoint(control)?;
    Ok(
        json!({"page":page,"width":rounded(display.0),"height":rounded(display.1),"lines":lines,"geo":geo}),
    )
}

/// Enclose same-direction text using the first glyph's affine basis, preserving
/// rotation/skew. Wire order is upper-left, upper-right, lower-left, lower-right.
pub(crate) fn search_quad(glyphs: &[[[f32; 2]; 4]]) -> Result<[[f64; 2]; 4], ErrorBody> {
    let first = glyphs.first().ok_or_else(invalid)?;
    let [a, b, _, d] = first.map(|point| point.map(f64::from));
    let u = [b[0] - a[0], b[1] - a[1]];
    let v = [d[0] - a[0], d[1] - a[1]];
    let det = u[0] * v[1] - u[1] * v[0];
    if !det.is_finite() || det.abs() < 1e-12 {
        return Err(invalid());
    }
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for glyph in glyphs {
        for [x, y] in glyph.map(|point| point.map(f64::from)) {
            let x = x - a[0];
            let y = y - a[1];
            let s = (x * v[1] - y * v[0]) / det;
            let t = (u[0] * y - u[1] * x) / det;
            bounds[0] = bounds[0].min(s);
            bounds[1] = bounds[1].min(t);
            bounds[2] = bounds[2].max(s);
            bounds[3] = bounds[3].max(t);
        }
    }
    let point = |s: f64, t: f64| {
        [
            rounded(a[0] + s * u[0] + t * v[0]),
            rounded(a[1] + s * u[1] + t * v[1]),
        ]
    };
    let [s0, t0, s1, t1] = bounds;
    // Upstream normally begins on the edge towards the next line (bottom),
    // while the wire's first two points belong to the opposite (top) edge.
    // Positive orientation already starts on top, as with synthetic PageText.
    let (top, bottom) = if det > 0.0 { (t0, t1) } else { (t1, t0) };
    let quad = [
        point(s0, top),
        point(s1, top),
        point(s0, bottom),
        point(s1, bottom),
    ];
    if quad.iter().flatten().any(|value| !value.is_finite()) {
        return Err(invalid());
    }
    Ok(quad)
}

pub fn search_page(
    text: &PageText,
    page: usize,
    query: &str,
    geo: &str,
    revision: u64,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let result = search_page_with_limit(
        text,
        page,
        query,
        geo,
        (revision, MAX_SEARCH_QUADS),
        control,
    )?;
    let mut quads = result["occurrences"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .flat_map(|group| group.as_array().into_iter().flatten().cloned())
        .collect::<Vec<_>>();
    let truncated =
        result["truncated"].as_bool().unwrap_or(false) || quads.len() > MAX_SEARCH_QUADS;
    quads.truncate(MAX_SEARCH_QUADS);
    Ok(json!({"page":page,"geo":geo,"revision":revision,"quads":quads,"truncated":truncated}))
}

/// The same source-preserving matcher with an occurrence budget. Each occurrence
/// retains every line quad, so document totals never count multiline fragments as
/// independent hits. Page-local reads flatten these groups under their old cap.
pub fn search_page_with_limit(
    text: &PageText,
    page: usize,
    query: &str,
    geo: &str,
    budget: (u64, usize),
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let (revision, max_matches) = budget;
    if !(1..=5000).contains(&max_matches) {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "Search output budget is invalid.",
        ));
    }
    validate_query(query)?;
    let text = characters(text, true, control)?;
    let hits = text.find_opts_limited(&search_form(query), false, false, max_matches + 1);
    let truncated = hits.len() > max_matches;
    checkpoint(control)?;
    let mut occurrences = Vec::new();
    for hit in hits.into_iter().take(max_matches) {
        let mut quads = Vec::new();
        let mut start = hit.start;
        while start < hit.end {
            checkpoint(control)?;
            let first = text.glyphs.get(start).ok_or_else(invalid)?;
            let mut end = start.saturating_add(1);
            while end < hit.end {
                let next = text.glyphs.get(end).ok_or_else(invalid)?;
                if text.line_of.get(start) != text.line_of.get(end)
                    || first
                        .direction
                        .iter()
                        .zip(next.direction.iter())
                        .any(|(a, b)| (a - b).abs() > 0.001)
                {
                    break;
                }
                end = end.saturating_add(1);
            }
            let group = text.glyphs.get(start..end).ok_or_else(invalid)?;
            quads.push(search_quad(
                &group.iter().map(|g| g.quad).collect::<Vec<_>>(),
            )?);
            start = end;
        }
        occurrences.push(quads);
    }
    checkpoint(control)?;
    Ok(
        json!({"page":page,"geo":geo,"revision":revision,"occurrences":occurrences,"truncated":truncated}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph(text: &str, x: f32, y: f32, width: f32) -> TextGlyph {
        TextGlyph {
            text: text.into(),
            rect: [x, y, x + width, y + 10.0],
            quad: [[x, y], [x + width, y], [x + width, y + 10.0], [x, y + 10.0]],
            direction: [1.0, 0.0],
        }
    }

    fn page(glyphs: Vec<TextGlyph>, line_of: Vec<u32>, space_before: Vec<bool>) -> PageText {
        PageText {
            glyphs,
            line_of,
            space_before,
        }
    }

    #[test]
    fn selection_retains_unicode_gaps_and_splits_ligatures() {
        let text = page(
            vec![glyph("fi", 0.0, 0.0, 20.0), glyph("İσς😀", 30.0, 0.0, 40.0)],
            vec![0, 0],
            vec![false, true],
        );
        let dto = page_lines(&text, 0, (100.0, 100.0), "geo", None).unwrap();
        let chars = dto["lines"][0]["chars"].as_array().unwrap();
        assert_eq!(
            chars
                .iter()
                .map(|c| c["c"].as_str().unwrap())
                .collect::<String>(),
            "fi İσς😀"
        );
        assert_eq!(chars[0]["bbox"], json!([0.0, 0.0, 10.0, 10.0]));
        assert_eq!(chars[1]["bbox"], json!([10.0, 0.0, 20.0, 10.0]));
        let result = search_page(&text, 0, "i", "geo", 0, None).unwrap();
        assert_eq!(
            result["quads"][0],
            json!([[10.0, 0.0], [20.0, 0.0], [10.0, 10.0], [20.0, 10.0]])
        );
        assert_eq!(result["quads"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn rotated_ligature_subdivision_uses_writing_direction() {
        let glyph = TextGlyph {
            text: "fi".into(),
            rect: [0.0, 0.0, 10.0, 20.0],
            quad: [[10.0, 0.0], [10.0, 20.0], [0.0, 20.0], [0.0, 0.0]],
            direction: [0.0, 1.0],
        };
        let text = page(vec![glyph], vec![0], vec![false]);
        let result = search_page(&text, 0, "i", "geo", 0, None).unwrap();
        assert_eq!(
            result["quads"][0],
            json!([[10.0, 10.0], [10.0, 20.0], [0.0, 10.0], [0.0, 20.0]])
        );
    }

    #[test]
    fn upstream_bottom_first_quads_convert_to_wire_top_first() {
        let mut glyph = glyph("fi", 0.0, 0.0, 20.0);
        glyph.quad = [[0.0, 10.0], [20.0, 10.0], [20.0, 0.0], [0.0, 0.0]];
        let text = page(vec![glyph], vec![0], vec![false]);
        let result = search_page(&text, 0, "i", "geo", 0, None).unwrap();
        assert_eq!(
            result["quads"][0],
            json!([[10.0, 0.0], [20.0, 0.0], [10.0, 10.0], [20.0, 10.0]])
        );
    }

    #[test]
    fn exact_source_is_not_compatibility_normalized_and_cancelled_reads_stop() {
        let text = page(vec![glyph("ﬁİıIσςΣ", 0.0, 0.0, 70.0)], vec![0], vec![false]);
        assert_eq!(
            search_page(&text, 0, "fi", "geo", 0, None).unwrap()["quads"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let raw = page_lines(&text, 0, (100.0, 100.0), "geo", None).unwrap();
        assert_eq!(raw["lines"][0]["chars"][0]["c"], "ﬁ");
        assert_eq!(
            search_page(&text, 0, "i", "geo", 0, None).unwrap()["quads"]
                .as_array()
                .unwrap()
                .len(),
            4
        );
        let control = ExecutionControl::default();
        control.cancel();
        assert_eq!(
            page_lines(&text, 0, (100.0, 100.0), "geo", Some(&control))
                .unwrap_err()
                .code,
            dfv_pdf_protocol::errors::CANCELLED
        );
    }

    #[test]
    fn presentation_ligatures_are_equivalent_only_for_search() {
        for (source, query) in [
            ("ﬀ", "ff"),
            ("ﬁ", "fi"),
            ("ﬂ", "fl"),
            ("ﬃ", "ffi"),
            ("ﬄ", "ffl"),
            ("ﬅ", "st"),
            ("ﬆ", "st"),
        ] {
            let text = page(vec![glyph(source, 0.0, 0.0, 30.0)], vec![0], vec![false]);
            assert_eq!(
                search_page(&text, 0, query, "geo", 0, None).unwrap()["quads"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
            assert_eq!(
                search_page(&text, 0, source, "geo", 0, None).unwrap()["quads"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        let text = page(vec![glyph("①", 0.0, 0.0, 10.0)], vec![0], vec![false]);
        assert!(
            search_page(&text, 0, "1", "geo", 0, None).unwrap()["quads"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn multiline_matches_have_separate_quads_and_sigma_case_folds() {
        let text = page(
            vec![glyph("Σ", 0.0, 0.0, 10.0), glyph("ς", 0.0, 20.0, 10.0)],
            vec![0, 1],
            vec![false, false],
        );
        let result = search_page(&text, 0, "σ σ", "geo", 3, None).unwrap();
        assert_eq!(result["quads"].as_array().unwrap().len(), 2);
        assert_eq!(result["revision"], 3);
        assert_eq!(result["truncated"], false);
    }

    #[test]
    fn bounded_results_and_invalid_inputs_refuse_explicitly() {
        let text = page(
            vec![glyph(&"x".repeat(201), 0.0, 0.0, 201.0)],
            vec![0],
            vec![false],
        );
        let result = search_page(&text, 0, "x", "geo", 0, None).unwrap();
        assert_eq!(result["quads"].as_array().unwrap().len(), 200);
        assert_eq!(result["truncated"], true);
        assert_eq!(
            search_page(&text, 0, " ", "geo", 0, None).unwrap_err().code,
            INVALID_ARGUMENT
        );
        let mut invalid_text = text.clone();
        invalid_text.glyphs[0].quad[0][0] = f32::NAN;
        assert_eq!(
            page_lines(&invalid_text, 0, (100.0, 100.0), "geo", None)
                .unwrap_err()
                .code,
            UNAVAILABLE
        );
        invalid_text.line_of.clear();
        assert_eq!(
            search_page(&invalid_text, 0, "x", "geo", 0, None)
                .unwrap_err()
                .code,
            UNAVAILABLE
        );
        let huge = page(
            vec![glyph(&"x".repeat(MAX_TEXT_CHARS + 1), 0.0, 0.0, 100.0)],
            vec![0],
            vec![false],
        );
        assert_eq!(
            search_page(&huge, 0, "x", "geo", 0, None).unwrap_err().code,
            RESOURCE_LIMIT
        );
    }
}
