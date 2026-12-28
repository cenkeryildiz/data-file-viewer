//! Normalized per-page search index (SEARCH_PROTOCOL §3.3 and §6) and its byte-bounded cache.
//!
//! The normalized string maps every character back to the glyph that drew it, so matches use
//! original glyph geometry and text. Original text is never rewritten.
use crate::text::Join;
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, UNAVAILABLE};
use pdfcraft_render::text::PageText;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use unicode_normalization::char::{decompose_canonical, decompose_compatible, is_combining_mark};

/// Extracted-text/index budget across all sessions (SEARCH_PROTOCOL §3.3): 2.5 million characters.
// shortcut: a longer document is read again by every search, raise or spill when one matters.
pub const INDEX_BUDGET: usize = 64 << 20;

fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn invalid() -> ErrorBody {
    ErrorBody::new(
        UNAVAILABLE,
        "Native text has invalid geometry or line structure.",
    )
    .reason("invalid_text_geometry")
}

/// One source character in comparison form: compatibility forms (ligatures, Arabic presentation
/// forms, full-width letters) expand, whitespace is a plain space, soft hyphens and invisible marks
/// are nothing and canonical decomposition makes precomposed and decomposed text equal. U+0130
/// stays whole so the Turkish-tolerant fold (`İ` = `i`) never leaves a combining dot behind.
fn expand(c: char, out: &mut impl FnMut(char)) {
    match c {
        '\u{fb00}' => "ff".chars().for_each(out),
        '\u{fb01}' => "fi".chars().for_each(out),
        '\u{fb02}' => "fl".chars().for_each(out),
        '\u{fb03}' => "ffi".chars().for_each(out),
        '\u{fb04}' => "ffl".chars().for_each(out),
        '\u{fb05}' | '\u{fb06}' => "st".chars().for_each(out),
        '\u{130}' => out(c),
        '\u{2010}' | '\u{2011}' => out('-'),
        '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}' | '\u{2066}'..='\u{2069}' | '\u{feff}' => {}
        c if c.is_whitespace() => out(' '),
        '\u{fb13}'..='\u{fdff}' | '\u{fe70}'..='\u{fefc}' | '\u{ff01}'..='\u{ffee}' => decompose_compatible(c, out),
        c => decompose_canonical(c, out),
    }
}

/// Appends an expanded character. Spaces collapse, and a decomposed `İ` is composed again (a dot
/// over `i` is nothing), so both spellings match alike. Whether a new entry was added.
fn push(chars: &mut Vec<char>, c: char) -> bool {
    match (c, chars.last_mut()) {
        (' ', None | Some(' ')) | ('\u{307}', Some('i')) => false,
        ('\u{307}', Some(last @ 'I')) => {
            *last = '\u{130}';
            false
        }
        _ => {
            chars.push(c);
            true
        }
    }
}

/// Case folding, one character for one character: `I`, `ı`, `İ`, `i` are one letter and Greek
/// final sigma folds to σ (the outline filter's rule).
fn fold(c: char) -> char {
    match c {
        'I' | 'i' | '\u{130}' | '\u{131}' => 'i',
        '\u{3a3}' | '\u{3c2}' => '\u{3c3}',
        c => c.to_lowercase().next().unwrap_or(c),
    }
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || is_combining_mark(c)
}

/// A normalized query and its options.
pub struct Needle {
    chars: Vec<char>,
    case_sensitive: bool,
    whole_word: bool,
}
impl Needle {
    pub fn new(query: &str, case_sensitive: bool, whole_word: bool) -> Self {
        let mut chars = Vec::with_capacity(query.len());
        for c in query.trim().chars() {
            expand(c, &mut |n| {
                push(&mut chars, n);
            });
        }
        if !case_sensitive {
            chars.iter_mut().for_each(|c| *c = fold(*c));
        }
        Self {
            chars,
            case_sensitive,
            whole_word,
        }
    }

    /// Non-overlapping matches as `start..end` ranges over `hay` (original case, normalized).
    /// A match never starts or ends inside a grapheme cluster, and `whole_word` is checked only
    /// on a side whose edge character is a word character.
    pub fn find(
        &self,
        hay: &[char],
        limit: usize,
        control: Option<&ExecutionControl>,
    ) -> Result<Vec<(usize, usize)>, ErrorBody> {
        self.find_skipping(hay, &[], limit, control)
    }

    /// `find`, where the characters at `optional` (ascending: the hyphens of words broken at line
    /// ends) may be typed or left out.
    fn find_skipping(
        &self,
        hay: &[char],
        optional: &[u32],
        limit: usize,
        control: Option<&ExecutionControl>,
    ) -> Result<Vec<(usize, usize)>, ErrorBody> {
        let n = self.chars.len();
        let mut hits = Vec::new();
        if n == 0 || n > hay.len() || limit == 0 {
            return Ok(hits);
        }
        let folded: Cow<[char]> = if self.case_sensitive {
            Cow::Borrowed(hay)
        } else {
            Cow::Owned(hay.iter().map(|c| fold(*c)).collect())
        };
        let (mut i, mut steps) = (0, 0u32);
        let skip = |j: usize| optional.binary_search(&(j as u32)).is_ok();
        while i + n <= folded.len() {
            steps += 1;
            if steps % 4096 == 0 {
                checkpoint(control)?;
            }
            let (mut end, mut k) = (i, 0);
            while k < n && end < folded.len() {
                if folded[end] == self.chars[k] {
                    k += 1;
                } else if k == 0 || !skip(end) {
                    break;
                }
                end += 1;
            }
            // The neighbours a whole word is judged by, past any hyphen of a broken word.
            let before = || (0..i).rev().find(|j| !skip(*j));
            let after = || (end..hay.len()).find(|j| !skip(*j));
            if k == n
                && !is_combining_mark(hay[i])
                && hay.get(end).is_none_or(|c| !is_combining_mark(*c))
                && (!self.whole_word
                    || ((!word_char(hay[i]) || before().is_none_or(|j| !word_char(hay[j])))
                        && (!word_char(hay[end - 1]) || after().is_none_or(|j| !word_char(hay[j])))))
            {
                hits.push((i, end));
                if hits.len() == limit {
                    break;
                }
                i = end;
            } else {
                i += 1;
            }
        }
        Ok(hits)
    }
}

/// The normalized text of a plain string (an annotation field) with each character's code-point
/// offset in the original.
pub fn normalize_text(text: &str) -> (Vec<char>, Vec<u32>) {
    let (mut chars, mut at) = (Vec::new(), Vec::new());
    for (cp, c) in text.chars().enumerate() {
        expand(c, &mut |n| {
            if push(&mut chars, n) {
                at.push(cp as u32);
            }
        });
    }
    (chars, at)
}

/// A match's displayed quads (one per line), their box, the snippet and the original code-point range.
pub type Located = (Vec<[[f64; 2]; 4]>, [f64; 4], Value, [u32; 2]);

/// What a page keeps for repeated searches: comparison characters with the logical character
/// (`text::characters`) each came from, and the logical text the answer is built from.
pub struct PageIndex {
    chars: Vec<char>,
    owner: Vec<u32>,
    /// Positions in `chars` of the hyphens of words broken at line ends.
    optional: Vec<u32>,
    text: Vec<char>,
    /// Left and right edge of each character.
    x: Vec<[f32; 2]>,
    /// The boxes that are not upright rectangles, by character.
    odd: Vec<(u32, [[f32; 2]; 4])>,
    /// Characters in a row share their upper and lower edge and direction.
    rows: Vec<Row>,
    line: Vec<u32>,
    gap: Vec<bool>,
}
struct Row {
    start: u32,
    y: [f32; 2],
    dir: [f32; 2],
}

impl PageIndex {
    pub fn build(page: &PageText, control: Option<&ExecutionControl>) -> Result<Self, ErrorBody> {
        let page = crate::text::characters(page, false, control)?;
        let count = page.glyphs.len();
        let mut index = Self {
            chars: Vec::with_capacity(count + count / 4),
            owner: Vec::with_capacity(count + count / 4),
            optional: Vec::new(),
            text: Vec::with_capacity(count),
            x: Vec::with_capacity(count),
            odd: Vec::new(),
            rows: Vec::new(),
            line: page.line_of.clone(),
            gap: page.space_before.clone(),
        };
        let mut joins = crate::text::line_joins(&page).into_iter().peekable();
        // A word going on at the start of a line takes no space before it.
        let mut continuing = false;
        for (i, glyph) in page.glyphs.iter().enumerate() {
            if i % 256 == 0 {
                checkpoint(control)?;
            }
            let Some(c) = glyph.text.chars().next() else {
                return Err(invalid());
            };
            let mut space = page.space_before[i];
            if let Some(start) = joins.next_if(|s| s.at == i) {
                continuing = start.join != Join::Space;
                space = !continuing;
                if continuing && index.chars.last() == Some(&' ') {
                    index.chars.pop();
                    index.owner.pop();
                }
                if start.join == Join::Split
                    && index.chars.last() == Some(&'-')
                    && index.owner.last() == Some(&(start.hyphen as u32))
                {
                    index.optional.push(index.chars.len() as u32 - 1);
                }
            }
            continuing &= c.is_whitespace();
            if space && !continuing && push(&mut index.chars, ' ') {
                index.owner.push(i as u32);
            }
            if !continuing {
                expand(c, &mut |n| {
                    if push(&mut index.chars, n) {
                        index.owner.push(i as u32);
                    }
                });
            }
            index.text.push(c);
            let [a, _, c, _] = glyph.quad;
            let (y, dir) = ([a[1], c[1]], glyph.direction);
            if index.rows.last().is_none_or(|r| r.y != y || r.dir != dir) {
                index.rows.push(Row {
                    start: i as u32,
                    y,
                    dir,
                });
            }
            index.x.push([a[0], c[0]]);
            if index.quad(i) != glyph.quad {
                index.odd.push((i as u32, glyph.quad));
            }
        }
        index.chars.shrink_to_fit();
        index.owner.shrink_to_fit();
        index.rows.shrink_to_fit();
        index.odd.shrink_to_fit();
        Ok(index)
    }

    fn row(&self, i: usize) -> &Row {
        &self.rows[self.rows.partition_point(|r| r.start as usize <= i) - 1]
    }
    fn quad(&self, i: usize) -> [[f32; 2]; 4] {
        if let Ok(at) = self.odd.binary_search_by_key(&(i as u32), |o| o.0) {
            return self.odd[at].1;
        }
        let ([l, r], [a, b]) = (self.x[i], self.row(i).y);
        [[l, a], [r, a], [r, b], [l, b]]
    }

    /// Heap bytes held (capacities, as the allocator sees them).
    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.chars.capacity() * 4
            + self.owner.capacity() * 4
            + self.optional.capacity() * 4
            + self.text.capacity() * 4
            + self.odd.capacity() * 36
            + self.x.capacity() * 8
            + self.rows.capacity() * std::mem::size_of::<Row>()
            + self.line.capacity() * 4
            + self.gap.capacity()
    }

    /// Up to `limit` matches as inclusive ranges of logical characters.
    pub fn find(
        &self,
        needle: &Needle,
        limit: usize,
        control: Option<&ExecutionControl>,
    ) -> Result<Vec<(usize, usize)>, ErrorBody> {
        Ok(needle
            .find_skipping(&self.chars, &self.optional, limit, control)?
            .into_iter()
            .map(|(s, e)| (self.owner[s] as usize, self.owner[e - 1] as usize))
            .collect())
    }

    /// The match's characters `start..end`, all on one row, as runs that are unbroken on the page:
    /// a hit across a change of writing direction can skip over letters that are not part of it.
    fn runs(&self, start: usize, end: usize) -> Vec<Vec<[[f32; 2]; 4]>> {
        let (mut a, mut b) = (start, end);
        while a > 0 && self.line[a - 1] == self.line[start] {
            a -= 1;
        }
        while b < self.line.len() && self.line[b] == self.line[start] {
            b += 1;
        }
        if !self.text[a..b].iter().any(|c| crate::text::is_rtl(*c)) {
            return vec![(start..end).map(|g| self.quad(g)).collect()];
        }
        let along = |g: usize| {
            let d = self.row(start).dir;
            self.quad(g).iter().map(|p| p[0] * d[0] + p[1] * d[1]).sum::<f32>() / 4.0
        };
        let mut others: Vec<f32> = (a..start).chain(end..b).map(along).collect();
        others.sort_by(f32::total_cmp);
        let mut hit: Vec<usize> = (start..end).collect();
        hit.sort_by(|x, y| along(*x).total_cmp(&along(*y)));
        let mut runs: Vec<Vec<[[f32; 2]; 4]>> = Vec::new();
        let mut last = f32::NEG_INFINITY;
        for g in hit {
            let at = along(g);
            let next = others.partition_point(|o| *o <= last);
            match runs.last_mut() {
                Some(run) if others.get(next).is_none_or(|o| *o >= at) => run.push(self.quad(g)),
                _ => runs.push(vec![self.quad(g)]),
            }
            last = at;
        }
        runs
    }

    /// The match object's geometry and text for characters `first..=last`: one quad per row.
    pub fn locate(
        &self,
        first: usize,
        last: usize,
        control: Option<&ExecutionControl>,
    ) -> Result<Located, ErrorBody> {
        let mut quads = Vec::new();
        let mut start = first;
        while start <= last {
            checkpoint(control)?;
            let mut end = start + 1;
            while end <= last
                && self.line[start] == self.line[end]
                && self.row(start).dir
                    .iter()
                    .zip(&self.row(end).dir)
                    .all(|(a, b)| (a - b).abs() <= 0.001)
            {
                end += 1;
            }
            for run in self.runs(start, end) {
                quads.push(crate::text::search_quad(&run)?);
            }
            start = end;
        }
        let mut bounds = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for [x, y] in quads.iter().flatten() {
            bounds = [
                bounds[0].min(*x),
                bounds[1].min(*y),
                bounds[2].max(*x),
                bounds[3].max(*y),
            ];
        }
        let range = [first as u32, last as u32 + 1];
        Ok((quads, bounds, self.snippet(first, last), range))
    }

    /// The match's line (a bounded window of it) with the match at UTF-16 offsets.
    fn snippet(&self, first: usize, last: usize) -> Value {
        const SIDE: usize = 40;
        let line = self.line[first];
        let (mut a, mut b) = (first, first + 1);
        while a > 0 && self.line[a - 1] == line && first - a < 200 {
            a -= 1;
        }
        while b < self.line.len() && self.line[b] == line && b - first < 200 {
            b += 1;
        }
        let mut chars: Vec<char> = Vec::new();
        let (mut from, mut to) = (None, None);
        for g in a..b {
            if g > a && self.gap[g] && chars.last().is_some_and(|c| *c != ' ') {
                chars.push(' ');
            }
            if g == first {
                from = Some(chars.len());
            }
            let c = self.text[g];
            chars.push(if c.is_whitespace() { ' ' } else { c });
            if g == last.min(b - 1) {
                to = Some(chars.len());
            }
        }
        let (from, to) = (from.unwrap_or(0), to.unwrap_or(chars.len()));
        let lo = from.saturating_sub(SIDE);
        let hi = (to + SIDE).min(chars.len());
        let units = |s: &[char]| s.iter().map(|c| c.len_utf16()).sum::<usize>();
        json!({"text":chars[lo..hi].iter().collect::<String>(),
            "start":units(&chars[lo..from]),"end":units(&chars[lo..to])})
    }
}

type Key = (String, u64, usize);
struct Entry {
    index: Arc<PageIndex>,
    used: u64,
    bytes: usize,
}
struct Lru {
    map: HashMap<Key, Entry>,
    bytes: usize,
    tick: u64,
    budget: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Process-wide cache of page indexes: bounded by bytes across sessions, least recently used
/// first out. Keys carry the session and its revision, so a changed document is never answered
/// from an older page.
pub struct IndexCache(Mutex<Lru>);
impl IndexCache {
    fn new(budget: usize) -> Self {
        Self(Mutex::new(Lru {
            map: HashMap::new(),
            bytes: 0,
            tick: 0,
            budget,
            hits: 0,
            misses: 0,
            evictions: 0,
        }))
    }
    fn lru(&self) -> std::sync::MutexGuard<'_, Lru> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn get(&self, owner: &str, revision: u64, page: usize) -> Option<Arc<PageIndex>> {
        let mut lru = self.lru();
        lru.tick += 1;
        let tick = lru.tick;
        let found = lru
            .map
            .get_mut(&(owner.to_owned(), revision, page))
            .map(|e| {
                e.used = tick;
                Arc::clone(&e.index)
            });
        if found.is_some() {
            lru.hits += 1;
        } else {
            lru.misses += 1;
        }
        found
    }
    /// Whether a page is kept, without counting as a use of it.
    pub fn holds(&self, owner: &str, revision: u64, page: usize) -> bool {
        self.lru().map.contains_key(&(owner.to_owned(), revision, page))
    }
    pub fn put(&self, owner: &str, revision: u64, page: usize, index: Arc<PageIndex>) {
        let mut lru = self.lru();
        let bytes = index.bytes();
        if bytes > lru.budget {
            return;
        }
        lru.tick += 1;
        let used = lru.tick;
        if let Some(old) = lru.map.insert(
            (owner.to_owned(), revision, page),
            Entry { index, used, bytes },
        ) {
            lru.bytes -= old.bytes;
        }
        lru.bytes += bytes;
        while lru.bytes > lru.budget {
            // Entries number in the hundreds; a scan beats an intrusive list here.
            let Some(oldest) = lru
                .map
                .iter()
                .min_by_key(|(_, e)| e.used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(gone) = lru.map.remove(&oldest) {
                lru.bytes -= gone.bytes;
                lru.evictions += 1;
            }
        }
    }
    /// Drop a session's pages (its document changed or closed).
    pub fn purge(&self, owner: &str) {
        let mut lru = self.lru();
        let mut freed = 0;
        lru.map.retain(|k, e| {
            let keep = k.0 != owner;
            if !keep {
                freed += e.bytes;
            }
            keep
        });
        lru.bytes -= freed;
    }
    #[cfg(test)]
    fn stats(&self) -> Value {
        let lru = self.lru();
        json!({"entries":lru.map.len(),"bytes":lru.bytes,"budget":lru.budget,"hits":lru.hits,
            "misses":lru.misses,"evictions":lru.evictions})
    }
    #[cfg(test)]
    fn with_budget(budget: usize) -> Self {
        Self::new(budget)
    }
}

pub static CACHE: std::sync::LazyLock<IndexCache> =
    std::sync::LazyLock::new(|| IndexCache::new(INDEX_BUDGET));

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_render::text::TextGlyph;

    /// Glyphs 10 pt wide in `lines`; a `|` separates lines, a space is a word gap.
    fn page(lines: &[&str]) -> PageText {
        let mut p = PageText::default();
        for (l, line) in lines.iter().enumerate() {
            let mut x = 0.0f32;
            let mut gap = false;
            for c in line.chars() {
                if c == ' ' {
                    gap = true;
                    x += 5.0;
                    continue;
                }
                let y = 20.0 * l as f32;
                p.glyphs.push(TextGlyph {
                    text: c.to_string(),
                    rect: [x, y, x + 10.0, y + 10.0],
                    quad: [[x, y], [x + 10.0, y], [x + 10.0, y + 10.0], [x, y + 10.0]],
                    direction: [1.0, 0.0],
                });
                p.line_of.push(l as u32);
                p.space_before.push(gap);
                gap = false;
                x += 10.0;
            }
        }
        p
    }
    fn count(lines: &[&str], query: &str, case: bool, word: bool) -> usize {
        PageIndex::build(&page(lines), None)
            .unwrap()
            .find(&Needle::new(query, case, word), 100, None)
            .unwrap()
            .len()
    }
    const PAGE: [&str; 6] = [
        "İstanbul ISTANBUL istanbul ıslak",
        "café cafe\u{301} CAFÉ",
        "\u{fb01}nd the \u{fb01}le",
        "word sword words",
        "an exam-",
        "ple of text",
    ];

    /// The frozen SEARCH_PROTOCOL oracle (tests/fixtures_search.py UNICODE_ORACLE).
    #[test]
    fn unicode_oracle() {
        for (query, case, word, expected) in [
            ("istanbul", false, false, 3),
            ("istanbul", true, false, 1),
            ("islak", false, false, 1),
            ("café", false, false, 3),
            ("cafe\u{301}", false, false, 3),
            ("café", true, false, 2),
            ("find", false, false, 1),
            ("file", false, false, 1),
            ("word", false, true, 1),
            ("word", false, false, 3),
            ("example", false, false, 1),
            ("cafe", false, false, 0),
            ("of text", false, false, 1),
        ] {
            assert_eq!(
                count(&PAGE, query, case, word),
                expected,
                "{query} {case} {word}"
            );
        }
    }

    #[test]
    fn grapheme_edges_word_edges_and_greek_sigma() {
        // `e` is not the base of e + U+0301; a trailing combining mark is part of the word.
        assert_eq!(count(&["cafe\u{301}"], "cafe", false, false), 0);
        assert_eq!(count(&["x\u{301}e"], "e", false, false), 1);
        // A non-word edge needs no boundary: "C++" inside "C++x" still matches whole-word.
        assert_eq!(count(&["C++x"], "c++", false, true), 1);
        assert_eq!(count(&["acme_x acme"], "acme", false, true), 1);
        assert_eq!(count(&["ΟΔΟΣ οδος"], "οδοσ", false, false), 2);
        assert_eq!(count(&["ΣΑΣ"], "σας", false, false), 1);
    }

    #[test]
    fn range_snippet_and_line_quads() {
        let index = PageIndex::build(&page(&PAGE), None).unwrap();
        let hits = index
            .find(&Needle::new("of text", false, false), 5, None)
            .unwrap();
        let (quads, bounds, snippet, range) = index.locate(hits[0].0, hits[0].1, None).unwrap();
        assert_eq!(quads.len(), 1, "a single line");
        assert!(bounds[0] < bounds[2] && bounds[1] < bounds[3]);
        assert_eq!(snippet["text"], "ple of text");
        let (s, e) = (
            snippet["start"].as_u64().unwrap() as usize,
            snippet["end"].as_u64().unwrap() as usize,
        );
        assert_eq!(&"ple of text"[s..e], "of text");
        assert!(range[0] < range[1]);
        // A hyphenated word spans two lines: one match, one quad per line.
        let hits = index
            .find(&Needle::new("example", false, false), 5, None)
            .unwrap();
        let (quads, _, _, _) = index.locate(hits[0].0, hits[0].1, None).unwrap();
        assert_eq!(quads.len(), 2);
    }

    #[test]
    fn boxes_come_back_exactly_upright_or_not() {
        let mut source = page(&PAGE);
        for turned in [false, true] {
            if turned {
                source.glyphs[1].quad[1][1] += 0.25;
            }
            let kept = crate::text::characters(&source, false, None).unwrap();
            let index = PageIndex::build(&source, None).unwrap();
            assert_eq!(index.odd.len(), turned as usize);
            for (i, glyph) in kept.glyphs.iter().enumerate() {
                assert_eq!((index.quad(i), index.row(i).dir), (glyph.quad, glyph.direction));
            }
        }
    }

    #[test]
    fn cache_is_bounded_least_recently_used_and_purged() {
        let index = Arc::new(PageIndex::build(&page(&PAGE), None).unwrap());
        let each = index.bytes();
        let cache = IndexCache::with_budget(each * 3 + each / 2);
        for p in 0..3 {
            cache.put("s", 0, p, index.clone());
        }
        assert!(cache.get("s", 0, 0).is_some(), "touch page 0");
        cache.put("s", 0, 3, index.clone());
        assert!(
            cache.get("s", 0, 1).is_none(),
            "page 1 was the least recently used"
        );
        assert!(cache.get("s", 0, 0).is_some() && cache.get("s", 0, 3).is_some());
        assert!(
            cache.get("s", 1, 0).is_none(),
            "another revision never hits"
        );
        let stats = cache.stats();
        assert!(stats["bytes"].as_u64().unwrap() <= stats["budget"].as_u64().unwrap());
        assert_eq!(stats["evictions"], 1);
        cache.put("t", 0, 0, index.clone());
        cache.purge("s");
        assert_eq!(cache.stats()["entries"], 1);
        let tiny = IndexCache::with_budget(each - 1);
        tiny.put("s", 0, 0, index);
        assert_eq!(
            tiny.stats()["entries"],
            0,
            "an oversized page is not retained"
        );
    }
}
