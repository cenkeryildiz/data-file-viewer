//! One paragraph over two to four existing pages, set again as one: its rows fill each page down to its bottom
//! margin and go on at the next one's top, and what stands under them moves down, or back up, by the height they
//! gained or gave back. A page that is full passes its own last paragraph on by the same rules. Any page that
//! refuses refuses the whole edit, unless a page added after the paragraph's last one can take the rest.
//!
//! shortcut: plain rows with no link, note or graphic on them, one column, pages of one size; a paragraph made a
//! list, restyled, resized or moved across pages is refused. Upgrade by carrying those objects with their rows.
//! Tagged rows stay part of their element on every page (`tagging::attach`).
use super::*;
use crate::flow::{FlowMutation, Link, LinkRow, Part};
use crate::verify::AllowedChanges;
use std::collections::BTreeMap;
use crate::text_edit::{source_lines, unchanged_line};

/// The paragraph may stand on this many pages, the first included.
pub(super) const PAGES: usize = 4;

#[derive(Clone)]
pub(super) struct Change {
    rows: usize,
    height: f64,
    ink: [f64; 4],
}
pub(super) struct Work<'a> {
    pub doc: Document,
    pub(super) origin: usize,
    pub(super) control: Option<&'a ExecutionControl>,
    pub objects: BTreeSet<u32>,
    pub changed: BTreeMap<usize, Change>,
    /// Pages whose column record changed, changed otherwise or not.
    pub(super) touched: BTreeSet<usize>,
    /// Rows and height of what went on to a next page as it stood (`below::carry`).
    pub(super) carried: (usize, f64),
    /// How far what stands under the paragraph moved, by page.
    lowered: BTreeMap<usize, f64>,
    /// A page added for this edit, empty at first.
    pub(super) fresh: Option<usize>,
    /// Everything below the paragraph goes on, not only what no longer fits.
    pub(super) all: bool,
    /// Drawn again even when nothing differs, for the editor's first preview.
    force: Option<usize>,
}
struct Old {
    part: Part,
    removed: bool,
}

fn owner_of(document: &Document, olds: &[Old]) -> Result<tagging::Owner, ErrorBody> {
    tagging::owner(document, &olds.iter().map(|o| (o.part.page, o.part.without.as_slice())).collect::<Vec<_>>())
}

fn full(height: f64) -> ErrorBody {
    refused("next_page_full", "The next page has no room to move its text down for the carried rows; nothing was changed.").detail("needed_height", json!(height))
}
pub(super) fn page_at(document: &Document, index: usize) -> Result<Page, ErrorBody> {
    pdfcraft_model::pages(document).into_iter().nth(index).ok_or_else(|| refused("next_page_missing", "There is no next page to continue on; nothing was changed."))
}

impl<'a> Work<'a> {
    pub(super) fn on(document: &Document, origin: usize, fresh: Option<usize>, control: Option<&'a ExecutionControl>) -> Self {
        Self { fresh, all: false, doc: document.clone(), origin, control, objects: BTreeSet::new(), changed: BTreeMap::new(), touched: BTreeSet::new(), lowered: BTreeMap::new(), carried: (0, 0.), force: None }
    }

    pub(super) fn mark(&mut self, index: usize, rows: usize, height: f64, ink: [f64; 4]) {
        let change = self.changed.entry(index).or_insert(Change { rows: 0, height: 0., ink: EMPTY });
        (change.rows, change.height) = (change.rows + rows, change.height + height);
        if ink[0] <= ink[2] && ink[1] <= ink[3] {
            hull(&mut change.ink, ink[0], ink[1]);
            hull(&mut change.ink, ink[2], ink[3]);
        }
    }

    /// The pages this work set, but those `skip` checks itself, to be read back from the saved file.
    pub(super) fn expected(&self, skip: [usize; 2]) -> Expected {
        Expected { doc: self.doc.clone(), pages: self.touched.iter().copied().filter(|p| !skip.contains(p)).collect() }
    }

    /// Each changed page with what it now shows of the paragraph and the area that differs, for consent and preview.
    pub(super) fn report(&self, document: &Document) -> Vec<Value> {
        let pages = pdfcraft_model::pages(document);
        self.changed
            .iter()
            .filter_map(|(index, c)| {
                let at = crate::overlay::displayed_box(pages.get(*index)?, document, c.ink).unwrap_or(c.ink);
                Some(json!({"page": index, "rows": c.rows, "height": c.height, "box": at, "added": self.fresh == Some(*index)}))
            })
            .collect()
    }

    /// What stands below `bottom` on page `index` moves down by `height` (up when negative). A full page first
    /// carries its last paragraph on, or where that cannot be done its lowest content as it stands.
    pub(super) fn room(&mut self, index: usize, x: [f64; 2], size: f64, bottom: f64, height: f64) -> Result<(), ErrorBody> {
        let page = page_at(&self.doc, index)?;
        // Nothing stands on an added page yet.
        if self.fresh == Some(index) && drawn_boxes(&self.doc, &page, self.control)?.is_empty() {
            return Ok(());
        }
        let band = Band { x, top: page.crop(&self.doc)[3], bottom, size };
        match lowered_page(&self.doc, index, &band, height, self.control, None, None, None) {
            Ok((shifted, done)) => {
                self.doc = shifted;
                self.objects.extend(done.objects);
                self.touched.insert(index);
                *self.lowered.entry(index).or_default() += height;
                self.mark(index, 0, 0., done.area);
                Ok(())
            }
            Err(e) if e.reason == "below_nothing" => Ok(()),
            Err(e) if e.reason == "below_bottom_margin" && height > 0. => {
                // The cascade may leave the work half done.
                let (doc, objects, touched, lowered, carried) = (self.doc.clone(), self.objects.clone(), self.touched.clone(), self.lowered.clone(), self.carried);
                let changed = self.changed.clone();
                self.cascade(index, &band, height).or_else(|first| {
                    (self.doc, self.objects, self.touched, self.lowered, self.carried) = (doc, objects, touched, lowered, carried);
                    self.changed = changed;
                    // The cascade's reason is the better one when neither way works.
                    self.carry(index, &band, height).map_err(|_| first)
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Page `index` is full: the rows its last paragraph loses at the bottom go on at the next page's top.
    fn cascade(&mut self, index: usize, band: &Band, height: f64) -> Result<(), ErrorBody> {
        if index + 1 - self.origin >= PAGES {
            return Err(refused("next_page_limit", "The change would run over more than four pages; nothing was changed."));
        }
        let page = page_at(&self.doc, index)?;
        let s = scan(&self.doc, &page, self.control)?;
        let l = layout(&s, band, &[], None)?;
        // Read while the paragraph still stands: without it the page may show no body text at all.
        let (zone, top) = (l.zone, next::body_top(&s, &l, band));
        let lines = source_lines(&self.doc, index)?;
        let last = lines
            .iter()
            .filter(|l| !l.text.trim().is_empty() && l.baseline()[1] < band.bottom && l.baseline()[1] > zone && l.rect[0] < band.x[1] && l.rect[2] > band.x[0])
            .min_by(|a, b| a.baseline()[1].total_cmp(&b.baseline()[1]))
            .ok_or_else(|| full(height))?;
        let [x, y] = [(last.rect[0] + last.rect[2]) / 2., (last.rect[1] + last.rect[3]) / 2.];
        let at = crate::overlay::displayed_box(&page, &self.doc, [x, y, x, y])?;
        let find = || crate::flow::find(&self.doc, index, at[0], at[1], self.control).map_err(|_| full(height));
        let found = find()?;
        let parts = if found.linked() {
            match crate::flow::resolve(&self.doc, found, self.control) {
                Some(parts) => parts,
                None => vec![FlowMutation::idle(find()?)],
            }
        } else {
            vec![FlowMutation::idle(found)]
        };
        if parts.first().is_none_or(|p| p.measures().3 != index) {
            return Err(full(height));
        }
        let mut olds = parts.iter().map(|p| p.lift(&self.doc).map(|part| Old { part, removed: false })).collect::<Result<Vec<_>, _>>()?;
        let writer = FlowMutation::idle(crate::flow::join(&self.doc, parts, self.control)?);
        let rows = writer.placed_rows(&self.doc)?;
        let owner = owner_of(&self.doc, &olds)?;
        self.remove(index, &olds[0].part)?;
        olds[0].removed = true;
        match lowered_page(&self.doc, index, band, height, self.control, None, None, None) {
            Ok((shifted, done)) => {
                self.doc = shifted;
                self.objects.extend(done.objects);
                self.mark(index, 0, 0., done.area);
            }
            // The page's only paragraph: nothing else has to move.
            Err(e) if e.reason == "below_nothing" => {}
            Err(_) => return Err(full(height)),
        }
        *self.lowered.entry(index).or_default() += height;
        let start = olds[0].part.rows.first().ok_or_else(bad)?[1] - height;
        self.set(olds, &writer, &owner, rows, start, top)
    }

    /// Takes a part's rows off its page, and reads back that nothing else went with them.
    fn remove(&mut self, index: usize, part: &Part) -> Result<(), ErrorBody> {
        let page = page_at(&self.doc, index)?;
        for entry in crate::annotations::entries(&self.doc, &page)? {
            let dict = crate::annotations::dict_for(&self.doc, &entry)?;
            if dict.name(b"Subtype") == Some(b"Popup") {
                continue;
            }
            if let Some(r) = rect_of(&self.doc, dict.get(b"Rect"))
                && part.rects.iter().any(|p| r[0] < p[2] && p[0] < r[2] && r[1] < p[3] - 1. && p[1] + 1. < r[3])
            {
                return Err(match dict.name(b"Subtype") {
                    Some(b"Link") => refused("next_page_link_unsupported", "A link on rows that continue across pages cannot move with them; nothing was changed."),
                    _ => refused("next_page_annotation_unsupported", "A note or mark on rows that continue across pages cannot move with them; nothing was changed."),
                });
            }
        }
        let before = self.doc.clone();
        put(&mut self.doc, &page, part.without.clone())?;
        let (old, new) = (source_lines(&before, index)?, source_lines(&self.doc, index)?);
        let mut free = vec![true; old.len()];
        for line in new.iter().filter(|l| !l.text.trim().is_empty()) {
            let Some(i) = (0..old.len()).find(|i| free[*i] && unchanged_line(&old[*i], line)) else {
                return Err(failure("next_page_readback", "Taking the rows off the page changed other text."));
            };
            free[i] = false;
        }
        let letters = |text: &str| {
            let mut c = text.chars().filter(|c| !c.is_whitespace()).collect::<Vec<_>>();
            c.sort_unstable();
            c
        };
        let gone = old.iter().zip(&free).filter(|(_, f)| **f).map(|(l, _)| l.text.as_str()).collect::<String>();
        if letters(&gone) != letters(&part.letters) {
            return Err(failure("next_page_readback", "Taking the rows off the page took other text with them."));
        }
        // A highlight or box drawn behind the rows would stay where they were.
        let page = page_at(&self.doc, index)?;
        let drawn = scan(&self.doc, &page, self.control)?.items.into_iter().filter(|i| !i.background && !matches!(i.kind, Kind::Text | Kind::Tilted | Kind::Unread)).map(|i| i.bbox).collect::<Vec<_>>();
        if let Some(at) = part.rects.iter().find(|r| drawn.iter().any(|b| r[0] + 1. < b[2] && b[0] < r[2] - 1. && r[1] + 1. < b[3] && b[1] < r[3] - 1.)) {
            return Err(named("next_page_obstacle", "Something is drawn on rows that continue across pages and would not move with them; nothing was changed.", "graphics", *at));
        }
        self.touched.insert(index);
        Ok(())
    }

    /// Draws `rows` on page `index` and reads them back.
    fn write(&mut self, index: usize, writer: &FlowMutation, owner: &tagging::Owner, rows: &[LinkRow]) -> Result<(), ErrorBody> {
        let head = writer.measures().3;
        let tail = writer.drawn_rows(&self.doc, &page_at(&self.doc, head)?, rows)?;
        if index != head {
            let from = self.doc.clone();
            next::fonts_for(&from, &page_at(&from, head)?, &mut self.doc, index, &tail.fonts)?;
        }
        let page = page_at(&self.doc, index)?;
        let standing = drawn_boxes(&self.doc, &page, self.control)?;
        if let Some(hit) = tail.ink.iter().find(|r| standing.iter().any(|b| r[0] + 0.6 < b[2] && b[0] < r[2] - 0.6 && r[1] + 0.6 < b[3] && b[1] < r[3] - 0.6)) {
            return Err(named("next_page_obstacle", "The paragraph's rows would overlap what stands on the page; nothing was changed.", "text", *hit));
        }
        // The rows are appended, so the page must end in a clean graphics state.
        crate::insert_text::appendable(&self.doc, &page, self.control).map_err(|e| e.reason("next_page_content_unsupported"))?;
        let before = self.doc.clone();
        let content = tagging::attach(&mut self.doc, owner, index, serialize_ops(&tail.ops), &mut self.objects)?;
        let mut list = crate::insert_text::contents(&self.doc, &page).ok_or_else(bad)?;
        list.push(Object::Ref(self.doc.add(Object::Stream(Stream::flate(Dict::new(), &content)))));
        self.doc.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list))).map_err(|_| bad())?;
        let ink = tail.ink.iter().fold(EMPTY, |mut b, r| {
            hull(&mut b, r[0], r[1]);
            hull(&mut b, r[2], r[3]);
            b
        });
        let carried = next::SetAgain { index, rows: rows.len(), height: 0., tail, pages: vec![], rest: None };
        carried.check(&before, &self.doc)?;
        self.objects.insert(page.obj.num);
        self.touched.insert(index);
        self.mark(index, rows.len(), rows.len() as f64 * writer.measures().2, ink);
        Ok(())
    }

    /// Lays `rows` out from the first part's page on, over the parts `olds` had. `top`: where that page's text begins, when known.
    fn set(&mut self, olds: Vec<Old>, writer: &FlowMutation, owner: &tagging::Owner, rows: Vec<LinkRow>, start: f64, top: Option<f64>) -> Result<(), ErrorBody> {
        let (x, size, lead, head) = writer.measures();
        let here = page_at(&self.doc, head)?;
        let s = scan(&self.doc, &here, self.control)?;
        let crop = here.crop(&self.doc);
        let column = layout(&s, &Band { x, top: crop[3], bottom: start, size }, &[], None)?;
        let ascent = rows.first().map_or(0., LinkRow::ascent);
        let top = top.or_else(|| next::body_top(&s, &column, &Band { x, top: crop[3], bottom: start, size })).unwrap_or(start + ascent);
        // What each page takes: its index, the rows' places and the places the old part had.
        let mut records: Vec<(usize, Vec<LinkRow>, Vec<[f64; 3]>, Vec<[f64; 3]>)> = vec![];
        let (mut at, mut i) = (0, 0);
        while at < rows.len() || i < olds.len() {
            if let Some(control) = self.control {
                control.check()?;
            }
            let index = head + i;
            if index - self.origin >= PAGES {
                return Err(refused("next_page_limit", "The change would run over more than four pages; nothing was changed."));
            }
            let old = olds.get(i);
            let page = page_at(&self.doc, index)?;
            next::same_shape(&self.doc, &here, &page)?;
            let (begin, under) = match old {
                Some(old) => {
                    let first = old.part.rows.first().ok_or_else(bad)?[1];
                    let begin = if i == 0 { start } else { first };
                    (begin, old.part.rows.last().ok_or_else(bad)?[1] - 0.25 * size)
                }
                None => {
                    let top1 = next::arrive(&self.doc, &here, index, &Band { x, top: crop[3], bottom: start, size }, &column, top, self.fresh, self.control)?;
                    (top1 - rows.get(at).map_or(ascent, LinkRow::ascent), top1)
                }
            };
            let band = Band { x, top: page.crop(&self.doc)[3], bottom: begin, size };
            let floor = if self.fresh == Some(index) { column.floor(size) } else { layout(&scan(&self.doc, &page, self.control)?, &band, &[], None)?.floor(size) };
            let fit = (0..rows.len() - at).take_while(|n| begin - *n as f64 * lead >= floor - 1e-6).count();
            if fit == 0 && at < rows.len() {
                return Err(refused("next_page_no_room", "Not even one row of the paragraph fits above this page's bottom margin; nothing was changed."));
            }
            let placed = rows[at..at + fit].iter().enumerate().map(|(n, r)| r.at(begin - n as f64 * lead)).collect::<Vec<_>>();
            at += fit;
            let more = at < rows.len();
            let had = old.map_or(0, |o| o.part.rows.len());
            let same = old.is_some_and(|o| {
                !o.removed
                    && o.part.rows.len() == placed.len()
                    && o.part.rows.iter().zip(&placed).all(|(a, r)| a.iter().zip(r.shape()).all(|(p, q)| (p - q).abs() < 0.5))
                    && o.part.letters == placed.iter().map(LinkRow::letters).collect::<String>()
            });
            let draw = !same || self.force == Some(index);
            if draw && let Some(old) = old.filter(|o| !o.removed) {
                self.remove(index, &old.part)?;
            }
            if more {
                // The rows go on overleaf, so nothing else may stand under them here.
                let page = page_at(&self.doc, index)?;
                let s = scan(&self.doc, &page, self.control)?;
                let l = layout(&s, &band, &[], None)?;
                let low = placed.last().map_or(begin, LinkRow::y);
                if let Some(item) = s.items.iter().find(|i| {
                    !i.background && !i.neutral && !i.furniture && i.bbox[3] <= low && i.bbox[3] > l.zone + 0.5 && classify(i.bbox, &l, &band, "") != Class::Other
                }) {
                    return Err(named("next_page_below_unsupported", "What stands below the paragraph would have to continue on the next page as well, which is not supported; nothing was changed.", item.kind.name(), item.bbox));
                }
            } else if i > 0 {
                let delta = (placed.len() as f64 - had as f64) * lead;
                if delta.abs() > 0.01 {
                    self.room(index, x, size, under, delta)?;
                }
            }
            if draw && !placed.is_empty() {
                self.write(index, writer, owner, &placed)?;
            } else if draw && old.is_some() {
                self.mark(index, 0, 0., old.map_or(EMPTY, |o| o.part.rects.iter().fold(EMPTY, |mut b, r| {
                    hull(&mut b, r[0], r[1]);
                    hull(&mut b, r[2], r[3]);
                    b
                })));
            }
            let gone = old.map(|o| o.part.rows.clone()).unwrap_or_default();
            let shape = if draw { placed.iter().map(LinkRow::shape).collect() } else { gone.clone() };
            records.push((index, placed, shape, gone));
            i += 1;
        }
        let of = records.iter().filter(|r| !r.1.is_empty()).count();
        let all = records.iter().flat_map(|r| r.1.iter().map(|row| row.at(row.y()))).collect::<Vec<_>>();
        let hints = writer.hints_of(&all);
        let start = records.first().map_or(0, |r| r.0);
        let id = crate::reflow::stable_id(&self.doc, start, &records.iter().map(|r| crate::flow::digest_of(&r.1)).collect::<String>(), 16)?;
        for (part, (index, placed, shape, gone)) in records.iter().enumerate() {
            let link = (of > 1).then(|| Link { id: id.clone(), part: part as u8, of: of as u8, leading: lead, text: crate::flow::digest_of(placed) });
            crate::flow::record(&mut self.doc, *index, gone, shape, writer, &hints, link)?;
            self.objects.insert(page_at(&self.doc, *index)?.obj.num);
            self.touched.insert(*index);
        }
        Ok(())
    }
}

/// What every page of the edit must read back as.
pub(super) struct Expected {
    doc: Document,
    pages: BTreeSet<usize>,
}
impl Expected {
    pub(super) fn page(doc: Document, index: usize) -> Self {
        Self { doc, pages: BTreeSet::from([index]) }
    }
    pub(super) fn check(&self, after: &Document) -> Result<(), ErrorBody> {
        let flaw = || failure("next_page_readback", "A page of the paragraph did not read back as it was set.");
        for index in &self.pages {
            let (a, b) = (page_at(&self.doc, *index)?, page_at(after, *index)?);
            let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
            ad.remove(b"Resources".as_slice());
            bd.remove(b"Resources".as_slice());
            let (old, new) = (source_lines(&self.doc, *index)?, source_lines(after, *index)?);
            if ad != bd || old.len() != new.len() || old.iter().zip(&new).any(|(a, b)| !unchanged_line(a, b)) {
                return Err(flaw());
            }
        }
        Ok(())
    }
}

/// The edit of the linked paragraph at the command's point; `None` when its link no longer holds, so that it is an
/// ordinary paragraph again.
pub(super) fn edit(m: &Moving, document: &mut Document, control: Option<&ExecutionControl>) -> Option<Result<Option<Staged>, ErrorBody>> {
    let index = m.page()?;
    let [x, y] = ["x", "y"].map(|k| m.command.get(k).and_then(Value::as_f64));
    let clicked = crate::flow::find(document, index, x?, y?, control).ok()?;
    let parts = crate::flow::resolve(document, clicked, control)?;
    let last = parts.last()?.measures().3;
    let done = run(m, document, index, parts, None, control);
    // The pages that follow cannot take the rest: one is added after the paragraph's last.
    let Err(why) = &done else { return Some(done) };
    if !why.reason.starts_with("next_page_") || matches!(&*why.reason, "next_page_consent" | "next_page_format_unsupported" | "next_page_slides") || !fresh::fits(document, last) {
        return Some(done);
    }
    let retry = || {
        let (mut with, objects) = fresh::add(document, last).ok()?;
        let clicked = crate::flow::find(&with, index, x?, y?, control).ok()?;
        let parts = crate::flow::resolve(&with, clicked, control)?;
        match run(m, &mut with, index, parts, Some(last + 1), control) {
            Ok(Some(mut staged)) => {
                fresh::allow(&mut staged, &with, objects);
                Some(Ok((with, staged)))
            }
            Err(e) if e.reason == "next_page_consent" => Some(Err(e)),
            _ => None,
        }
    };
    Some(match retry() {
        Some(Ok((with, staged))) => {
            *document = with;
            Ok(Some(staged))
        }
        Some(Err(consent)) => Err(consent),
        None => done,
    })
}

fn run(m: &Moving, document: &mut Document, clicked: usize, parts: Vec<FlowMutation>, fresh: Option<usize>, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
    if ["format", "width", "move"].iter().any(|k| m.command.get(*k).is_some_and(|v| !v.is_null())) {
        return Err(refused("next_page_format_unsupported", "A paragraph that goes on across pages keeps its format, width and place; nothing was changed."));
    }
    let olds = parts.iter().map(|p| p.lift(document).map(|part| Old { part, removed: false })).collect::<Result<Vec<_>, _>>()?;
    let mut writer = FlowMutation::parse(crate::flow::join(document, parts, control)?, &m.command)?;
    if m.preview {
        writer = writer.for_preview();
    }
    let rows = writer.placed_rows(document)?;
    let (x, size, lead, head) = writer.measures();
    let start = olds.first().and_then(|o| o.part.rows.first()).ok_or_else(bad)?[1];
    let old_rects = olds.iter().filter(|o| o.part.page == clicked).flat_map(|o| o.part.rects.clone()).collect::<Vec<_>>();
    let total = rows.len();
    let owner = owner_of(document, &olds)?;
    let mut work = Work::on(document, head, fresh, control);
    work.force = m.preview.then_some(clicked);
    work.set(olds, &writer, &owner, rows, start, None)?;
    if work.changed.is_empty() {
        return Ok(None);
    }
    for r in &old_rects {
        work.mark(clicked, 0, 0., *r);
    }
    let pages = work.report(&work.doc);
    let others = pages.iter().filter(|p| p["page"].as_u64() != Some(clicked as u64)).cloned().collect::<Vec<_>>();
    if !others.is_empty() && !m.allow.next {
        let sum = |key: &str| others.iter().filter_map(|p| p[key].as_f64()).sum::<f64>();
        return Err(refused("next_page_consent", "This paragraph continues across pages and the change reaches other pages; allow it to continue. Nothing was changed.")
            .detail("can_continue_next_page", json!(true))
            .detail("continue_rows", json!(sum("rows") as u64))
            .detail("continue_height", json!(sum("height")))
            .detail("continue_pages", json!(pages)));
    }
    // Text under the paragraph on this page moves only with the same consent as for any other paragraph.
    if others.is_empty() && !m.allow.below && !m.allow.next && let Some(height) = work.lowered.get(&clicked) {
        return Err(refused("paragraph_obstacle", "The change moves the text below this paragraph; allow it to move. Nothing was changed.")
            .detail("can_move_below", json!(true))
            .detail("needed_height", json!(height)));
    }
    let shown = pages.iter().find(|p| p["page"].as_u64() == Some(clicked as u64)).map(|p| p["box"].clone());
    let Work { doc, objects, mut touched, changed, .. } = work;
    touched.extend(changed.keys().copied());
    let flow = json!({"valid": true, "box": shown, "lines": total, "block": false,
        "layout": {"width": x[1] - x[0], "align": writer.target.format_now()["align"], "size": size, "lines": total, "display_align": null},
        "leading": lead, "format": null});
    let fields = Map::from_iter([
        ("fallback".into(), Value::Null),
        ("reason".into(), json!("Paragraph rewritten across its pages.")),
        ("block_id".into(), Value::Null),
        ("lines".into(), json!(total)),
        ("flow".into(), flow),
        ("continued_pages".into(), json!(others)),
    ]);
    *m.linked.lock().map_err(|_| bad())? = Some(Expected { doc: doc.clone(), pages: touched.clone() });
    *document = doc;
    Ok(Some(Staged { allowed: AllowedChanges { objects, new_objects: true, pages: touched, moves_text: true, ..Default::default() }, fields }))
}
