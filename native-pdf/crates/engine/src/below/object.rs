//! A picture or shape that changed size, was cropped or deleted: what stands below it keeps its distance to it.
//! The edit itself is `page_objects::Edit`; the move is the one paragraphs use, with every check it has.
use super::*;
use crate::page_objects::Edit;

/// The edit alone, or with what is below moved.
enum Done {
    Alone,
    /// The picture changed first: the page after that, and as it must read back once the rest moved up.
    Up(Box<Document>, chain::Expected),
    /// Room was made first: the page after that.
    Down(Box<Document>),
}
pub(crate) struct Following {
    edit: Edit,
    done: Mutex<Done>,
}

fn overlap(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] < b[2] - 0.5 && a[2] > b[0] + 0.5
}

/// The page's layout, where art that runs to the bottom edge, or a wide low bar that ends the page, also is footer.
fn ground(s: &Scanned, band: &Band) -> Result<Layout, ErrorBody> {
    let l = layout(s, band, &[], None)?;
    let seen = s.items.iter().filter(|i| !i.background && !i.neutral && !i.blank);
    let low = seen.clone().map(|i| i.bbox[1]).fold(f64::MAX, f64::min);
    let foot = seen
        .filter(|i| matches!(i.kind, Kind::Shape | Kind::Picture | Kind::Form | Kind::Shading) && i.bbox[3] <= band.bottom + 0.5)
        .map(|i| i.bbox)
        .filter(|b| {
            let (wide, high) = (b[2] - b[0] >= 0.5 * (s.crop[2] - s.crop[0]), b[3] - b[1]);
            b[1] <= s.crop[1] + 1. || wide && high > 2. && high <= 4. * band.size && b[1] <= low + 0.5
        })
        .map(|b| b[3])
        .fold(l.zone, f64::max);
    if foot <= l.zone { return Ok(l); }
    Ok(Layout { clear: 1.5 * band.size, ..layout(s, band, &[], Some(foot))? })
}

impl Following {
    pub(crate) fn new(edit: Edit) -> Self {
        Self { edit, done: Mutex::new(Done::Alone) }
    }
    /// The object's old place as the band whose underside things stand below, and how far they go down (up when negative).
    fn need(&self, s: &Scanned) -> Option<(Band, f64)> {
        let (old, new) = self.edit.bounds()?;
        let height = match new {
            None => old[1] - old[3],
            // Only moved: it goes alone.
            Some(n) if [0, 1].iter().all(|k| (n[k + 2] - n[*k] - old[k + 2] + old[*k]).abs() < 0.5) => return None,
            Some(n) => old[1] - n[1],
        };
        let mut sizes = s.items.iter().filter(|i| i.kind == Kind::Text && !i.neutral && i.size > 0.).map(|i| i.size).collect::<Vec<_>>();
        sizes.sort_by(f64::total_cmp);
        let size = sizes.get(sizes.len() / 2).copied().unwrap_or(10.);
        let x = new.filter(|_| height > 0.).map_or([old[0], old[2]], |n| [old[0].min(n[0]), old[2].max(n[2])]);
        (height.abs() >= 0.5).then_some((Band { x, top: old[3], bottom: old[1], size }, height))
    }
    /// How far up, at most `height`, before something that stays (text beside the picture, a second picture) is
    /// closer than the object itself was.
    fn free(&self, s: &Scanned, band: &Band, height: f64) -> Result<f64, ErrorBody> {
        let l = ground(s, band)?;
        let own = self.edit.bounds().and_then(|b| b.1);
        let is_own = |b: &[f64; 4]| own.is_some_and(|o| o.iter().zip(b).all(|(p, q)| (p - q).abs() < 0.1));
        let (mut moving, mut fixed) = (vec![], vec![]);
        for i in s.items.iter().filter(|i| !i.background && !i.neutral) {
            match classify(i.bbox, &l, band, "") {
                Class::Move => moving.push(i.bbox),
                Class::Footer => {}
                _ if i.blank || is_own(&i.bbox) => {}
                _ => fixed.push(i.bbox),
            }
        }
        // A frame or panel around the object and what is below it: they stay inside.
        let around = |f: &[f64; 4], m: &[f64; 4]| f[0] <= m[0].min(band.x[0]) + 1. && f[2] >= m[2].max(band.x[1]) - 1. && f[1] <= m[1] + 0.5 && f[3] >= band.top - 0.5;
        let top = moving.iter().map(|m| m[3]).fold(f64::MIN, f64::max);
        let gap = (band.bottom - top).max(0.);
        let room = moving.iter().flat_map(|m| fixed.iter().filter(|f| overlap(f, m) && f[3] > m[3] && !around(f, m)).map(move |f| f[1] - m[3] - gap.min((f[1] - m[3]).max(0.)))).fold(height, f64::min);
        Ok(room.max(0.))
    }
    fn follow(&self, pristine: &Document, control: Option<&ExecutionControl>) -> Result<Option<(Document, Staged, Done)>, ErrorBody> {
        let index = self.edit.page;
        let page = chain::page_at(pristine, index)?;
        if page.rotation(pristine) != 0 {
            return Err(bad());
        }
        let mut changed = pristine.clone();
        let Some(staged) = self.edit.apply(&mut changed, control)? else { return Ok(None) };
        let scanned = scan(pristine, &page, control)?;
        let Some((band, height)) = self.need(&scanned) else { return Ok(None) };
        let (result, mut staged, shift, height, done) = if height < 0. {
            let changed = saved(&changed)?;
            let scanned = scan(&changed, &chain::page_at(&changed, index)?, control)?;
            let up = self.free(&scanned, &band, -height)?;
            if up < 0.5 {
                return Err(refused("below_object_unclear", "Something beside the picture stays, so the text below has no room to move up."));
            }
            let (result, shift) = lowered_page(&changed, index, &band, -up, control, None, None, Some(&ground(&scanned, &band)?))?;
            let expected = chain::Expected::page(result.clone(), index);
            (result, staged, shift, -up, Done::Up(Box::new(changed), expected))
        } else {
            let (shifted, shift) = lowered_page(pristine, index, &band, height, control, None, None, Some(&ground(&scanned, &band)?))?;
            let wanted = self.edit.bounds();
            let mut result = shifted.clone();
            let Some(staged) = self.edit.apply(&mut result, control)? else { return Ok(None) };
            // The same object, not one that now lies under the pointer.
            if self.edit.bounds() != wanted {
                return Err(bad());
            }
            (result, staged, shift, height, Done::Down(Box::new(shifted)))
        };
        staged.allowed.objects.extend(shift.objects.iter().copied());
        staged.allowed.moves_text = true;
        let moved = crate::overlay::displayed_box(&page, pristine, shift.area)?;
        let mut region = staged.fields.get("region").and_then(Value::as_array).and_then(|a| <[f64; 4]>::try_from(a.iter().filter_map(Value::as_f64).collect::<Vec<_>>()).ok()).ok_or_else(bad)?;
        hull(&mut region, moved[0], moved[1]);
        hull(&mut region, moved[2], moved[3]);
        staged.fields.insert("region".into(), json!(region));
        staged.fields.insert("moved_below".into(), json!({"height": height, "objects": shift.moved, "box": moved}));
        Ok(Some((result, staged, done)))
    }
}
impl Mutation for Following {
    fn label(&self) -> &str {
        self.edit.label()
    }
    fn apply(&self, document: &mut Document, control: Option<&ExecutionControl>) -> Result<Option<Staged>, ErrorBody> {
        *self.done.lock().map_err(|_| bad())? = Done::Alone;
        let blocked = match self.follow(document, control) {
            Ok(Some((result, staged, done))) => {
                *document = result;
                *self.done.lock().map_err(|_| bad())? = done;
                return Ok(Some(staged));
            }
            Ok(None) => None,
            Err(e) => Some(e),
        };
        if let Some(control) = control { control.check()?; }
        // The object's own change does not depend on the rest: it is made alone, and the answer says so.
        let staged = self.edit.apply(document, control)?;
        Ok(staged.map(|mut s| {
            if let Some(why) = blocked.filter(|why| why.reason != "below_nothing") {
                s.fields.insert("below_blocked".into(), json!({"reason": why.reason, "message": why.message, "object": why.details.get("object"), "at": why.details.get("at")}));
            }
            s
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        match &*self.done.lock().map_err(|_| bad())? {
            Done::Alone => self.edit.check(before, after),
            Done::Up(changed, expected) => {
                self.edit.check(before, changed)?;
                expected.check(after)
            }
            Done::Down(shifted) => self.edit.check(shifted, after),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 400 x 300: a line above, a picture-like box 40..160 x 150..230 (displayed 70..150), two rows below it, a page number.
    fn page(extra: &str) -> Document {
        page_on("", extra)
    }
    fn page_on(under: &str, extra: &str) -> Document {
        let content = format!(
            "{under}BT /F1 12 Tf 40 250 Td (above it) Tj ET\nq 0.5 g 40 150 120 80 re f Q\nBT /F1 12 Tf 40 130 Td (first row below) Tj 0 -14 Td (second row below) Tj ET\nBT /F1 12 Tf 200 20 Td (7) Tj ET\n{extra}"
        );
        let font = "<< /Font << /F1 << /Type /Font /Subtype /Type1 /BaseFont /Helvetica >> >> >>";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 400 300] /Resources {font} /Contents 4 0 R >>"),
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        ];
        let (mut out, mut offsets) = (b"%PDF-1.7\n".to_vec(), vec![]);
        for (n, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", n + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        offsets.iter().for_each(|o| out.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes()));
        out.extend_from_slice(format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        Document::open(std::sync::Arc::new(out)).unwrap()
    }
    /// The baselines (page space) by text, and what the edit answered; every check passed.
    fn run(doc: &Document, command: Value) -> (std::collections::BTreeMap<String, f64>, Map<String, Value>) {
        let m = Following::new(Edit::new(0, command.as_object().unwrap()));
        let mut out = doc.clone();
        let staged = m.apply(&mut out, None).unwrap().unwrap();
        let after = saved(&out).unwrap();
        m.check(doc, &after).unwrap();
        (crate::text_edit::source_lines(&after, 0).unwrap().iter().map(|l| (l.text.trim().to_owned(), l.baseline()[1])).collect(), staged.fields)
    }
    fn at(lines: &std::collections::BTreeMap<String, f64>, text: &str) -> f64 {
        lines[text]
    }
    #[test]
    fn rows_below_follow_a_smaller_larger_and_deleted_object() {
        let doc = page("");
        let base = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [50, 70, 170, 150]})).0;
        // Moved only: nothing follows.
        for (rect, by) in [([40, 70, 100, 110], -40.), ([40, 70, 190, 170], 20.)] {
            let (lines, fields) = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": rect}));
            for row in ["first row below", "second row below"] {
                assert!((at(&base, row) - at(&lines, row) - by).abs() < 0.1, "{rect:?} {row}: {lines:?} {base:?}");
            }
            for row in ["above it", "7"] {
                assert!((at(&base, row) - at(&lines, row)).abs() < 0.1, "{row} moved");
            }
            assert!((fields["moved_below"]["height"].as_f64().unwrap() - by).abs() < 0.1);
        }
        let (lines, _) = run(&doc, json!({"action": "delete", "point": [100, 110]}));
        assert!((at(&lines, "first row below") - at(&base, "first row below") - 80.).abs() < 0.1);
    }
    #[test]
    fn a_blank_beside_the_object_and_a_panel_around_it_hold_nothing_back() {
        let doc = page("BT /F1 12 Tf 158 146 Td ( ) Tj ET\nBT /F1 12 Tf 40 102 Td (a third row that runs on) Tj ET\n");
        let (_, fields) = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 100, 110]}));
        assert!((fields.get("moved_below").unwrap_or_else(|| panic!("{fields:?}"))["height"].as_f64().unwrap() + 40.).abs() < 0.1, "{fields:?}");
        let doc = page_on("q 0 0 1 RG 30 90 340 150 re S Q\n", "");
        let (_, fields) = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 100, 110]}));
        assert!((fields.get("moved_below").unwrap_or_else(|| panic!("{fields:?}"))["height"].as_f64().unwrap() + 40.).abs() < 0.1, "{fields:?}");
    }
    #[test]
    fn art_at_the_bottom_edge_and_a_closing_bar_stay() {
        // Art down to the edge with a line on it, and a bar with a line on it: neither moves, the rows above them do.
        for foot in ["q 0.8 0.9 1 rg 0 0 400 100 re f Q\n", "q 0.4 0 0.1 rg 40 14 320 20 re f Q\n"] {
            let doc = page_on(foot, "BT /F1 12 Tf 40 60 Td (on it) Tj ET\n");
            let base = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [50, 70, 170, 150]})).0;
            let before = scan(&doc, &chain::page_at(&doc, 0).unwrap(), None).unwrap().items.iter().find(|i| i.kind == Kind::Shape).unwrap().bbox;
            let m = Following::new(Edit::new(0, json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 100, 110]}).as_object().unwrap()));
            let mut out = doc.clone();
            let staged = m.apply(&mut out, None).unwrap().unwrap();
            let after = saved(&out).unwrap();
            m.check(&doc, &after).unwrap();
            assert!(staged.fields.contains_key("moved_below"), "{:?}", staged.fields);
            let now = scan(&after, &chain::page_at(&after, 0).unwrap(), None).unwrap().items.iter().find(|i| i.kind == Kind::Shape).unwrap().bbox;
            assert_eq!(before, now, "{foot}");
            let lines = run(&after, json!({"action": "transform", "point": [70, 90], "rect": [45, 70, 105, 110]})).0;
            assert!((at(&lines, "first row below") - at(&base, "first row below") - 40.).abs() < 0.1);
            assert!((at(&lines, "7") - at(&base, "7")).abs() < 0.1);
        }
    }
    #[test]
    fn rows_stay_under_what_stands_beside_the_object_or_without_room() {
        // A second box beside it, over the same rows, ends 30 above: they may go up by 30 only.
        let doc = page("q 0.7 g 170 180 60 50 re f Q\nBT /F1 12 Tf 150 130 Td (wide wide wide) Tj ET\n");
        let (_, fields) = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 100, 110]}));
        assert!((fields["moved_below"]["height"].as_f64().unwrap() + 30.).abs() < 0.1, "{fields:?}");
        // Level with it: they stay, and the answer says why.
        let doc = page("q 0.7 g 170 150 60 80 re f Q\nBT /F1 12 Tf 150 130 Td (wide wide wide) Tj ET\n");
        let (_, fields) = run(&doc, json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 100, 110]}));
        assert_eq!(fields["below_blocked"]["reason"], "below_object_unclear");
        // Growing into the page number is no room.
        let (_, fields) = run(&page(""), json!({"action": "transform", "point": [100, 110], "rect": [40, 70, 340, 270], "stretch": true}));
        assert_eq!(fields["below_blocked"]["reason"], "below_bottom_margin");
    }
}
