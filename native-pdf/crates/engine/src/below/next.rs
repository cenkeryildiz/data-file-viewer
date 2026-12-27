//! Continue on the next page: when a longer paragraph needs room past the bottom margin, its last rows are
//! written again at the top of the next page, and what stood there moves down by their height. One transaction:
//! page 1 gets the paragraph's first rows, page 2 the rest; undo is the document's one history step.
//!
//! A next page too full for that passes its own last paragraph on (`below::chain`), and both pages remember that
//! the paragraph continues, so a later edit of either sets it as one.
//!
//! shortcut: a single-column page whose paragraph is the last block above the footer, a next page with the same
//! column and a top margin like this page's, and nothing but plain text rows carried. What stands below the
//! paragraph, links and formula bars are refused by name; upgrade by carrying objects across pages.
use super::*;
use super::chain;
use crate::flow::Tail;
use crate::text_edit::{source_lines, unchanged_line};

/// What the second page shows after the move, for the check.
pub(super) struct Carried {
    pub(super) index: usize,
    pub(super) rows: usize,
    pub(super) height: f64,
    pub(super) tail: Tail,
    /// Every page that shows something else, for the preview and the consent.
    pub(super) pages: Vec<Value>,
    /// The pages a full next page passed its own rows on to.
    pub(super) rest: Option<chain::Expected>,
}
impl Carried {
    pub(super) fn rows(&self) -> usize {
        self.rows
    }
    pub(super) fn height(&self) -> f64 {
        self.height
    }
    /// The second page read back: its old text moved down by the carried height or stayed, the carried rows
    /// standing at the top as written, the font entries only added, and the content only extended.
    pub(super) fn check(&self, mid: &Document, after: &Document) -> Result<(), ErrorBody> {
        let flaw = |m: &str| failure("next_page_readback", m);
        let page = |d: &Document| pdfcraft_model::pages(d).into_iter().nth(self.index).ok_or_else(bad);
        let (a, b) = (page(mid)?, page(after)?);
        let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
        for key in [b"Contents".as_slice(), b"Resources"] {
            ad.remove(key);
            bd.remove(key);
        }
        if ad != bd {
            return Err(flaw("Continuing on the next page changed unrelated page attributes."));
        }
        // A page that had no tags is given its entry in them.
        if !ad.contains(b"StructParents") {
            bd.remove(b"StructParents".as_slice());
        }
        let (was, now) = (crate::insert_text::contents(mid, &a), crate::insert_text::contents(after, &b));
        match (was, now) {
            (Some(was), Some(now)) if now.len() == was.len() + 1 && now[..was.len()] == was[..] => {}
            _ => return Err(flaw("The next page's content was not extended by exactly the carried rows.")),
        }
        let fonts = |d: &Document, p: &Page| {
            let mut resources = p.dict.get(b"Resources").and_then(|v| d.dict(v));
            let fonts = resources.as_ref().and_then(|r| r.get(b"Font")).and_then(|v| d.dict(v));
            if let Some(r) = resources.as_mut() {
                r.remove(b"Font".as_slice());
            }
            (resources, fonts)
        };
        let ((ra, fa), (rb, mut fb)) = (fonts(mid, &a), fonts(after, &b));
        if let (Some(fa), Some(fb)) = (&fa, fb.as_mut()) {
            for name in &self.tail.fonts {
                if fa.get(name).is_none() {
                    fb.remove(name);
                }
            }
        }
        if ra != rb || fa != fb {
            return Err(flaw("Continuing on the next page changed fonts or resources other than adding the paragraph's fonts."));
        }
        let (old, new) = (source_lines(mid, self.index)?, source_lines(after, self.index)?);
        let mut free = vec![true; new.len()];
        for line in &old {
            let Some((i, _)) = new.iter().enumerate().find(|(i, n)| free[*i] && unchanged_line(line, n)) else {
                return Err(flaw("Text on the next page changed or moved."));
            };
            free[i] = false;
        }
        let mut added = new.iter().enumerate().filter(|(i, _)| free[*i]).map(|(_, l)| l).collect::<Vec<_>>();
        added.sort_by(|x, y| y.baseline()[1].total_cmp(&x.baseline()[1]));
        if added.len() != self.tail.rows.len() {
            return Err(flaw("The carried rows did not read back as written."));
        }
        let near = |p: f64, q: f64| (p - q).abs() < 0.5;
        for (line, (x, y, text)) in added.iter().zip(&self.tail.rows) {
            let [lx, ly] = line.baseline();
            let inside = |o: &&pdfcraft_edit::text::TextLine| {
                let r = [line.rect[0] + 0.01, line.rect[1] + 0.01, line.rect[2] - 0.01, line.rect[3] - 0.01];
                r[0] < o.rect[2] && o.rect[0] < r[2] && r[1] < o.rect[3] && o.rect[1] < r[3]
            };
            if line.text.split_whitespace().collect::<String>() != *text || !near(lx, *x) || !near(ly, *y) || !near(line.size, self.tail.size) || old.iter().any(|o| inside(&o)) {
                return Err(flaw("The carried rows did not read back where and as they were written."));
            }
        }
        self.rest.as_ref().map_or(Ok(()), |rest| rest.check(after))
    }
}

/// The continuation for a paragraph that the planner could not make room for, when the page is full:
/// `None` when this is not about the bottom margin, else the finished edit or the reason it cannot be done.
pub(super) fn offer(m: &Moving, document: &Document, band: &Band, height: f64, why: &ErrorBody, control: Option<&ExecutionControl>) -> Option<Result<(Document, Moved, Staged), ErrorBody>> {
    match &*why.reason {
        "below_nothing" => run(m, document, band, height, control).transpose(),
        "below_bottom_margin" => Some(Err(refused(
            "next_page_below_unsupported",
            "What stands below the paragraph would have to continue on the next page as well, which is not supported; nothing was changed.",
        )
        .detail("object", why.details.get("object").cloned().unwrap_or(Value::Null))
        .detail("at", why.details.get("at").cloned().unwrap_or(Value::Null)))),
        _ => None,
    }
}

/// The top of the first body text of the page in the column (a header set apart at the top is not body).
pub(super) fn body_top(s: &Scanned, l: &Layout, band: &Band) -> Option<f64> {
    let mut rows = s
        .items
        .iter()
        .filter(|i| i.kind == Kind::Text && !i.background && !i.neutral && !i.furniture && i.bbox[3] > l.zone + 0.5 && classify(i.bbox, l, band, "") != Class::Other)
        .map(|i| (i.bbox[1], i.bbox[3]))
        .collect::<Vec<_>>();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1));
    // Rows within two type sizes of each other belong together.
    let mut groups: Vec<(f64, f64)> = vec![];
    for (low, top) in rows {
        match groups.last_mut() {
            Some(g) if top >= g.1 - 2. * band.size => g.1 = g.1.min(low),
            _ => groups.push((top, low)),
        }
    }
    let height = s.crop[3] - s.crop[1];
    match groups.as_slice() {
        [head, next, ..] if head.0 > s.crop[3] - 0.15 * height => Some(next.0),
        [first, ..] => Some(first.0),
        [] => None,
    }
}

/// No text stands beside the column below the body's top: the page has one column there.
pub(super) fn one_column(s: &Scanned, l: &Layout, band: &Band, top: f64, bounds: &dyn Fn([f64; 4]) -> [f64; 4]) -> Result<(), ErrorBody> {
    match s.items.iter().find(|i| {
        matches!(i.kind, Kind::Text | Kind::Tilted | Kind::Unread)
            && !i.background
            && !i.neutral
            && !i.furniture
            && i.bbox[3] > l.zone + 0.5
            && i.bbox[3] <= top + 0.5
            && classify(i.bbox, l, band, "") == Class::Other
    }) {
        Some(i) => Err(named("next_page_columns", "Text stands beside the column here, so the page is not a single column; nothing was changed.", i.kind.name(), bounds(i.bbox))),
        None => Ok(()),
    }
}

fn run(m: &Moving, document: &Document, band: &Band, height: f64, control: Option<&ExecutionControl>) -> Result<Option<(Document, Moved, Staged)>, ErrorBody> {
    let index = m.page().ok_or_else(bad)?;
    let pages = pdfcraft_model::pages(document);
    let here = pages.get(index).ok_or_else(bad)?;
    let s = scan(document, here, control)?;
    let l = layout(&s, band, &[], None)?;
    let shown = |p: &Page, b: [f64; 4]| crate::overlay::displayed_box(p, document, b).unwrap_or(b);
    let Rewrite::Rows(whole) = m.first.as_ref() else {
        // The rows are not known to this writer: only the page's end tells that the page is full.
        return if band.bottom - height < l.zone + band.size {
            Err(refused("next_page_paragraph_unsupported", "This paragraph is written as a block, which cannot continue on the next page; nothing was changed."))
        } else {
            Ok(None)
        };
    };
    let Some(carry) = whole.carry(document, l.floor(band.size))? else { return Ok(None) };
    let next = pages.get(index + 1).ok_or_else(|| refused("next_page_missing", "There is no next page to continue on; nothing was changed."))?;
    same_shape(document, here, next)?;
    let bounds = |b: [f64; 4]| shown(here, b);
    let top = body_top(&s, &l, band).ok_or_else(bad)?;
    one_column(&s, &l, band, top, &bounds)?;
    // Notes on the rows that go on would stay behind.
    if let Some(old) = carry.old {
        let entries = crate::annotations::entries(document, here)?;
        for entry in &entries {
            let dict = crate::annotations::dict_for(document, entry)?;
            if dict.name(b"Subtype") == Some(b"Popup") {
                continue;
            }
            if let Some(r) = rect_of(document, dict.get(b"Rect"))
                && r[2] > l.column[0]
                && r[0] < l.column[1]
                && r[3] > l.zone
                && r[1] < old + 0.5 * band.size
            {
                return Err(named("next_page_annotation_unsupported", "A note or mark on the rows that continue on the next page cannot move with them; nothing was changed.", "annotation", shown(here, r)));
            }
        }
    }
    let top1 = arrive(document, here, index + 1, band, &l, top, control)?;
    // What the next page shows moves down by the carried height; a full page passes its own last rows on in turn.
    let mut work = chain::Work::new(document, index, control);
    work.room(index + 1, band.x, band.size, top1, carry.height)?;
    let mut mid = work.doc.clone();
    let rest = work.expected([index, index + 1]);
    let tail = whole.tail(document, &carry, top1)?;
    // Both pages remember that the paragraph continues.
    let rows = whole.placed_rows(document)?;
    let id = crate::reflow::stable_id(document, index, &crate::flow::digest_of(&rows), 16)?;
    let link = |part: u8, rows: &[crate::flow::LinkRow]| {
        let link = crate::flow::Link { id: id.clone(), part, of: 2, leading: whole.measures().2, text: crate::flow::digest_of(rows) };
        Some(link)
    };
    let (stay, go) = rows.split_at_checked(carry.keep).ok_or_else(bad)?;
    let stay_shape = stay.iter().map(|r| r.shape()).collect::<Vec<_>>();
    let go_shape = go.iter().zip(&tail.rows).map(|(r, t)| [r.shape()[0], t.1, r.shape()[2]]).collect::<Vec<_>>();
    let splits = whole.hints_of(&rows);
    crate::flow::record(&mut mid, index + 1, &[], &go_shape, whole, &splits, link(1, go))?;
    let mid_page = pdfcraft_model::pages(&mid).into_iter().nth(index + 1).ok_or_else(bad)?;
    let standing = drawn_boxes(&mid, &mid_page, control)?;
    if let Some(hit) = tail.ink.iter().find(|r| {
        let r = [r[0] + 0.6, r[1] + 0.6, r[2] - 0.6, r[3] - 0.6];
        standing.iter().any(|b| r[0] < b[2] && b[0] < r[2] && r[1] < b[3] && b[1] < r[3])
    }) {
        return Err(named("next_page_obstacle", "The carried rows would overlap what stands at the top of the next page; nothing was changed.", "text", shown(next, *hit)));
    }
    let owner = if tagging::tagged(document) { tagging::owner(document, &[(index, &whole.lift(document)?.without)])? } else { tagging::Owner::Untagged };
    let mut result = mid.clone();
    fonts_for(document, here, &mut result, index + 1, &tail.fonts)?;
    let page = pdfcraft_model::pages(&result).into_iter().nth(index + 1).ok_or_else(bad)?;
    let content = tagging::attach(&mut result, &owner, index + 1, serialize_ops(&tail.ops), &mut work.objects)?;
    let mut list = crate::insert_text::contents(&result, &page).ok_or_else(bad)?;
    list.push(Object::Ref(result.add(Object::Stream(Stream::flate(Dict::new(), &content)))));
    result.update_dict(page.obj, |d| d.set(b"Contents".to_vec(), Object::Array(list))).map_err(|_| bad())?;
    // The first rows stay on this page: the same paragraph writer, cut after them.
    let mut second = Rewrite::parse(&mid, &m.command, control, m.fallback)?;
    match &mut second {
        Rewrite::Rows(rows) => rows.split = Some(carry.keep),
        Rewrite::Block(_) => return Err(bad()),
    }
    if m.preview {
        second = second.for_preview();
    }
    let mut staged = second.apply(&mut result, control)?.ok_or_else(bad)?;
    crate::flow::record(&mut result, index, &[], &stay_shape, whole, &splits, link(0, stay))?;
    staged.allowed.objects.extend(work.objects.iter().copied());
    staged.allowed.objects.insert(page.obj.num);
    staged.allowed.pages.extend(work.changed.keys().copied());
    staged.allowed.pages.insert(index + 1);
    staged.allowed.new_objects = true;
    let ink = tail.ink.iter().fold(EMPTY, |mut b, r| {
        hull(&mut b, r[0], r[1]);
        hull(&mut b, r[2], r[3]);
        b
    });
    let page = pdfcraft_model::pages(&result).into_iter().nth(index + 1).ok_or_else(bad)?;
    let at = crate::overlay::displayed_box(&page, &result, ink).unwrap_or(ink);
    staged.fields.insert("continued_next_page".into(), json!({"page": index + 1, "rows": carry.moved, "height": carry.height, "box": at}));
    work.mark(index + 1, carry.moved, carry.height, ink);
    let pages = work.report(&result);
    staged.fields.insert("continued_pages".into(), json!(pages));
    let moved = Moved { shifted: mid, second: Box::new(second), next: Some(Carried { index: index + 1, rows: carry.moved, height: carry.height, tail, pages, rest: Some(rest) }) };
    Ok(Some((result, moved, staged)))
}

/// Rows move only between pages of one size and upright.
pub(super) fn same_shape(document: &Document, here: &Page, next: &Page) -> Result<(), ErrorBody> {
    let odd = |p: &Page| p.rotation(document) != 0 || (p.user_unit(document) - 1.).abs() > 1e-9;
    if odd(here) || odd(next) || here.crop(document).iter().zip(next.crop(document)).any(|(a, b)| (a - b).abs() > 0.5) {
        return Err(refused("next_page_geometry", "The next page is a different size or turned; nothing was changed."));
    }
    Ok(())
}

/// Whether page `index` can take rows of the column that begins at `top` on the page `here` laid out as `l`;
/// answers where its own text begins.
pub(super) fn arrive(document: &Document, here: &Page, index: usize, band: &Band, l: &Layout, top: f64, control: Option<&ExecutionControl>) -> Result<f64, ErrorBody> {
    let pages = pdfcraft_model::pages(document);
    let next = pages.get(index).ok_or_else(|| refused("next_page_missing", "There is no next page to continue on; nothing was changed."))?;
    same_shape(document, here, next)?;
    let shown = |b: [f64; 4]| crate::overlay::displayed_box(next, document, b).unwrap_or(b);
    let s1 = scan(document, next, control)?;
    let top_band = Band { x: band.x, top: s1.crop[3], bottom: s1.crop[3], size: band.size };
    let l1 = layout(&s1, &top_band, &[], None)?;
    if (l1.column[0] - l.column[0]).abs() > 0.5 * band.size || (l1.column[1] - l.column[1]).abs() > 0.5 * band.size {
        return Err(refused("next_page_columns", "The next page's text column differs from this one's; nothing was changed."));
    }
    let top1 = body_top(&s1, &l1, &top_band).ok_or_else(|| refused("next_page_empty", "The next page shows no text to continue above; nothing was changed."))?;
    if (top1 - top).abs() > band.size {
        return Err(refused("next_page_top_unclear", "The next page's text does not begin where this page's does; nothing was changed."));
    }
    one_column(&s1, &l1, &top_band, top1, &shown)?;
    crate::insert_text::appendable(document, next, control).map_err(|e| e.reason("next_page_content_unsupported"))?;
    Ok(top1)
}

/// The font entries the carried rows name, added to the next page's resources when it lacks them. A name the
/// page already uses for another font is refused.
pub(super) fn fonts_for(from: &Document, page: &Page, to: &mut Document, target: usize, names: &[Vec<u8>]) -> Result<(), ErrorBody> {
    let unclear = || refused("next_page_font_unsupported", "The next page's fonts cannot be matched to the paragraph's; nothing was changed.");
    let source = crate::fallback::fonts(from, page).map_err(|_| unclear())?;
    let next = pdfcraft_model::pages(to).into_iter().nth(target).ok_or_else(bad)?;
    // A page whose resources are inherited or unreadable is not rewritten.
    let mut resources = next.dict.get(b"Resources").and_then(|v| to.dict(v)).ok_or_else(unclear)?;
    let mut fonts = resources.get(b"Font").and_then(|v| to.dict(v)).ok_or_else(unclear)?;
    for name in names {
        let want = source.get(name).ok_or_else(unclear)?;
        match fonts.get(name) {
            None => fonts.set(name.clone(), want.clone()),
            Some(have) if have == want || *from.resolve(want) == *to.resolve(have) => {}
            Some(_) => return Err(unclear()),
        }
    }
    resources.set(b"Font".to_vec(), Object::Dict(fonts));
    to.update_dict(next.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).map_err(|_| unclear())
}
