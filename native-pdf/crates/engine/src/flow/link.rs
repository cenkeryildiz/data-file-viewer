//! A paragraph that goes on across pages: each page's column record keeps its part's link (an id, the order and a
//! digest of the part's letters, never the text). A link counts only while every part still reads as recorded on
//! neighbouring pages; anything else is ignored and each part is an ordinary paragraph again.
use super::*;

const MAX_PARTS: u8 = 4;

#[derive(Clone, PartialEq)]
pub(crate) struct Link {
    pub id: String,
    pub part: u8,
    pub of: u8,
    pub leading: f64,
    /// Digest of the part's letters.
    pub text: String,
}
impl Link {
    pub(super) fn json(&self) -> Value {
        json!([self.id, self.part, self.of, self.leading, self.text])
    }
    pub(super) fn parse(v: &Value) -> Option<Self> {
        let small = |v: &Value| v.as_u64().and_then(|n| u8::try_from(n).ok());
        let link = Self {
            id: v[0].as_str().filter(|s| s.len() == 16)?.to_owned(),
            part: small(&v[1])?,
            of: small(&v[2])?,
            leading: v[3].as_f64().filter(|l| *l > 0.)?,
            text: v[4].as_str().filter(|s| s.len() == 64)?.to_owned(),
        };
        (link.of >= 2 && link.of <= MAX_PARTS && link.part < link.of).then_some(link)
    }
}

/// One row as it will stand on a page.
pub(crate) struct Row(Placed, Option<[f64; 2]>);
impl Row {
    pub(crate) fn y(&self) -> f64 {
        self.0.y
    }
    pub(crate) fn at(&self, y: f64) -> Row {
        Row(Placed { y, units: self.0.units.clone(), lead: 0 }, None)
    }
    /// Left end, baseline and right end, as the column record keeps them.
    pub(crate) fn shape(&self) -> [f64; 3] {
        // A row left as the page has it keeps the ends it was read with, blanks included.
        if let Some([left, right]) = self.1 {
            return [left, self.0.y, right];
        }
        let end = self.0.units.iter().map(|(u, x)| x + u.width()).fold(f64::MIN, f64::max);
        [self.0.units.first().map_or(0., |u| u.1), self.0.y, end]
    }
    pub(crate) fn letters(&self) -> String {
        self.0.units.iter().flat_map(|(u, _)| u.text().chars().collect::<Vec<_>>()).filter(|c| !c.is_whitespace()).collect()
    }
    /// How far its ink reaches above the baseline.
    pub(crate) fn ascent(&self) -> f64 {
        self.0.units.iter().flat_map(|(u, _)| &u.glyphs).filter(|g| !g.blank()).map(|g| g.rect()[3] - g.y).fold(0., f64::max)
    }
}

pub(crate) fn digest_of(rows: &[Row]) -> String {
    crate::verify::digest(rows.iter().map(Row::letters).collect::<String>().as_bytes())
}
/// The breaks inside words that rows set one under the other leave, for the next reading of the pages.
fn splits_of(rows: &[Row]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for pair in rows.windows(2) {
        let [a, b] = [&pair[0].0.units, &pair[1].0.units];
        if !b.first().is_some_and(|u| u.0.glued && !u.0.compound) {
            continue;
        }
        let from = a.iter().rposition(|u| !u.0.glued).unwrap_or(0);
        let head = a[from..].iter().map(|u| u.0.text()).collect::<String>();
        let more = b.iter().skip(1).take_while(|u| u.0.glued).count();
        let tail = b[..=more].iter().map(|u| u.0.text()).collect::<String>();
        out.insert(split_key(head.strip_suffix(HYPHENS).unwrap_or(&head), tail.strip_suffix(HYPHENS).unwrap_or(&tail)));
    }
    out
}

/// Drops the record of the rows standing at `gone`, then records `rows` (empty: none) with `link`.
pub(crate) fn record(document: &mut Document, page: usize, gone: &[[f64; 3]], rows: &[[f64; 3]], writer: &FlowMutation, hints: &BTreeSet<String>, link: Option<Link>) -> Result<(), ErrorBody> {
    let page = pdfcraft_model::pages(document).into_iter().nth(page).ok_or_else(unsupported)?;
    let mut all = memos(document, &page);
    // What an ordinary edit recorded for these very rows (the first wording's breaks) is kept.
    let had = all.iter().rposition(|m| m.matches(rows)).map(|i| all.remove(i));
    all.retain(|m| !m.matches(gone) && !m.matches(rows));
    if !rows.is_empty() && (link.is_some() || had.is_some() || rows.len() >= 2) {
        let t = &writer.target;
        let mut memo = had.unwrap_or_else(|| Memo {
            rows: rows.to_vec(),
            right: t.right,
            justified: t.justified,
            first: words_digest(std::iter::empty()),
            breaks: None,
            fmt: None,
            hints: vec![],
            link: None,
            // A writer that sets the rows anew here sets them at their original size.
            fit: t.fit.filter(|_| writer.fit.is_none()),
        });
        memo.hints = memo.hints.into_iter().chain(t.hints.union(hints).cloned()).collect::<BTreeSet<_>>().into_iter().take(MAX_HINTS).collect();
        memo.link = link;
        all.push(memo);
    }
    write_memos(document, &page, &all)
}

/// Every part of the paragraph `clicked` belongs to, first to last; `None` when it has no link that still holds.
pub(crate) fn resolve(document: &Document, clicked: Paragraph, control: Option<&ExecutionControl>) -> Option<Vec<FlowMutation>> {
    let link = clicked.memo.as_ref()?.link.clone()?;
    let head = clicked.page.checked_sub(usize::from(link.part))?;
    let pages = pdfcraft_model::pages(document);
    let holds = |p: &Paragraph, part: u8| {
        p.memo.as_ref().and_then(|m| m.link.as_ref()).is_some_and(|l| {
            let letters = p.lines.iter().flat_map(|line| &p.units[line.units.clone()]).flat_map(|u| u.text().chars().collect::<Vec<_>>());
            let letters = letters.filter(|c| !c.is_whitespace()).collect::<String>();
            l.id == link.id && l.part == part && l.of == link.of && l.text == crate::verify::digest(letters.as_bytes())
        })
    };
    if !holds(&clicked, link.part) {
        return None;
    }
    let size = clicked.size;
    let mut clicked = Some(clicked);
    let mut out = vec![];
    for part in 0..link.of {
        let index = head + usize::from(part);
        let p = if part == link.part {
            clicked.take()?
        } else {
            let page = pages.get(index)?;
            let memo = memos(document, page).into_iter().rev().find(|m| m.link.as_ref().is_some_and(|l| l.id == link.id && l.part == part))?;
            let [x, y, _] = *memo.rows.first()?;
            let at = crate::overlay::displayed_box(page, document, [x + 1., y + 0.3 * size, x + 1., y + 0.3 * size]).ok()?;
            let p = find(document, index, at[0], at[1], control).ok()?;
            if p.lines.len() != memo.rows.len() || !holds(&p, part) {
                return None;
            }
            p
        };
        out.push(FlowMutation::idle(p));
    }
    Some(out)
}

/// The parts as one paragraph in one column: later rows stand a leading under the ones before, and a word split at
/// a page's end is one word again. The first part's page, fonts and column are the paragraph's.
pub(crate) fn join(document: &Document, parts: Vec<FlowMutation>, control: Option<&ExecutionControl>) -> Result<Paragraph, ErrorBody> {
    let leading = parts.first().and_then(|p| p.target.memo.as_ref()).and_then(|m| m.link.as_ref()).map(|l| l.leading);
    let pages = pdfcraft_model::pages(document);
    let mut words = std::collections::HashSet::new();
    for p in &parts {
        check(control)?;
        words.extend(vocabulary(&p.target.sheet, &rows(&p.target.sheet)));
    }
    let mut parts = parts.into_iter().map(|p| p.target);
    let mut t = parts.next().ok_or_else(unsupported)?;
    t.leading = leading.unwrap_or(t.leading);
    let head = pages.get(t.page).ok_or_else(unsupported)?;
    let fonts = crate::fallback::fonts(document, head).map_err(|_| unsupported())?;
    for p in parts {
        if (p.size - t.size).abs() > 0.06 * t.size || (p.left() - t.left()).abs() > 0.5 * t.size {
            return Err(refused("next_page_columns", "The pages of this paragraph differ in type size or column; nothing was changed."));
        }
        let own = pages.get(p.page).ok_or_else(unsupported)?;
        let own = crate::fallback::fonts(document, own).map_err(|_| unsupported())?;
        if p.units.iter().flat_map(|u| &u.glyphs).any(|g| {
            let name = &p.sheet.styles[g.style].font;
            own.get(name).zip(fonts.get(name)).is_none_or(|(a, b)| *document.resolve(a) != *document.resolve(b))
        }) {
            return Err(refused("next_page_font_unsupported", "The pages of this paragraph name different fonts; nothing was changed."));
        }
        let style = t.sheet.styles.len();
        let count = t.units.len();
        let first = p.lines[0].y;
        let top = t.lines[t.lines.len() - 1].y - t.leading;
        let mut units = p.units.clone();
        for line in &p.lines {
            let y = top - (first - line.y);
            for unit in &mut units[line.units.clone()] {
                for g in &mut unit.glyphs {
                    g.y += y - line.y;
                    g.style += style;
                }
            }
            t.lines.push(Line { units: line.units.start + count..line.units.end + count, x: line.x, y });
        }
        t.hints.extend(p.hints.iter().cloned());
        if let (Some(last), Some(unit)) = (t.units.last(), units.first_mut()) {
            let (head, rest) = (last.text(), unit.text());
            let split = head.strip_suffix(HYPHENS).is_some_and(|a| t.hints.contains(&split_key(a, &rest))) || splits(&words, &head, &rest);
            unit.compound = !split && compound(&head, &rest);
            unit.glued = split || unit.compound;
        }
        t.units.extend(units);
        t.sheet.glyphs.extend(p.sheet.glyphs.iter().cloned().map(|mut g| {
            g.style += style;
            g
        }));
        t.sheet.styles.extend(p.sheet.styles);
        t.sheet.faces.extend(p.sheet.faces);
    }
    for (i, unit) in t.units.iter_mut().enumerate() {
        (unit.source, unit.place) = (Some(i), Some(i));
    }
    // The first wording's breaks and any format belong to one page's rows.
    t.memo = None;
    t.tail = false;
    Ok(t)
}

/// What the editor shows for a clicked paragraph: a linked one with the whole text.
pub(crate) fn describe(document: &Document, clicked: Paragraph) -> Result<Value, ErrorBody> {
    let mut value = clicked.describe(document)?;
    if clicked.linked() {
        if let Some(parts) = resolve(document, clicked, None) {
            let pages = parts.iter().map(|p| p.target.page).collect::<Vec<_>>();
            let whole = join(document, parts, None)?;
            value["text"] = json!(whole.text());
            value["lines"] = json!(whole.lines.len());
            value["linked_pages"] = json!(pages);
        }
    }
    Ok(value)
}

/// A part as it stands: its rows and the page's content without them.
pub(crate) struct Part {
    pub page: usize,
    pub rows: Vec<[f64; 3]>,
    pub letters: String,
    /// The boxes of its rows.
    pub rects: Vec<[f64; 4]>,
    pub without: Vec<Vec<u8>>,
}

impl FlowMutation {
    /// A writer for a paragraph's rows as they are.
    pub(crate) fn idle(target: Paragraph) -> Self {
        Self { target, source: String::new(), hints: Default::default(), grow: true, preview: false, format: None, offer: false, near: Default::default(), room_made: true, backed: Default::default(), split: None, letters: Default::default(), fit: None }
    }

    /// Every row of the paragraph as it would be set; refused for what cannot cross pages.
    pub(crate) fn placed_rows(&self, document: &Document) -> Result<Vec<Row>, ErrorBody> {
        let t = &self.target;
        let kept = |j: usize| {
            let line = &t.lines[j];
            let units = t.units[line.units.clone()].iter().map(|u| (u.clone(), u.start())).collect();
            Row(Placed { y: line.y, units, lead: 0 }, Some(line.x))
        };
        let page = self.page(document)?;
        // A writer without new text keeps the rows as they are.
        let plan = if self.source.is_empty() { None } else { self.plan_own(document, &page)? };
        let rows = match plan {
            None => (0..t.lines.len()).map(kept).collect(),
            Some(plan) => {
                let slots = self.slots(&plan)?;
                let mut new = plan.new.into_iter();
                slots.iter().enumerate().map(|(j, s)| match s.1 {
                    None => Some(kept(j)),
                    Some(_) => new.next().map(|p| Row(p, None)),
                }).collect::<Option<Vec<_>>>().ok_or_else(unsupported)?
            }
        };
        self.plain(rows.iter().flat_map(|r| r.0.units.iter().map(|u| &u.0)), rows.iter().any(|r| r.0.lead > 0))?;
        Ok(rows)
    }

    fn plain<'a>(&self, mut units: impl Iterator<Item = &'a Unit>, marker: bool) -> Result<(), ErrorBody> {
        let t = &self.target;
        if marker || !t.marker.is_empty() || t.marker_object || !t.strokes.is_empty() || units.any(|u| u.tall()) {
            return Err(refused("next_page_formula_unsupported", "Rows with a list marker, a formula bar or an underline cannot continue on another page; nothing was changed."));
        }
        Ok(())
    }

    /// The paragraph's rows on its own page, and that page's content with their shows emptied.
    pub(crate) fn lift(&self, document: &Document) -> Result<Part, ErrorBody> {
        let t = &self.target;
        let page = self.page(document)?;
        self.plain(t.units.iter(), false)?;
        let all = Plan { old: (0..t.lines.len()).collect(), new: vec![], rows: 0, fmt: None, after: 0., fit: None };
        let set = self.shows(&all)?;
        if set.iter().any(|n| t.sheet.shows.get(*n).is_none_or(|s| blended(document, &page, &s.ext))) {
            return Err(unsupported());
        }
        let letters = t.lines.iter().flat_map(|l| &t.units[l.units.clone()]).flat_map(|u| u.text().chars().collect::<Vec<_>>()).filter(|c| !c.is_whitespace()).collect();
        Ok(Part {
            page: t.page,
            rows: t.lines.iter().map(|l| [l.x[0], l.y, l.x[1]]).collect(),
            letters,
            rects: t.lines.iter().map(|l| band(l.x, l.y, t.size)).collect(),
            without: emptied(&t.sheet, &|n| set.contains(&n), vec![])?,
        })
    }

    /// `rows`, where they stand, as content for `page`.
    pub(crate) fn drawn_rows(&self, document: &Document, page: &Page, rows: &[Row]) -> Result<Tail, ErrorBody> {
        let new = rows.iter().map(|r| r.at(r.y()).0).collect::<Vec<_>>();
        self.drawn(document, page, Plan { old: vec![], rows: new.len(), new, fmt: None, after: 0., fit: None })
    }

    /// The words split between rows that the next reading must know about.
    pub(crate) fn hints_of(&self, rows: &[Row]) -> BTreeSet<String> {
        splits_of(rows).into_iter().chain(self.hints.iter().cloned()).collect()
    }

    /// The column, the type size, the leading and the fonts' page of the paragraph.
    pub(crate) fn measures(&self) -> ([f64; 2], f64, f64, usize) {
        let t = &self.target;
        ([t.left(), t.right], t.size, t.leading, t.page)
    }
}
