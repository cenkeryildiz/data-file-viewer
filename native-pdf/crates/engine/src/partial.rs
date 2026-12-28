//! Styling part of one source line (`pdf_style.restyle_range`): the line's single show operator is
//! split at character boundaries and only the selected middle gets the face, colour or simulated
//! bold. Nothing before or after it changes position.
use crate::fallback::{self, refused};
use crate::sim_style::Site;
use dfv_pdf_protocol::errors::ErrorBody;
use pdfcraft_content::num;
use pdfcraft_cos::{Document, Object, PdfString};
use pdfcraft_edit::text::TextLine;
use pdfcraft_fonts::pdf::Metrics;
use pdfcraft_model::Page;

fn unsupported() -> ErrorBody {
    refused(
        "text_style_selection_unsupported",
        "This native style profile styles part of a line only when each character is one plain code of its single text-showing operator.",
    )
}

#[derive(Clone)]
enum Item {
    Code(usize),
    Adjust(Object),
}
/// Stands in `Parts` for a code with no text; a noncharacter, so it is never a real letter.
const OPAQUE: char = '\u{ffff}';
/// One line's characters with their codes, in drawing order, and where each one is drawn.
/// An entry with no bytes owns no code: a space read from a kerning gap, or the later letters of a
/// ligature code (`fi`).
#[derive(Clone)]
pub struct Parts {
    total_advance: f64,
    items: Vec<Item>,
    codes: Vec<(Vec<u8>, char)>,
    /// The kerning number behind each gap-read space, by entry.
    gaps: Vec<(usize, f64)>,
    /// Text-space centre x of each character, and the size the centres were measured at.
    centres: Vec<f64>,
    /// Where each entry starts and ends along the operator (text space).
    spans: Vec<(f64, f64)>,
    size: f64,
}

impl Parts {
    /// `words` reads the line the way the text reader does: a kerning gap over 0.2 em is a space
    /// (pdfTeX draws word gaps as kerns, never as a space glyph) and a ligature code is several
    /// letters. Styling keeps the plain reading (`words = false`).
    pub fn new(
        document: &Document,
        page: &Page,
        line: &TextLine,
        site: &Site,
        words: bool,
    ) -> Result<Self, ErrorBody> {
        match site.font() {
            Some((name, _)) if name == line.font.as_bytes() => {}
            _ => return Err(unsupported()),
        }
        let parts = Self::run(document, page, site, words)?;
        // A line drawn by several operators starts with this one: its text is then a prefix of the line's.
        let text = parts.codes.iter().map(|c| c.1).collect::<String>();
        if if words {
            !line.text.starts_with(&text)
        } else {
            text != line.text
        } {
            return Err(unsupported());
        }
        Ok(parts)
    }

    /// The show operator at `site` read with the font it is drawn in, with no claim about the rest of the line.
    pub fn run(
        document: &Document,
        page: &Page,
        site: &Site,
        words: bool,
    ) -> Result<Self, ErrorBody> {
        let (name, size) = match site.font() {
            Some((name, size)) if *size > 0. => (name, *size),
            _ => return Err(unsupported()),
        };
        let resource = std::str::from_utf8(name).map_err(|_| unsupported())?;
        let font = fallback::font_dict(document, page, resource)?;
        let metrics = Metrics::from_dict(document, &font);
        Self::read(&metrics, size, site.spacing(), site.op(), words)
    }

    /// One show operator read with its font's metrics, size and spacing.
    pub fn read(
        metrics: &Metrics,
        size: f64,
        spacing: (f64, f64, f64),
        operand: &pdfcraft_content::Op,
        words: bool,
    ) -> Result<Self, ErrorBody> {
        Self::read_in(metrics, size, spacing, operand, words, false)
    }

    /// `read`, where with `opaque` a code the font gives no text for is an entry that draws and advances
    /// but has no text (`glyphs` reports it with an empty text). Only the page reader of the paragraph editor
    /// asks for it; the line editors keep refusing such a line, as they must never re-encode a guess.
    pub fn read_in(
        metrics: &Metrics,
        size: f64,
        (tc, tw, th): (f64, f64, f64),
        operand: &pdfcraft_content::Op,
        words: bool,
        opaque: bool,
    ) -> Result<Self, ErrorBody> {
        if size <= 0. {
            return Err(unsupported());
        }
        let strings: Vec<&Object> = match operand.operands.as_slice() {
            [Object::Array(a)] if operand.is("TJ") => a.iter().collect(),
            [s @ Object::String(_)] if operand.is("Tj") => vec![s],
            _ => return Err(unsupported()),
        };
        let (mut items, mut codes, mut centres, mut x) = (vec![], vec![], vec![], 0.);
        let mut gaps = vec![];
        let mut spans: Vec<(f64, f64)> = vec![];
        for object in strings {
            match object {
                Object::String(s) => {
                    let mut at = 0;
                    for (code, len) in metrics.codes(&s.bytes) {
                        let bytes = s.bytes.get(at..at + len).ok_or_else(unsupported)?.to_vec();
                        at += len;
                        let mut text = metrics.decode(&bytes).chars().collect::<Vec<_>>();
                        if text.is_empty() && opaque {
                            text.push(OPAQUE);
                        }
                        if text.is_empty() || (text.len() > 1 && !words) {
                            return Err(unsupported());
                        }
                        let w = (metrics.width(code) * size
                            + tc
                            + if metrics.is_space(code, len) { tw } else { 0. })
                            * th;
                        let n = text.len() as f64;
                        for (k, c) in text.into_iter().enumerate() {
                            spans.push((x + w * k as f64 / n, x + w * (k as f64 + 1.) / n));
                            centres.push(x + w * (k as f64 + 0.5) / n);
                            items.push(Item::Code(codes.len()));
                            codes.push((if k == 0 { bytes.clone() } else { vec![] }, c));
                        }
                        x += w;
                    }
                }
                other => {
                    let adjust = other.as_f64().ok_or_else(unsupported)?;
                    x -= adjust / 1000. * size * th;
                    items.push(Item::Adjust(other.clone()));
                    // Exactly the text reader's rule, including at the start of the run.
                    if words
                        && -adjust / 1000. * size * th > size * 0.2
                        && codes.last().is_none_or(|c: &(Vec<u8>, char)| c.1 != ' ')
                    {
                        centres.push(x);
                        spans.push((x, x));
                        items.push(Item::Code(codes.len()));
                        gaps.push((codes.len(), adjust));
                        codes.push((vec![], ' '));
                    }
                }
            }
        }
        Ok(Self {
            total_advance: x,
            items,
            codes,
            gaps,
            centres,
            spans,
            size,
        })
    }

    /// The glyphs drawn, with their codes, their text (several letters for a ligature) and where each
    /// starts and ends along the operator. Word gaps made by kerning alone are not glyphs.
    pub fn glyphs(&self) -> Vec<(Vec<u8>, String, f64, f64)> {
        let mut out: Vec<(Vec<u8>, String, f64, f64)> = vec![];
        for (i, ((bytes, c), span)) in self.codes.iter().zip(&self.spans).enumerate() {
            if !bytes.is_empty() {
                out.push((bytes.clone(), if *c == OPAQUE { String::new() } else { c.to_string() }, span.0, span.1));
            } else if !self.gaps.iter().any(|g| g.0 == i)
                && let Some(last) = out.last_mut()
            {
                last.1.push(*c);
                last.3 = span.1;
            }
        }
        out
    }

    /// Whether it draws a glyph; a show of adjustments alone, as an emptied row is, draws nothing.
    pub fn draws(&self) -> bool {
        self.codes.iter().any(|c| !c.0.is_empty())
    }

    /// Whether it draws nothing but spaces.
    pub fn spaces(&self) -> bool {
        self.codes.iter().all(|c| c.1.is_whitespace())
    }

    /// How far the whole operator advances, text space.
    pub fn total_advance(&self) -> f64 {
        self.total_advance
    }

    /// Move the measured character centres right, for an operator that carries on from earlier ones.
    pub fn shift(&mut self, dx: f64) {
        self.centres.iter_mut().for_each(|x| *x += dx);
    }

    pub fn blank(&self, site: &Site) -> Result<pdfcraft_content::Op, ErrorBody> {
        let scale = site.spacing().2;
        if !scale.is_finite() || scale <= 0. {
            return Err(unsupported());
        }
        Ok(pdfcraft_content::Op::new(
            "TJ",
            vec![Object::Array(vec![pdfcraft_content::num(
                -self.total_advance * 1000. / (self.size * scale),
            )])],
        ))
    }

    /// How far the operator's own text advances over entries `[lo, hi)`, text space.
    pub fn advance(&self, lo: usize, hi: usize) -> f64 {
        if hi <= lo {
            return 0.;
        }
        self.spans[hi - 1].1 - self.spans[lo].0
    }

    /// Where entries `[lo, hi)` start and end along the operator (text space).
    pub fn bounds(&self, lo: usize, hi: usize) -> (f64, f64) {
        (self.spans[lo].0, self.spans[hi.max(lo + 1) - 1].1)
    }

    /// Whether the show operator has any kerning number between its strings.
    pub fn kerned(&self) -> bool {
        self.items.iter().any(|i| matches!(i, Item::Adjust(_)))
    }

    /// Whether a replacement may start or end before entry `i`: not inside a ligature code.
    pub fn boundary(&self, i: usize) -> bool {
        i == 0
            || i >= self.codes.len()
            || !self.codes[i].0.is_empty()
            || self.gaps.iter().any(|(g, _)| *g == i)
    }

    /// The kerning number of the word gap nearest entry `at`, to reuse for gaps in new text.
    pub fn gap_near(&self, at: usize) -> Option<f64> {
        self.gaps
            .iter()
            .min_by_key(|(g, _)| g.abs_diff(at))
            .map(|(_, n)| *n)
    }

    pub fn len(&self) -> usize {
        self.codes.len()
    }

    /// The operator's text as the line reader sees it (gaps wider than 0.2 em read as spaces).
    pub fn whole_text(&self) -> String {
        self.codes.iter().map(|c| c.1).collect()
    }

    /// The characters whose centres (a third of the size above the baseline) fall inside a
    /// selection rectangle in displayed space: `[lo, hi)`, the way `locate_rects` reads one.
    pub fn select(
        &self,
        document: &Document,
        page: &Page,
        site: &Site,
        rects: &[[f64; 4]],
    ) -> Result<Option<(usize, usize)>, ErrorBody> {
        let (tm, ctm) = (site.tm(), site.ctm());
        let mut found: Option<(usize, usize)> = None;
        for (i, x) in self.centres.iter().enumerate() {
            let (tx, ty) = (x * tm[0] + tm[4], 0.3 * self.size * tm[3] + tm[5]);
            let (ux, uy) = (
                tx * ctm[0] + ty * ctm[2] + ctm[4],
                tx * ctm[1] + ty * ctm[3] + ctm[5],
            );
            let [dx, dy, ..] = crate::overlay::displayed_box(page, document, [ux, uy, ux, uy])?;
            if rects
                .iter()
                .any(|r| r[0] <= dx && dx <= r[2] && r[1] <= dy && dy <= r[3])
            {
                found = Some(found.map_or((i, i + 1), |(lo, _)| (lo, i + 1)));
            }
        }
        Ok(found)
    }

    pub fn text(&self, lo: usize, hi: usize) -> String {
        self.codes[lo..hi].iter().map(|c| c.1).collect()
    }

    /// The TJ operands before, inside and after `[lo, hi)`. A kerning number stays with the
    /// group that follows it, as it moves the matrix before the next characters.
    pub fn split(&self, lo: usize, hi: usize) -> [Vec<Object>; 3] {
        self.cut(lo, hi, false)
    }

    /// `split` for replacing `[lo, hi)` by new text: the kerning number just before `lo` stays in the
    /// head, as the replaced range's own advance does not count it (a space glyph followed by a small kern).
    pub fn split_replace(&self, lo: usize, hi: usize) -> [Vec<Object>; 3] {
        self.cut(lo, hi, true)
    }

    fn cut(&self, lo: usize, hi: usize, kern_to_head: bool) -> [Vec<Object>; 3] {
        let mut groups: [Vec<Object>; 3] = Default::default();
        let mut next = 0;
        for item in &self.items {
            let group = if next < lo || kern_to_head && next == lo && matches!(item, Item::Adjust(_)) {
                0
            } else if next < hi {
                1
            } else {
                2
            };
            match item {
                Item::Code(i) => {
                    next = i + 1;
                    let bytes = self.codes[*i].0.clone();
                    if bytes.is_empty() {
                        continue; // a gap-read space or ligature letter draws nothing of its own
                    }
                    match groups[group].last_mut() {
                        Some(Object::String(s)) => s.bytes.extend(bytes),
                        _ => groups[group].push(Object::String(PdfString { bytes, hex: true })),
                    }
                }
                Item::Adjust(n) => groups[group].push(n.clone()),
            }
        }
        groups
    }
}

pub fn show(items: Vec<Object>) -> Option<pdfcraft_content::Op> {
    items
        .iter()
        .any(|o| matches!(o, Object::String(_)))
        .then(|| pdfcraft_content::Op::new("TJ", vec![Object::Array(items)]))
}
/// Closes up the word spaces of one show operator.
pub struct Spaces {
    pub metrics: Metrics,
    pub size: f64,
    /// Page units per text unit along the line.
    pub scale: f64,
}
impl Spaces {
    /// Takes `kern` (thousandths of an em) out of every word space in `items` and returns how many
    /// there are; with zero it only counts. The last character is left alone: a space there would
    /// not move anything in this show. A space drawn as a kerning number must stay wide enough to
    /// read as one, so narrow ones are not counted.
    pub fn tighten(&self, items: &mut Vec<Object>, kern: f64) -> usize {
        let last = items
            .iter()
            .rposition(|o| matches!(o, Object::String(s) if !s.bytes.is_empty()));
        let (mut out, mut count) = (Vec::with_capacity(items.len()), 0);
        for (i, item) in items.drain(..).enumerate() {
            match item {
                Object::String(s) => {
                    let (mut at, mut from) = (0, 0);
                    for (code, len) in self.metrics.codes(&s.bytes) {
                        at += len;
                        let Some(bytes) = s.bytes.get(at - len..at) else {
                            break;
                        };
                        let space = self.metrics.is_space(code, len)
                            || self.metrics.decode(bytes) == " ";
                        if space && !(last == Some(i) && at >= s.bytes.len()) {
                            count += 1;
                            if kern != 0. {
                                out.push(string(s.bytes[from..at].to_vec()));
                                out.push(pdfcraft_content::num(kern));
                                from = at;
                            }
                        }
                    }
                    if from < s.bytes.len() {
                        out.push(string(s.bytes[from..].to_vec()));
                    }
                }
                other => {
                    let wide = other.as_f64().is_some_and(|v| v < -300.)
                        && last.is_some_and(|l| i < l);
                    count += usize::from(wide);
                    out.push(match other.as_f64().filter(|_| wide && kern != 0.) {
                        Some(v) => pdfcraft_content::num(v + kern),
                        None => other,
                    });
                }
            }
        }
        *items = out;
        count
    }
}

pub fn string(bytes: Vec<u8>) -> Object {
    Object::String(PdfString { bytes, hex: true })
}
pub fn font_op(name: &[u8], size: f64) -> pdfcraft_content::Op {
    pdfcraft_content::Op::new("Tf", vec![Object::Name(name.to_vec()), num(size)])
}

/// `show` for a part that may be only kerning: it still has to move the text matrix.
pub fn show_any(items: Vec<Object>) -> Option<pdfcraft_content::Op> {
    (!items.is_empty()).then(|| pdfcraft_content::Op::new("TJ", vec![Object::Array(items)]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kern_before_replaced_words_stays_in_the_head() {
        let document = Document::new_empty();
        let mut font = pdfcraft_cos::Dict::new();
        font.set(b"Subtype".to_vec(), Object::name("Type1"));
        font.set(b"BaseFont".to_vec(), Object::name("Helvetica"));
        font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        font.set(b"FirstChar".to_vec(), Object::Int(0));
        font.set(b"LastChar".to_vec(), Object::Int(255));
        font.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
        let metrics = Metrics::from_dict(&document, &font);
        let show = |s: &str| Object::String(PdfString { bytes: s.as_bytes().to_vec(), hex: false });
        let op = pdfcraft_content::Op::new("TJ", vec![Object::Array(vec![show("a "), Object::Int(-139), show("bc")])]);
        let parts = Parts::read(&metrics, 10., (0., 0., 1.), &op, true).unwrap();
        let [head, mid, _] = parts.split(2, 4);
        assert_eq!((head.len(), mid.len()), (1, 2));
        let [head, mid, _] = parts.split_replace(2, 4);
        assert_eq!((head.len(), mid.len()), (2, 1));
    }
}
