//! Detected headings (ENG-03): read-only, document-relative layout inference over page text
//! lines, never rewriting bookmarks or source. A port of the Python reference detector
//! (`pdf_navigation.classify_heading_features`, revision 3) over native source text lines.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{
    ErrorBody, INTERNAL, INVALID_ARGUMENT, NOT_FOUND, REFUSED, STALE_REVISION, VERSION_GONE,
};
use pdfcraft_cos::Document;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use unicode_normalization::UnicodeNormalization;

const PAGE_LIMIT: usize = 2000;
const FEATURE_BYTES: usize = 32 << 20;
const CANDIDATE_LIMIT: usize = 10_000;
const TITLE_LIMIT: usize = 2048;
const RESPONSE_BYTES: usize = 512 * 1024;

/// One text line with its typography, in displayed page space (y down).
#[derive(Clone)]
pub struct Line {
    text: String,
    block: usize,
    line: usize,
    bbox: [f64; 4],
    /// Displayed baseline height: runs of one visual line share it whatever their font's ascent.
    base: f64,
    horizontal: bool,
    size: f64,
    bold: bool,
    italic: bool,
    chars: usize,
    parts: Vec<(usize, usize)>,
}
pub struct Features {
    page: usize,
    status: &'static str,
    width: f64,
    height: f64,
    lines: Vec<Line>,
}
impl Features {
    fn bytes(&self) -> usize {
        self.lines.iter().map(|l| l.text.len() + 160).sum::<usize>() + 64
    }
}

/// One page's lines. A page whose text cannot be read is `failed`, not silently empty.
pub fn extract(
    document: &Document,
    page_no: usize,
    control: Option<&ExecutionControl>,
) -> Features {
    let mut out = Features {
        page: page_no,
        status: "failed",
        width: 0.0,
        height: 0.0,
        lines: Vec::new(),
    };
    let read = (|| -> Result<(), ErrorBody> {
        let pages = pdfcraft_model::pages(document);
        let page = pages
            .get(page_no)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let (width, height) = page.display_size(document);
        (out.width, out.height) = (width, height);
        let lines = crate::text_edit::source_lines(document, page_no)?;
        if let Some(c) = control {
            c.check()?;
        }
        let matrix = pdfcraft_content::Matrix(page.view_matrix(document))
            .invert()
            .ok_or_else(|| ErrorBody::new(INTERNAL, "Invalid page transform."))?;
        let shown = |i: usize| {
            let b = matrix.bbox(lines[i].rect);
            [b[0], height - b[3], b[2], height - b[1]]
        };
        // A visual row of runs (the editor's block rows) is one line, as a text layout engine
        // reports it; a failure to group blocks only leaves each run a line of its own.
        let blocks = pdfcraft_edit::text::text_blocks(document, page_no).unwrap_or_default();
        let mut rows: Vec<(usize, usize, Vec<usize>)> = Vec::new();
        let mut covered = HashSet::new();
        for (b, block) in blocks.iter().enumerate() {
            for (n, row) in block.rows.iter().enumerate() {
                covered.extend(row.iter().copied());
                rows.push((b, n, row.clone()));
            }
        }
        for i in (0..lines.len()).filter(|i| !covered.contains(i)) {
            rows.push((blocks.len() + i, 0, vec![i]));
        }
        for (block, line, mut row) in rows {
            row.retain(|i| *i < lines.len() && !lines[*i].text.trim().is_empty());
            row.sort_by(|a, b| shown(*a)[0].total_cmp(&shown(*b)[0]));
            let Some(&lead) = row.iter().max_by_key(|i| {
                (
                    lines[**i]
                        .text
                        .chars()
                        .filter(|c| !c.is_whitespace())
                        .count(),
                    std::cmp::Reverse(**i),
                )
            }) else {
                continue;
            };
            let (mut text, mut bbox, mut end) = (String::new(), shown(row[0]), f64::NEG_INFINITY);
            for i in &row {
                let (piece, at) = (lines[*i].text.trim(), shown(*i));
                if !text.is_empty()
                    && at[0] - end > lines[*i].size * 0.1
                    && !text.ends_with(is_space)
                {
                    text.push(' ');
                }
                text.push_str(piece);
                bbox = union(bbox, at);
                end = at[2];
            }
            let chars = text.chars().filter(|c| !c.is_whitespace()).count();
            let lead = &lines[lead];
            out.lines.push(Line {
                // Lines are wider than tall; a long tall one is rotated text.
                horizontal: chars < 4 || bbox[2] - bbox[0] >= bbox[3] - bbox[1],
                text,
                block,
                line,
                bbox,
                base: height - matrix.apply(lead.baseline()[0], lead.baseline()[1]).1,
                size: lead.size,
                bold: lead.bold || lead.base_font.to_lowercase().contains("bold"),
                italic: lead.italic,
                chars,
                parts: vec![(block, line)],
            });
        }
        Ok(())
    })();
    out.status = match read {
        Ok(()) if out.lines.is_empty() => "empty",
        Ok(()) => "ok",
        Err(_) => {
            out.lines.clear();
            "failed"
        }
    };
    out
}

// ----------------------------------------------------------------- text patterns

fn digits(s: &[char]) -> usize {
    s.iter().take_while(|c| c.is_ascii_digit()).count()
}
fn is_space(c: char) -> bool {
    c.is_whitespace()
}
/// `^(?:\d+(?:\.\d+)*[.)]?|[A-Z](?:\.\d+)+[.)]?|[A-Z][.)])\s+\S`: a section number, then text.
fn numbered(text: &str) -> bool {
    let s: Vec<char> = text.chars().collect();
    let mut i;
    let n = digits(&s);
    if n > 0 {
        i = n;
        while s.get(i) == Some(&'.') && digits(&s[i + 1..]) > 0 {
            i += 1 + digits(&s[i + 1..]);
        }
        if matches!(s.get(i), Some('.' | ')')) {
            i += 1;
        }
    } else if s.first().is_some_and(char::is_ascii_uppercase) {
        i = 1;
        while s.get(i) == Some(&'.') && digits(&s[i + 1..]) > 0 {
            i += 1 + digits(&s[i + 1..]);
        }
        if i > 1 {
            if matches!(s.get(i), Some('.' | ')')) {
                i += 1;
            }
        } else if matches!(s.get(1), Some('.' | ')')) {
            i = 2;
        } else {
            return false;
        }
    } else {
        return false;
    }
    let spaces = s[i..].iter().take_while(|c| is_space(**c)).count();
    spaces > 0 && s.get(i + spaces).is_some()
}
/// `^(?:Chapter|Appendix|Part)\s+\S+$` ignoring case.
fn chapter_label(text: &str) -> bool {
    let lower = text.to_lowercase();
    let Some(rest) = ["chapter", "appendix", "part"]
        .iter()
        .find_map(|w| lower.strip_prefix(w))
    else {
        return false;
    };
    let word = rest.trim_start_matches(is_space);
    word.len() < rest.len() && !word.is_empty() && !word.contains(is_space)
}
/// `^\d+(?:\.\d+)*\.?\s`
fn number_space(text: &str) -> bool {
    let s: Vec<char> = text.chars().collect();
    let mut i = digits(&s);
    if i == 0 {
        return false;
    }
    while s.get(i) == Some(&'.') && digits(&s[i + 1..]) > 0 {
        i += 1 + digits(&s[i + 1..]);
    }
    if s.get(i) == Some(&'.') {
        i += 1;
    }
    s.get(i).is_some_and(|c| is_space(*c))
}
/// `(?:\.\s*){3,}`: three or more dots with only blanks between them; the byte offset of its start.
fn dotted(text: &str) -> Option<usize> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'.' {
            let (mut j, mut dots) = (i, 0);
            while j < b.len() {
                if b[j] == b'.' {
                    dots += 1;
                    j += 1;
                    while text[j..].chars().next().is_some_and(is_space) {
                        j += text[j..].chars().next().map_or(1, char::len_utf8);
                    }
                } else {
                    break;
                }
            }
            if dots >= 3 {
                return Some(i);
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}
fn word_chars(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect()
}
/// The comparison key of a margin line: numbers are one symbol, case and compatibility folded.
fn margin_key(text: &str) -> String {
    let folded: String = text.nfkc().collect::<String>().to_lowercase();
    let mut out = String::new();
    let mut in_number = false;
    for c in folded.chars() {
        if c.is_ascii_digit() {
            if !in_number {
                out.push('#');
            }
            in_number = true;
        } else {
            in_number = false;
            out.push(c);
        }
    }
    out.trim().to_owned()
}
fn page_number_text(text: &str) -> bool {
    !text.is_empty()
        && (text.chars().all(|c| c.is_ascii_digit())
            || text.chars().all(|c| "ivxlcdmIVXLCDM".contains(c)))
}
fn caption(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["figure", "fig.", "table"].iter().any(|w| {
        lower.strip_prefix(w).is_some_and(|r| {
            r.trim_start_matches(is_space)
                .starts_with(|c: char| c.is_ascii_digit())
        })
    })
}
fn date_line(text: &str) -> bool {
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let parts: Vec<&str> = text.split_whitespace().collect();
    parts.len() == 3
        && (1..=2).contains(&parts[0].len())
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && MONTHS.contains(&parts[1].to_lowercase().as_str())
        && parts[2].len() == 4
        && parts[2].chars().all(|c| c.is_ascii_digit())
}
/// `\.{3,}\s*\w+$`
fn trailing_leader(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'.' {
            let mut j = i;
            while j < b.len() && b[j] == b'.' {
                j += 1;
            }
            if j - i >= 3 {
                let rest = text[j..].trim_start_matches(is_space);
                if !rest.is_empty() && rest.chars().all(|c| c.is_alphanumeric() || c == '_') {
                    return true;
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    false
}
fn is_upper(text: &str) -> bool {
    text.chars().any(char::is_uppercase) && !text.chars().any(char::is_lowercase)
}

// ----------------------------------------------------------------- classification

type Style = (i64, bool, bool);
fn style(l: &Line) -> Style {
    ((l.size * 10.0).round() as i64, l.bold, l.italic)
}
fn union(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}
struct Cand {
    line: Line,
    page: usize,
    evidence: Vec<&'static str>,
}
fn merge(into: &mut Line, ln: &Line) {
    into.text.push(' ');
    into.text.push_str(&ln.text);
    into.bbox = union(into.bbox, ln.bbox);
    into.parts.extend(ln.parts.iter().copied());
}

pub struct Outline {
    pub items: Vec<Value>,
    pub reason: Option<&'static str>,
    pub truncated: bool,
}

/// Conservative document-relative layout inference, independent of producers.
pub fn classify(features: &[Features], geo_of: &dyn Fn(usize) -> String) -> Outline {
    let mut counts: Vec<(i64, usize)> = Vec::new();
    let mut margins: HashMap<String, HashSet<usize>> = HashMap::new();
    let mut pages: Vec<(&Features, Vec<Line>)> = Vec::new();
    for f in features {
        let mut raw: Vec<&Line> = f.lines.iter().collect();
        raw.sort_by(|a, b| {
            let (ay, by) = ((a.base * 10.0).round(), (b.base * 10.0).round());
            ay.total_cmp(&by).then(a.bbox[0].total_cmp(&b.bbox[0]))
        });
        let mut lines: Vec<Line> = Vec::new();
        // Number and title boxes on one baseline join; a large gap keeps columns apart.
        for ln in raw {
            if let Some(prev) = lines.last_mut() {
                let gap = ln.bbox[0] - prev.bbox[2];
                if (prev.base - ln.base).abs() < 1.0
                    && style(prev) == style(ln)
                    && (-0.2..3.0 * ln.size).contains(&gap)
                {
                    merge(prev, ln);
                    prev.chars += ln.chars;
                    continue;
                }
            }
            lines.push(ln.clone());
        }
        for ln in &lines {
            let key = (ln.size * 10.0).round() as i64;
            match counts.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 += ln.chars,
                None => counts.push((key, ln.chars)),
            }
            if ln.bbox[1] < f.height * 0.09 || ln.bbox[3] > f.height * 0.92 {
                margins
                    .entry(margin_key(&ln.text))
                    .or_default()
                    .insert(f.page);
            }
        }
        pages.push((f, lines));
    }
    // The most common size by characters; the first seen wins a tie.
    let body = counts
        .iter()
        .fold(None::<&(i64, usize)>, |best, c| match best {
            Some(b) if b.1 >= c.1 => Some(b),
            _ => Some(c),
        })
        .map_or(12.0, |(k, _)| *k as f64 / 10.0);
    let recurring: HashSet<&String> = margins
        .iter()
        .filter(|(_, ps)| {
            features.len() >= 3 && ps.len() >= 3.max((features.len() as f64 * 0.5).ceil() as usize)
        })
        .map(|(k, _)| k)
        .collect();
    let mut candidates: Vec<Cand> = Vec::new();
    let mut contents_keys: HashSet<String> = HashSet::new();
    for (f, lines) in &pages {
        let mut pending: Vec<Cand> = Vec::new();
        let mut by_block: HashMap<usize, usize> = HashMap::new();
        for (idx, ln) in lines.iter().enumerate() {
            let (text, box_) = (ln.text.as_str(), ln.bbox);
            let mut evidence: Vec<&'static str> = Vec::new();
            let page_number = lines.iter().any(|o| {
                page_number_text(&o.text)
                    && (o.bbox[1] - box_[1]).abs() < 1.0
                    && o.bbox[0] > box_[2] + 20.0
            });
            let dots = dotted(text);
            if page_number || dots.is_some() {
                let head = dots.map_or(text, |d| &text[..d]);
                contents_keys.insert(word_chars(&head.to_lowercase()));
                evidence.push("contents_entry");
            }
            let margin = box_[1] < f.height * 0.09 || box_[3] > f.height * 0.92;
            if margin && recurring.contains(&margin_key(text)) {
                evidence.push("running_header");
            }
            if caption(text) {
                evidence.push("caption");
            }
            if date_line(text) {
                evidence.push("date_line");
            }
            if text.contains(['=', '∫', 'Σ', '≤', '≥']) {
                evidence.push("equation");
            }
            if text.starts_with(['•', '●', '▪', '–']) && text.chars().nth(1).is_some_and(is_space)
                || trailing_leader(text)
            {
                evidence.push("list_or_contents_entry");
            }
            // Modifier letters (subscript t) are not words.
            let letter = |c: char| {
                c.is_alphabetic() && !matches!(c, '\u{2090}'..='\u{209c}' | '\u{1d2c}'..='\u{1d6a}')
            };
            if !text.chars().any(letter) || !ln.horizontal {
                evidence.push("non_heading_text");
            }
            if !evidence.is_empty() {
                continue;
            }
            let is_numbered = numbered(text);
            // A wrapped title's continuation need not qualify alone; join it before thresholds.
            if let Some(last) = pending.len().checked_sub(1) {
                let at = by_block.get(&ln.block).copied().unwrap_or(last);
                let prev = &pending[at].line;
                let gap = box_[1] - prev.bbox[3];
                let chapter = chapter_label(&prev.text);
                let tail = prev.parts.last().copied().unwrap_or_default();
                let same_block = tail.0 == ln.block && tail.1 + 1 == ln.line;
                let adjacent = idx > 0 && lines[idx - 1].parts.last() == prev.parts.last();
                let near = (box_[0] - prev.bbox[0]).abs() < ln.size * 3.0;
                let wrapped = (same_block || adjacent)
                    && style(prev) == style(ln)
                    && (-ln.size * 0.3..=ln.size * 0.8).contains(&gap)
                    && near;
                let chapter_title =
                    chapter && ln.size >= prev.size && (0.0..70.0).contains(&gap) && near;
                if (wrapped || chapter_title) && !is_numbered {
                    let prev = &mut pending[at].line;
                    merge(prev, ln);
                    by_block.insert(ln.block, at);
                    if chapter_title {
                        (prev.size, prev.bold, prev.italic) = (ln.size, ln.bold, ln.italic);
                    }
                    continue;
                }
            }
            if ln.size > body * 1.06 {
                evidence.push("relative_size");
            }
            if ln.bold {
                evidence.push("style_contrast");
            }
            if is_numbered {
                evidence.push("section_number");
            }
            if chapter_label(text) {
                evidence.push("chapter_label");
            }
            // Separation is measured in the same column, not against an adjacent one.
            let bottom = lines[..idx]
                .iter()
                .filter(|p| {
                    p.bbox[3] <= box_[1] + 1.0 && p.bbox[0] < box_[2] && p.bbox[2] > box_[0]
                })
                .map(|p| p.bbox[3])
                .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.max(v))))
                .unwrap_or(box_[1] - 30.0);
            if box_[1] - bottom > body * 0.55 {
                evidence.push("separation");
            }
            let section = evidence.contains(&"section_number");
            if (ln.size < body * 0.98 && !section)
                || (ln.size <= body * 1.06 && (text.contains(':') || text.ends_with('-')))
            {
                continue;
            }
            if is_upper(text) && ln.size <= body * 1.06 && !is_numbered {
                continue;
            }
            // Paragraph continuations and bold inline spans are not headings for whitespace alone.
            if evidence.len() < 2
                || !["relative_size", "style_contrast", "chapter_label"]
                    .iter()
                    .any(|e| evidence.contains(e))
                || (text.ends_with(['.', ';']) && !section)
            {
                continue;
            }
            // A second pass over the still-pending title, with the narrower candidate gap.
            if let Some(prev) = pending.last_mut().map(|c| &mut c.line) {
                let gap = box_[1] - prev.bbox[3];
                if ((style(prev) == style(ln)
                    && (-ln.size * 0.3..=ln.size * 0.6).contains(&gap)
                    && (box_[0] - prev.bbox[0]).abs() < ln.size * 3.0)
                    || (chapter_label(&prev.text)
                        && ln.size > prev.size
                        && (0.0..70.0).contains(&gap)))
                    && !is_numbered
                {
                    merge(prev, ln);
                    continue;
                }
            }
            pending.push(Cand {
                line: ln.clone(),
                page: f.page,
                evidence,
            });
            by_block.insert(ln.block, pending.len() - 1);
        }
        // Reading order: full-width headings first, then each of two substantial columns.
        let mut starts: Vec<(i64, usize)> = Vec::new();
        for l in lines
            .iter()
            .filter(|l| l.size <= body * 1.05 && l.chars > 20)
        {
            let key = ((l.bbox[0] / 20.0).round_ties_even() * 20.0) as i64;
            match starts.iter_mut().find(|(k, _)| *k == key) {
                Some(s) => s.1 += 1,
                None => starts.push((key, 1)),
            }
        }
        let mut columns: Vec<i64> = starts
            .iter()
            .filter(|(_, n)| *n >= 10)
            .map(|(x, _)| *x)
            .collect();
        columns.sort_unstable();
        if columns.len() == 2 && (columns[1] - columns[0]) as f64 > f.width * 0.3 {
            let split = (columns[0] + columns[1]) as f64 / 2.0;
            let right_top = lines
                .iter()
                .filter(|l| l.bbox[0] > split)
                .map(|l| l.bbox[1])
                .fold(None, |m: Option<f64>, v| Some(m.map_or(v, |m| m.min(v))))
                .unwrap_or(0.0);
            pending.sort_by(|a, b| {
                let k = |c: &Cand| {
                    if c.line.bbox[1] < right_top {
                        -1
                    } else {
                        i32::from(c.line.bbox[0] > split)
                    }
                };
                k(a).cmp(&k(b))
                    .then(a.line.bbox[1].total_cmp(&b.line.bbox[1]))
            });
        }
        candidates.extend(pending);
    }
    // Recheck paragraph endings on the complete joined title.
    candidates.retain(|c| {
        !c.line.text.ends_with(['.', ';'])
            || numbered(&c.line.text)
            || c.evidence.contains(&"chapter_label")
    });
    let mut occurrences: HashMap<Style, usize> = HashMap::new();
    for c in &candidates {
        *occurrences.entry(style(&c.line)).or_default() += 1;
    }
    let established: HashSet<Style> = candidates
        .iter()
        .filter(|c| numbered(&c.line.text) || c.page > 0)
        .map(|c| style(&c.line))
        .collect();
    let first_width = features
        .iter()
        .find(|f| f.page == 0)
        .map_or(0.0, |f| f.width);
    candidates.retain(|c| {
        let l = &c.line;
        let (st, once) = (style(l), occurrences[&style(l)] < 2);
        let centred_title = c.page == 0
            && !numbered(&l.text)
            && !established.contains(&st)
            && !c.evidence.contains(&"chapter_label")
            && l.size > body * 1.4
            && ((l.bbox[0] + l.bbox[2]) / 2.0 - first_width / 2.0).abs() < first_width * 0.1
            && once;
        let cover_text = c.page == 0
            && !l.bold
            && !number_space(&l.text)
            && !established.contains(&st)
            && once
            && l.size > body * 1.06;
        !(centred_title || cover_text)
    });
    let mut sizes: Vec<i64> = candidates.iter().map(|c| style(&c.line).0).collect();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    sizes.dedup();
    let depth = |text: &str| {
        text.split_whitespace()
            .next()
            .map_or(0, |t| t.trim_end_matches('.').matches('.').count())
            + 1
    };
    let mut levels: HashMap<Style, Vec<usize>> = HashMap::new();
    for c in &candidates {
        if numbered(&c.line.text) {
            levels
                .entry(style(&c.line))
                .or_default()
                .push(depth(&c.line.text));
        }
        if c.evidence.contains(&"chapter_label") {
            levels.entry(style(&c.line)).or_default().push(1);
        }
    }
    let mut items: Vec<Value> = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new(); // (level, item index)
    for c in candidates.iter().take(CANDIDATE_LIMIT) {
        let l = &c.line;
        let st = style(l);
        let (is_numbered, labelled) = (numbered(&l.text), c.evidence.contains(&"chapter_label"));
        let known = levels.get(&st).filter(|v| !v.is_empty());
        let level = if is_numbered {
            depth(&l.text)
        } else if labelled {
            1
        } else if let Some(v) = known {
            *v.iter().min().unwrap_or(&1)
        } else {
            6.min(sizes.iter().position(|s| *s == st.0).unwrap_or(0) + 1)
        };
        let ambiguous = !is_numbered
            && !labelled
            && known.is_some_and(|v| v.iter().collect::<HashSet<_>>().len() > 1);
        if !ambiguous {
            while stack.last().is_some_and(|s| s.0 >= level) {
                stack.pop();
            }
        }
        let mut evidence: Vec<&str> = c.evidence.clone();
        let mut item = json!({
            "id":format!("o{}", items.len()),
            "parent_id": if ambiguous { None } else { stack.last().map(|s| format!("o{}", s.1)) },
            "level":level,"title":l.text.chars().take(TITLE_LIMIT).collect::<String>(),
            "source":"inferred","confidence":"likely","group":"main",
            "lines":l.parts.iter().map(|(b,n)| json!([b,n])).collect::<Vec<_>>(),
            "dest":{"page":c.page,"point":[l.bbox[0],l.bbox[1]],"bbox":l.bbox,"geo":geo_of(c.page)},
        });
        if ambiguous {
            item["group"] = json!("review");
            item["confidence"] = json!("uncertain");
            item["reason"] = json!("hierarchy_ambiguous");
        }
        if l.text.chars().count() > TITLE_LIMIT {
            item["limits"] = json!(["title_length_limit"]);
            item["reason"] = json!("title_length_limit");
            item["dest"] = Value::Null;
        }
        if contents_keys.contains(&word_chars(&l.text.to_lowercase())) {
            item["source"] = json!("contents");
            evidence.push("contents_match");
        }
        item["evidence"] = json!(evidence);
        items.push(item);
        if !ambiguous {
            stack.push((level, items.len() - 1));
        }
    }
    Outline {
        items,
        reason: (candidates.len() > CANDIDATE_LIMIT).then_some("candidate_limit"),
        truncated: candidates.len() > CANDIDATE_LIMIT,
    }
}

// ----------------------------------------------------------------- the analysis job

struct Job {
    id: String,
    generation: u64,
    revision: u64,
    layout: String,
    status: &'static str,
    pages_total: usize,
    features: Vec<Features>,
    scanned: usize,
    feature_bytes: usize,
    items: Vec<Value>,
    truncated: bool,
    reason: Option<&'static str>,
    max_page_ms: f64,
}
impl Job {
    fn header(&self) -> Value {
        let count = |g: &str| self.items.iter().filter(|i| i["group"] == g).count();
        json!({"analysis_id":self.id,"generation":self.generation,"status":self.status,
            "revision":self.revision,"layout":self.layout,"pages_total":self.pages_total,
            "pages_scanned":self.scanned,"truncated":self.truncated,"reason":self.reason,
            "timing":{"max_page_ms":self.max_page_ms},
            "counts":{"main":count("main"),"review":count("review")},
            "complete":self.status=="complete"})
    }
}

#[derive(Clone, Default)]
pub struct OutlineJobs {
    job: Arc<Mutex<Option<Job>>>,
}
impl OutlineJobs {
    fn lock(&self) -> Result<MutexGuard<'_, Option<Job>>, ErrorBody> {
        self.job
            .lock()
            .map_err(|_| ErrorBody::new(INTERNAL, "Outline analysis state is unavailable."))
    }
    fn stale(job: &mut Job) {
        if job.status != "stale" {
            job.generation += 1;
        }
        job.status = "stale";
        job.reason = Some("document_changed");
        job.items.clear();
        job.features.clear();
    }
    pub fn start(
        &self,
        revision: u64,
        layout: &str,
        pages_total: usize,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        if let Some(e) = params.get("expected_revision")
            && e.as_u64().is_none()
        {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "Invalid expected revision.",
            ));
        }
        if params
            .get("expected_revision")
            .and_then(Value::as_u64)
            .is_some_and(|e| e != revision)
        {
            return Err(ErrorBody::new(
                STALE_REVISION,
                "The document changed before analysis started.",
            ));
        }
        let mut slot = self.lock()?;
        if let Some(job) = slot.as_mut() {
            if job.revision != revision || job.layout != layout {
                Self::stale(job);
            } else if ["running", "complete", "partial"].contains(&job.status) {
                let mut header = job.header();
                header["reused"] = json!(true);
                return Ok(header);
            }
        }
        let mut identity = [0_u8; 16];
        getrandom::fill(&mut identity)
            .map_err(|_| ErrorBody::new(INTERNAL, "Cannot allocate an analysis identity."))?;
        let job = Job {
            id: identity.iter().map(|b| format!("{b:02x}")).collect(),
            generation: 1,
            revision,
            layout: layout.into(),
            status: if pages_total == 0 {
                "complete"
            } else {
                "running"
            },
            pages_total,
            features: Vec::new(),
            scanned: 0,
            feature_bytes: 0,
            items: Vec::new(),
            truncated: false,
            reason: None,
            max_page_ms: 0.0,
        };
        let mut header = job.header();
        header["reused"] = json!(false);
        *slot = Some(job);
        Ok(header)
    }
    /// Progress of a running analysis, answered without the engine lane: a read there interrupts the
    /// page being measured, and one slower than the reads would never finish. Else `None`.
    pub(crate) fn progress(&self, params: &Map<String, Value>) -> Option<Result<Value, ErrorBody>> {
        let (revision, layout) = {
            let slot = self.lock().ok()?;
            let job = slot.as_ref().filter(|j| {
                j.status == "running" && params.get("analysis_id").and_then(Value::as_str) == Some(&j.id)
            })?;
            (job.revision, job.layout.clone())
        };
        Some(self.read(revision, &layout, params))
    }
    fn find<'a>(
        slot: &'a mut Option<Job>,
        revision: u64,
        layout: &str,
        params: &Map<String, Value>,
    ) -> Result<&'a mut Job, ErrorBody> {
        let id = params
            .get("analysis_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 128)
            .ok_or_else(|| {
                ErrorBody::new(INVALID_ARGUMENT, "Invalid outline analysis identifier.")
            })?;
        let job = slot
            .as_mut()
            .filter(|j| j.id == id)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "Outline analysis not found."))?;
        if job.revision != revision || job.layout != layout {
            Self::stale(job);
        }
        Ok(job)
    }
    pub fn read(
        &self,
        revision: u64,
        layout: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let number = |name: &str, default: usize| match params.get(name) {
            None => Ok(default),
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, format!("Invalid `{name}`."))),
        };
        let (cursor, limit) = (number("cursor", 0)?, number("limit", 200)?);
        if !(1..=200).contains(&limit) {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "`limit` must be between 1 and 200.",
            ));
        }
        let mut slot = self.lock()?;
        let job = Self::find(&mut slot, revision, layout, params)?;
        if let Some(g) = params.get("generation") {
            let g = g
                .as_u64()
                .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Invalid `generation`."))?;
            if g != job.generation {
                return Err(
                    ErrorBody::new(VERSION_GONE, "The analysis generation changed.")
                        .reason("generation_changed")
                        .detail("generation", json!(job.generation)),
                );
            }
        }
        if cursor > job.items.len() {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "`cursor` is past the items.",
            ));
        }
        let (mut end, mut bytes) = (cursor, 0);
        while end < job.items.len() && end - cursor < limit {
            bytes += job.items[end].to_string().len();
            if bytes > RESPONSE_BYTES && end > cursor {
                break;
            }
            end += 1;
        }
        let mut out = job.header();
        out["items"] = Value::Array(job.items[cursor..end].to_vec());
        out["limit"] = json!(limit);
        out["next_cursor"] = if end < job.items.len() {
            json!(end)
        } else {
            Value::Null
        };
        Ok(out)
    }
    pub fn cancel(
        &self,
        revision: u64,
        layout: &str,
        params: &Map<String, Value>,
    ) -> Result<Value, ErrorBody> {
        let mut slot = self.lock()?;
        let job = Self::find(&mut slot, revision, layout, params)?;
        let already = job.status != "running";
        if !already {
            job.status = "cancelled";
            job.features.clear();
        }
        let mut out = job.header();
        out["already"] = json!(already);
        Ok(out)
    }
    /// A change was committed: the analysis measured the replaced state.
    pub fn advance(&self) {
        if let Ok(mut slot) = self.job.lock()
            && let Some(job) = slot.as_mut()
        {
            Self::stale(job);
        }
    }
    pub fn pending(&self) -> bool {
        self.job
            .lock()
            .is_ok_and(|s| s.as_ref().is_some_and(|j| j.status == "running"))
    }

    pub(crate) fn search_page(&self, revision: u64, page: usize) -> Result<Vec<Value>, ErrorBody> {
        let slot = self.lock()?;
        let job = slot.as_ref().filter(|j| j.revision == revision && j.status == "complete")
            .ok_or_else(|| ErrorBody::new(REFUSED, "Heading detection did not finish. Search text or try headings again.")
                .reason("heading_search_incomplete"))?;
        Ok(job.items.iter().filter(|item| item["dest"]["page"].as_u64() == Some(page as u64))
            .map(|item| json!({"title":item["title"],"rect":item["dest"]["bbox"],"id":item["id"]})).collect())
    }
    /// One page of features on the engine lane; the last page classifies and publishes.
    pub fn step(
        &self,
        document: &Document,
        geo_of: &dyn Fn(usize) -> String,
        control: Option<&ExecutionControl>,
    ) -> Result<bool, ErrorBody> {
        let (id, page) = {
            let slot = self.lock()?;
            match slot.as_ref().filter(|j| j.status == "running") {
                Some(j) => (j.id.clone(), j.features.len()),
                None => return Ok(false),
            }
        };
        let began = Instant::now();
        let features = extract(document, page, control);
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if let Some(c) = control {
            c.check()?;
        }
        let mut slot = self.lock()?;
        let Some(job) = slot
            .as_mut()
            .filter(|j| j.id == id && j.status == "running" && j.features.len() == page)
        else {
            return Ok(false);
        };
        job.max_page_ms = job.max_page_ms.max(ms);
        let ceiling = job.pages_total.min(PAGE_LIMIT);
        if job.feature_bytes + features.bytes() > FEATURE_BYTES {
            job.truncated = true;
            job.reason = Some("feature_limit");
        } else {
            job.feature_bytes += features.bytes();
            job.features.push(features);
            job.scanned += 1;
        }
        if job.truncated || job.features.len() >= ceiling {
            let result = classify(&job.features, geo_of);
            job.items = result.items;
            job.truncated |= result.truncated | (job.pages_total > ceiling);
            job.reason = job
                .reason
                .or(result.reason)
                .or((job.pages_total > ceiling).then_some("page_limit"));
            let failed = job.features.iter().any(|f| f.status == "failed");
            if failed {
                job.reason = job.reason.or(Some("page_extraction_failed"));
            }
            job.status = if job.truncated || failed {
                "partial"
            } else {
                "complete"
            };
            job.features = Vec::new();
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, y: f64, size: f64, bold: bool, block: usize, row: usize) -> Line {
        Line {
            text: text.into(),
            block,
            line: row,
            bbox: [72.0, y, 72.0 + 6.0 * text.len() as f64, y + size],
            base: y + size,
            horizontal: true,
            size,
            bold,
            italic: false,
            chars: text.chars().filter(|c| !c.is_whitespace()).count(),
            parts: vec![(block, row)],
        }
    }
    fn page(n: usize, lines: Vec<Line>) -> Features {
        Features {
            page: n,
            status: "ok",
            width: 595.0,
            height: 842.0,
            lines,
        }
    }

    #[test]
    fn patterns_match_the_reference_regexes() {
        for t in [
            "1 Intro",
            "2.1. Aims",
            "3) Scope",
            "A.1 Data",
            "B) Notes",
            "12.3.4 x",
        ] {
            assert!(numbered(t), "{t}");
        }
        for t in [
            "A Comparison",
            "1",
            "1.x Foo",
            "Chapter 1",
            "2020",
            "a) low",
        ] {
            assert!(!numbered(t), "{t}");
        }
        assert!(
            chapter_label("Chapter 3")
                && chapter_label("APPENDIX B")
                && !chapter_label("Chapter 3 Intro")
        );
        assert!(number_space("4.2. Text") && !number_space("4.2Text"));
        assert_eq!(
            dotted("Intro . . . 4").map(|i| &"Intro . . . 4"[..i]),
            Some("Intro ")
        );
        assert!(
            dotted("a..b").is_none()
                && trailing_leader("Intro .... 12")
                && !trailing_leader("Intro .... a b")
        );
        assert!(caption("Figure 3: x") && caption("Table  2") && !caption("Figures"));
        assert!(date_line("3 March 2024") && !date_line("March 2024"));
        assert_eq!(margin_key("Page 12 of 40"), "page # of #");
    }

    #[test]
    fn numbered_headings_nest_and_body_text_is_ignored() {
        let body = "Ordinary body text with several words on this line of the paragraph";
        let mut pages = Vec::new();
        for p in 0..3 {
            let mut lines = vec![
                line(&format!("{} Main section", p + 1), 100.0, 16.0, true, 1, 0),
                line(body, 130.0, 11.0, false, 2, 0),
                line(body, 144.0, 11.0, false, 2, 1),
                line(
                    &format!("{}.1 Smaller heading", p + 1),
                    200.0,
                    12.5,
                    true,
                    3,
                    0,
                ),
                line(body, 230.0, 11.0, false, 4, 0),
                line(body, 244.0, 11.0, false, 4, 1),
            ];
            lines.push(line("Figure 1: Bold caption", 300.0, 10.0, true, 5, 0));
            pages.push(page(p, lines));
        }
        let out = classify(&pages, &|p| format!("g{p}"));
        let titles: Vec<_> = out
            .items
            .iter()
            .map(|i| (i["title"].as_str().unwrap(), i["level"].as_u64().unwrap()))
            .collect();
        assert_eq!(titles.len(), 6, "{titles:?}");
        assert_eq!(titles[0], ("1 Main section", 1));
        assert_eq!(titles[1], ("1.1 Smaller heading", 2));
        assert_eq!(out.items[1]["parent_id"], "o0");
        assert_eq!(out.items[2]["parent_id"], Value::Null);
        assert_eq!(out.items[0]["dest"]["geo"], "g0");
    }
}
