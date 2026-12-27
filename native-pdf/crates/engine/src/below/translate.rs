//! Moving one paragraph as it is: its own text runs get a `dx dy Td`, its links and comments go with it, and
//! nothing is re-set, so tags, marked content and every other operator stay where they are in the stream.
use super::*;
use crate::verify::AllowedChanges;

const TOL: f64 = 1.0;

fn unclear(what: &str, at: [f64; 4]) -> ErrorBody {
    named("paragraph_move_unclear", "What belongs to this paragraph is not clear, so it was not moved; nothing was changed.", what, at)
}
fn overlap(a: [f64; 4], b: [f64; 4], slack: f64) -> bool {
    a[0] < b[2] - 0.5 && a[2] > b[0] + 0.5 && a[1] < b[3] - slack && a[3] > b[1] + slack
}
fn shifted(r: [f64; 4], d: [f64; 2]) -> [f64; 4] {
    [r[0] + d[0], r[1] + d[1], r[2] + d[0], r[3] + d[1]]
}
fn union(rows: &[[f64; 4]]) -> [f64; 4] {
    rows.iter().fold(EMPTY, |a, r| [a[0].min(r[0]), a[1].min(r[1]), a[2].max(r[2]), a[3].max(r[3])])
}
/// The centre of `r` lies in one of `rows`.
fn inside(rows: &[[f64; 4]], r: [f64; 4]) -> bool {
    let (x, y) = ((r[0] + r[2]) / 2., (r[1] + r[3]) / 2.);
    rows.iter().any(|a| x > a[0] - TOL && x < a[2] + TOL && y > a[1] - TOL && y < a[3] + TOL)
}
fn page_of(document: &Document, index: usize) -> Result<Page, ErrorBody> {
    pdfcraft_model::pages(document).into_iter().nth(index).ok_or_else(bad)
}
/// Annotations (not popups) with their places.
fn placed(document: &Document, page: &Page) -> Result<Vec<(usize, Dict, [f64; 4])>, ErrorBody> {
    let mut out = vec![];
    for (n, entry) in crate::annotations::entries(document, page)?.iter().enumerate() {
        let dict = crate::annotations::dict_for(document, entry)?;
        if dict.name(b"Subtype") == Some(b"Popup") {
            continue;
        }
        let r = rect_of(document, dict.get(b"Rect"))
            .ok_or_else(|| refused("paragraph_move_annotation", "An annotation on this page has no readable bounds."))?;
        out.push((n, dict, r));
    }
    Ok(out)
}
/// A new width re-sets the rows without carrying links or notes along, so a paragraph that has any is refused.
pub(crate) fn resize_guard(document: &Document, index: usize, shown: [f64; 4]) -> Result<(), ErrorBody> {
    let page = page_of(document, index)?;
    for (_, _, r) in placed(document, &page)? {
        if overlap(crate::overlay::displayed_box(&page, document, r)?, shown, 0.5) {
            return Err(refused(
                "paragraph_resize_annotation",
                "A link or comment lies on this paragraph and cannot follow a new line layout; nothing was changed.",
            ));
        }
    }
    Ok(())
}

pub struct Move {
    page: usize,
    /// The paragraph's rows, page space.
    rows: Vec<[f64; 4]>,
    size: f64,
    /// Page-space offset.
    by: [f64; 2],
    lines: Value,
    align: Value,
    moved: Mutex<Vec<(usize, Dict)>>,
}

impl Move {
    /// `old` is the paragraph as `reflow::describe` reads it; `move` is in displayed page points, y down.
    pub fn parse(document: &Document, command: &Map<String, Value>, old: &Value, control: Option<&ExecutionControl>) -> Result<Self, ErrorBody> {
        let invalid = |m: &str| ErrorBody::new(dfv_pdf_protocol::errors::INVALID_ARGUMENT, m);
        let index = command.get("page").and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok()).ok_or_else(bad)?;
        let by = command
            .get("move")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .and_then(|a| Some([a[0].as_f64()?, a[1].as_f64()?]))
            .filter(|d| d.iter().all(|v| v.is_finite() && v.abs() <= 14400.))
            .ok_or_else(|| invalid("Give the paragraph move as two numbers."))?;
        if command.get("new_text") != old.get("text") || command.get("width").is_some_and(|v| !v.is_null()) {
            return Err(refused("paragraph_move_with_edit", "Apply the text or width change first, then move the paragraph."));
        }
        let rows = Rewrite::parse(document, command, control, false)?.row_boxes().ok_or_else(|| {
            refused("paragraph_move_marker", "This paragraph has a list marker drawn apart from its text, so it is not moved.")
        })?;
        let page = page_of(document, index)?;
        let v = page.view_matrix(document);
        let by = [v[0] * by[0] - v[2] * by[1], v[1] * by[0] - v[3] * by[1]];
        let size = old["size"].as_f64().ok_or_else(bad)?;
        Ok(Self { page: index, rows, size, by, lines: old["lines"].clone(), align: old["align"].clone(), moved: Mutex::new(vec![]) })
    }
    pub fn old_box(&self, document: &Document) -> Result<[f64; 4], ErrorBody> {
        crate::overlay::displayed_box(&page_of(document, self.page)?, document, union(&self.rows))
    }
    fn after_rows(&self) -> Vec<[f64; 4]> {
        self.rows.iter().map(|r| shifted(*r, self.by)).collect()
    }
    /// Which text runs are the paragraph's, after every refusal that the page's drawing can give.
    fn runs(&self, document: &Document, page: &Page, s: &Scanned) -> Result<Vec<bool>, ErrorBody> {
        let shown = |b: [f64; 4]| crate::overlay::displayed_box(page, document, b).unwrap_or(b);
        let new = self.after_rows();
        let slack = 0.15 * self.size;
        let mut seg = vec![None::<bool>; s.segs.len()];
        let mut found = vec![false; self.rows.len()];
        for item in s.items.iter().filter(|i| !i.background && !i.neutral) {
            let b = item.bbox;
            let text = item.kind == Kind::Text;
            let mine = text && inside(&self.rows, b);
            if mine {
                let [x, y] = [(b[0] + b[2]) / 2., (b[1] + b[3]) / 2.];
                for (row, hit) in self.rows.iter().zip(&mut found) {
                    *hit |= x > row[0] - TOL && x < row[2] + TOL && y > row[1] - TOL && y < row[3] + TOL;
                }
                let moved = shifted(b, self.by);
                if item.shaped || item.pattern || item.clip.is_some_and(|c| {
                    let all = union(&[b, moved]);
                    c[0] > all[0] || c[1] > all[1] || c[2] < all[2] || c[3] < all[3]
                }) {
                    return Err(refused("paragraph_clip", "The paragraph would be cut by a clipped area; nothing was changed."));
                }
                if !self.rows.iter().any(|r| b[0] >= r[0] - self.size && b[2] <= r[2] + self.size) {
                    return Err(unclear("text", shown(b)));
                }
            } else {
                // Something on a row's own line or under it: a marker, a rule, a box, a picture.
                let y = (b[1] + b[3]) / 2.;
                let beside = self.rows.iter().any(|r| if text {
                    y > r[1] && y < r[3] && b[0] < r[2] + 2. * self.size && b[2] > r[0] - 2. * self.size
                } else {
                    overlap(b, *r, 0.)
                });
                if beside {
                    return Err(unclear(item.kind.name(), shown(b)));
                }
                if new.iter().any(|r| overlap(b, *r, if text { slack } else { 0. })) {
                    return Err(named("paragraph_obstacle", "The paragraph would overlap other content; nothing was changed.", item.kind.name(), shown(b)));
                }
            }
            if let Some(n) = item.seg {
                if seg[n].is_some_and(|old| old != mine) {
                    return Err(unclear("text", shown(b)));
                }
                seg[n] = Some(mine);
            }
        }
        if found.iter().any(|f| !f) {
            return Err(unclear("text", shown(union(&self.rows))));
        }
        Ok(seg.into_iter().map(|m| m == Some(true)).collect())
    }
    fn annotations(&self, document: &Document, page: &Page) -> Result<Vec<(usize, Dict)>, ErrorBody> {
        let refuse = |r| named("paragraph_move_annotation", "A link, comment or field here cannot move with the paragraph; nothing was changed.", "annotation", r);
        let entries = crate::annotations::entries(document, page)?;
        let near = union(&self.rows);
        let tol = 0.4 * self.size;
        let new = self.after_rows();
        let mut out = vec![];
        for (n, mut dict, r) in placed(document, page)? {
            let on = self.rows.iter().any(|a| overlap(r, *a, 0.15 * self.size));
            if !on {
                if new.iter().any(|a| overlap(r, *a, 0.15 * self.size)) {
                    return Err(refuse(r));
                }
                continue;
            }
            if r[0] < near[0] - tol || r[1] < near[1] - tol || r[2] > near[2] + tol || r[3] > near[3] + tol
                || matches!(dict.name(b"Subtype"), Some(b"Widget") | None)
                || entries[n].as_ref().is_some_and(|e| pdfcraft_model::pages(document).iter().filter(|p| p.obj != page.obj).any(|p| {
                    crate::annotations::entries(document, p).is_ok_and(|all| all.iter().any(|o| o.as_ref() == Some(e)))
                }))
            {
                return Err(refuse(r));
            }
            // shortcut: a note's popup window keeps its place; move it too if a viewer shows it far from the note.
            for key in [b"Rect".as_slice(), b"QuadPoints", b"Vertices", b"L", b"CL"] {
                if let Some(value) = dict.get(key).cloned() {
                    dict.set(key.to_vec(), offset(document, &value, self.by));
                }
            }
            if let Some(Object::Array(lists)) = dict.get(b"InkList").cloned() {
                dict.set(b"InkList".to_vec(), Object::Array(lists.iter().map(|v| offset(document, v, self.by)).collect()));
            }
            out.push((n, dict));
        }
        Ok(out)
    }
}

impl Mutation for Move {
    fn label(&self) -> &str {
        "text.reflow"
    }
    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        if self.by.iter().all(|v| v.abs() < 0.01) {
            return Ok(None);
        }
        let page = page_of(document, self.page)?;
        let new = self.after_rows();
        let (crop, to) = (page.crop(document), union(&new));
        if to[0] < crop[0] || to[1] < crop[1] || to[2] > crop[2] || to[3] > crop[3] {
            return Err(refused("paragraph_page_bounds", "The paragraph would extend beyond the page crop."));
        }
        if self.rows.iter().any(|r| cell_span(document, &page, *r).is_some()) {
            return Err(refused("paragraph_move_table", "This paragraph stands in a table cell and stays with its table."));
        }
        let s = scan(document, &page, control)
            .map_err(|_| refused("paragraph_move_unsupported", "The page is drawn in a way that text cannot be moved on it; nothing was changed."))?;
        let want = self.runs(document, &page, &s)?;
        // shortcut: tag layout boxes and bookmarks aimed at the paragraph keep their old place; map them when that shows.
        let changed = self.annotations(document, &page)?;
        let ops = s.pieces.parse().ops;
        let edits = text_shifts(&s.segs, &ops, &want, self.by)?.into_iter().map(|(range, _, bytes)| (range, bytes));
        let records = crate::reflow::moved_records(document, self.page, &self.rows, self.by);
        let streams = s.pieces.splice(edits);
        put(document, &page, streams)?;
        if let Some(records) = records {
            crate::reflow::save(document, self.page, records)?;
        }
        crate::flow::move_memos(document, &page, &self.rows, self.by)?;
        let objects = crate::flow::relink(document, &page, changed.clone(), vec![])?;
        *self.moved.lock().map_err(|_| bad())? = changed;
        let size = self.size;
        let width = to[2] - to[0];
        let shown = crate::overlay::displayed_box(&page, document, [to[0], to[1] - 0.1 * size, to[2], to[3]])?;
        let fields = json!({"reason":"Paragraph moved.","lines":self.lines,"flow":{"valid":true,"box":shown,"lines":self.lines,"block":false,
            "layout":{"width":width,"align":self.align,"size":size,"lines":self.lines,"display_align":null}}});
        Ok(Some(Staged {
            allowed: AllowedChanges { objects, new_objects: true, pages: [self.page].into_iter().collect(), moves_text: true, ..Default::default() },
            fields: fields.as_object().cloned().unwrap_or_default(),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let flaw = || failure("paragraph_readback", "The moved paragraph did not read back exactly.");
        let old = crate::text_edit::source_lines(before, self.page)?;
        let mut new = crate::text_edit::source_lines(after, self.page)?.into_iter().map(Some).collect::<Vec<_>>();
        if old.len() != new.len() {
            return Err(flaw());
        }
        for line in &old {
            let want = if inside(&self.rows, line.rect) { shifted(line.rect, self.by) } else { line.rect };
            let found = new.iter_mut().find(|n| {
                n.as_ref().is_some_and(|n| n.text == line.text && n.font == line.font && n.color == line.color
                    && n.rect.iter().zip(want).all(|(a, b)| (a - b).abs() < 0.05))
            });
            *found.ok_or_else(flaw)? = None;
        }
        let (a, b) = (page_of(before, self.page)?, page_of(after, self.page)?);
        crate::flow::links_kept((before, &a), (after, &b), self.moved.lock().map_err(|_| bad())?.clone(), vec![])?;
        let pad = 0.4 * self.size;
        let all = union(&[union(&self.rows), union(&self.after_rows())]);
        let region = [all[0] - pad, all[1] - pad, all[2] + pad, all[3] + pad];
        crate::text_edit::pixel_guard(before, after, self.page, crate::overlay::displayed_box(&a, before, region)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_with(body: &str) -> Document {
        let font = "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";
        Document::open(std::sync::Arc::new(crate::formula_tests::pdf_custom("", font, body))).unwrap()
    }
    fn baselines(document: &Document) -> Vec<(String, [f64; 2])> {
        crate::text_edit::source_lines(document, 0).unwrap().iter().map(|l| (l.text.clone(), l.baseline())).collect()
    }
    fn moving(document: &Document, by: [f64; 2]) -> Result<Document, String> {
        let p = page_of(document, 0).unwrap();
        let line = &crate::text_edit::source_lines(document, 0).unwrap()[0];
        let at = crate::overlay::displayed_box(&p, document, line.rect).unwrap();
        let (x, y) = ((at[0] + at[2]) / 2., (at[1] + at[3]) / 2.);
        let old = crate::reflow::describe(document, 0, x, y, None).map_err(|e| e.reason)?;
        let command = json!({"page":0,"x":x,"y":y,"new_text":old["text"],"move":by});
        let edit = Move::parse(document, command.as_object().unwrap(), &old, None).map_err(|e| e.reason)?;
        let mut out = document.clone();
        edit.apply(&mut out, None).map_err(|e| e.reason)?;
        let bytes = pdfcraft_cos::write_incremental(&out, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let out = Document::open(std::sync::Arc::new(bytes)).unwrap();
        edit.check(document, &out).map_err(|e| e.reason)?;
        Ok(out)
    }

    #[test]
    fn a_paragraph_moves_whole_and_the_rest_stays() {
        let doc = page_with("BT /F1 10 Tf 20 150 Td (alpha beta gamma delta) Tj 0 -12 Td (epsilon zeta eta theta) Tj 0 -90 Td (far away) Tj ET");
        let moved = moving(&doc, [15., 20.]).unwrap();
        for ((a, p), (b, q)) in baselines(&doc).iter().zip(baselines(&moved).iter()) {
            assert_eq!(a, b);
            let want = if a == "far away" { *p } else { [p[0] + 15., p[1] - 20.] };
            assert!((q[0] - want[0]).abs() < 0.05 && (q[1] - want[1]).abs() < 0.05);
        }
    }
    #[test]
    fn a_move_onto_other_text_or_off_the_page_refuses() {
        let doc = page_with("BT /F1 10 Tf 20 150 Td (alpha beta gamma delta) Tj 0 -90 Td (far away) Tj ET");
        assert_eq!(moving(&doc, [0., 90.]).unwrap_err(), "paragraph_obstacle");
        assert_eq!(moving(&doc, [-100., 0.]).unwrap_err(), "paragraph_page_bounds");
    }
}
