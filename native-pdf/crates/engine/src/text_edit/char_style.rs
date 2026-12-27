//! P7-1 character styling of a selection: size, underline, superscript/subscript or baseline shift,
//! character spacing and horizontal scaling, together with the colour, bold and italic that
//! `text.style` already gives. The show operators holding the selection are split at character
//! boundaries and only the selected slice is drawn in the new state, which is put back afterwards, so
//! the text before it is untouched and the text after it either moves along (as one line of a word
//! processor does) or, with `keep_positions`, stays exactly where it was.
//!
//! Verification does not trust the line reader: every glyph of the page is read back from the content
//! operators before and after, so unselected glyphs are proved to keep their face, size, spacing,
//! colour and place, and selected ones to have exactly the requested state.
use super::*;
use crate::sim_style::{Edit, Rule, Show, Site};
use pdfcraft_content::{Op, num};
use pdfcraft_fonts::pdf::Metrics;
use std::collections::{BTreeSet, HashMap};

/// The keys that route a `text.style` command here rather than to the whole-line colour/face path.
const KEYS: [&str; 6] = ["size", "underline", "script", "rise", "char_spacing", "h_scale"];
/// A script is set at this share of the size, raised or lowered by these shares of the size it had.
const SCRIPT_SIZE: f64 = 0.65;
const RAISE: f64 = 0.33;
const LOWER: f64 = 0.14;
/// An underline sits this far below the baseline and is this thick, both shares of the size.
const BAR_DROP: f64 = 0.12;
const BAR_THICK: f64 = 0.05;
const EPS: f64 = 1e-9;

/// Whether `text.style` asks for more than colour, bold and italic.
pub(super) fn wants(command: &Map<String, Value>) -> bool {
    KEYS.iter().any(|k| command.get(*k).is_some_and(|v| !v.is_null()))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Script {
    Super,
    Sub,
    Normal,
}

/// What a command asks for; sizes, rise and spacing are in displayed points.
#[derive(Clone, Debug, Default)]
struct Request {
    size: Option<f64>,
    rise: Option<f64>,
    spacing: Option<f64>,
    scale: Option<f64>,
    underline: Option<bool>,
    script: Option<Script>,
    keep: bool,
    bold: bool,
    italic: bool,
    color: Option<[f64; 3]>,
}

fn ranged(command: &Map<String, Value>, key: &str, lo: f64, hi: f64) -> Result<Option<f64>, ErrorBody> {
    match command.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|v| v.is_finite() && (lo..=hi).contains(v))
            .map(Some)
            .ok_or_else(|| bad(&format!("`{key}` must be a number from {lo} to {hi}."))),
    }
}

impl Request {
    fn parse(command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let (bold, italic, color) = style_args(command)?;
        let flag = |key: &str| command.get(key).and_then(Value::as_bool);
        let script = match command.get("script").filter(|v| !v.is_null()) {
            None => None,
            Some(v) => Some(match v.as_str() {
                Some("super") => Script::Super,
                Some("sub") => Script::Sub,
                Some("normal") => Script::Normal,
                _ => return Err(bad("`script` is \"super\", \"sub\" or \"normal\".")),
            }),
        };
        let request = Self {
            size: ranged(command, "size", 0.5, 1000.)?,
            rise: ranged(command, "rise", -1000., 1000.)?,
            spacing: ranged(command, "char_spacing", -100., 100.)?,
            scale: ranged(command, "h_scale", 10., 500.)?,
            underline: flag("underline"),
            script,
            keep: flag("keep_positions").unwrap_or(false),
            bold,
            italic,
            color,
        };
        if request.script.is_some() && request.rise.is_some() {
            return Err(bad("Give either `script` or `rise`, not both."));
        }
        Ok(request)
    }
}

/// One line's selected show operators, as `pick` found them.
struct Sel {
    line: usize,
    bbox: [f64; 4],
    picked: Vec<Picked>,
}

/// The lines and show operators a selection reaches (`rects`, or the line under `x`, `y`).
fn select(
    document: &Document,
    command: &Map<String, Value>,
    rendered: &PageText,
    control: Option<&ExecutionControl>,
) -> Result<(usize, Vec<Sel>), ErrorBody> {
    checkpoint(control)?;
    let page = command
        .get("page")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .ok_or_else(|| bad("Give a valid text-edit page."))?;
    let pages = pdfcraft_model::pages(document);
    let p = pages.get(page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
    let (w, h) = p.display_size(document);
    if !w.is_finite() || !h.is_finite() || w.ceil() * h.ceil() > MAX_PIXELS as f64 {
        return Err(limit());
    }
    preflight(document, p, control)?;
    let lines = source_lines(document, page)?;
    let overlay = crate::overlay::own_text(document, page, rendered, control)?;
    let spans = overlay["spans"].as_array().ok_or_else(unsupported)?;
    if spans.len() != lines.len() {
        return Err(unsupported());
    }
    let boxes = spans.iter().map(|s| box_value(&s["bbox"]).ok()).collect::<Vec<_>>();
    let rects = match command.get("rects").filter(|v| !v.is_null()) {
        Some(value) => value
            .as_array()
            .filter(|a| !a.is_empty() && a.len() <= 400)
            .ok_or_else(|| bad("Give a nonempty bounded selection."))?
            .iter()
            .map(box_value)
            .collect::<Result<Vec<_>, _>>()?,
        None => {
            let (x, y) = (number(command, "x")?, number(command, "y")?);
            let line = boxes.iter().flatten().find(|b| contains(**b, x, y));
            vec![*line.ok_or_else(|| refused("no_editable_text", "No editable source text was found at that selection."))?]
        }
    };
    let mut hits: Vec<(usize, [f64; 4])> = boxes
        .iter()
        .enumerate()
        .filter_map(|(i, b)| b.map(|b| (i, b)))
        .filter(|(_, b)| rects.iter().any(|sel| intersection(*sel, *b) > 0.))
        .collect();
    hits.sort_by_key(|h| h.0);
    // Neighbouring lines' boxes touch; boxes that mostly cover each other are overprinted runs.
    for (i, a) in hits.iter().enumerate() {
        if hits[i + 1..]
            .iter()
            .any(|b| intersection(a.1, b.1) > 0.5 * area(a.1).min(area(b.1)))
        {
            return Err(refused(
                "text_edit_ambiguous",
                "Overlapping source runs need an ownership adapter before editing.",
            ));
        }
    }
    let mut sels = Vec::new();
    for (line, bbox) in hits {
        checkpoint(control)?;
        let old = &lines[line];
        if !old.decodable || old.text.len() > MAX_TEXT {
            return Err(unsupported());
        }
        let picked = pick(document, p, old, &rects, control)?;
        if picked.is_empty() {
            continue;
        }
        if formula_run(&lines, old) && !body_script(&lines, old) {
            return Err(refused(
                "formula_not_editable",
                "That is part of a formula (math symbols, scripts or operators); the editor changes the text beside it, not the formula.",
            ));
        }
        rewritable(document, p, old.rect, old.size, control)?;
        sels.push(Sel { line, bbox, picked });
    }
    if sels.is_empty() {
        return Err(refused("no_editable_text", "No editable text in that selection."));
    }
    if sels.iter().map(|s| s.picked.len()).sum::<usize>() > MAX_STYLED_RUNS {
        return Err(limit());
    }
    Ok((page, sels))
}

/// Whether `a` and `b` are the same state of a glyph to a thousandth of a point.
fn same(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-3
}

/// A show operator's own glyphs: where each is drawn and in what state.
#[derive(Clone, Debug)]
struct Glyph {
    show: usize,
    /// Along the operator, text space.
    rel: f64,
    text: String,
    bytes: Vec<u8>,
    font: Vec<u8>,
    size: f64,
    /// Character spacing as displayed (points) and horizontal scale (percent).
    tc: f64,
    tz: f64,
    /// The fill colour operators, and the colour they give when it is a plain one.
    fill: Vec<u8>,
    rgb: Option<[f64; 3]>,
    /// Page space: where the glyph starts, where its advance ends and its baseline.
    x: f64,
    x1: f64,
    y: f64,
}

/// The operators that set a fill colour, as bytes; no operator is the default black.
fn fill_key(fill: &[Op]) -> Vec<u8> {
    if fill.is_empty() {
        pdfcraft_content::serialize_ops(&[Op::new("g", vec![num(0.)])])
    } else {
        pdfcraft_content::serialize_ops(fill)
    }
}

fn rgb_of(fill: &[Op]) -> Option<[f64; 3]> {
    match fill {
        [] => Some([0.; 3]),
        [op] if op.is("g") => op.num(0).map(|g| [g; 3]),
        [op] if op.is("rg") => Some([op.num(0)?, op.num(1)?, op.num(2)?]),
        _ => None,
    }
}

fn glyphs(shows: &[Show]) -> Vec<Glyph> {
    let mut out = Vec::new();
    for show in shows {
        let (Some(at), Some(parts), Some((font, tf))) = (show.at, &show.parts, &show.font) else {
            continue;
        };
        let size = tf * (at[0] * at[3] - at[1] * at[2]).abs().sqrt();
        let tc = show.spacing.0 * show.spacing.2 * at[0].hypot(at[1]);
        for (bytes, text, x0, x1) in parts.glyphs() {
            out.push(Glyph {
                show: show.index,
                rel: x0,
                text,
                bytes,
                font: font.clone(),
                size,
                tc,
                tz: show.spacing.2 * 100.,
                fill: fill_key(&show.fill),
                rgb: rgb_of(&show.fill),
                x: at[0] * x0 + at[4],
                x1: at[0] * x1 + at[4],
                y: at[1] * x0 + at[5],
            });
        }
    }
    out
}

/// The visual line each show belongs to: shows with no positioning operator between them continue one
/// another, so a change of width in one moves the next.
fn chains(ops: &[Op], shows: &[Show]) -> HashMap<usize, usize> {
    let (mut out, mut chain, mut fresh) = (HashMap::new(), 0, true);
    let mut at = shows.iter().map(|s| s.index).peekable();
    for (i, op) in ops.iter().enumerate() {
        if matches!(op.op.as_slice(), b"Td" | b"TD" | b"T*" | b"Tm" | b"BT" | b"ET" | b"'" | b"\"") {
            fresh = true;
        }
        if at.peek() == Some(&i) {
            if fresh {
                chain += 1;
                fresh = false;
            }
            out.insert(i, chain);
            at.next();
        }
    }
    out
}

/// How a thin bar under text reads: which rule of the page it is and how it relates to a selection.
struct Found {
    rule: usize,
    /// Wholly the selection's own, ends within a third of an em of it.
    own: bool,
    /// Runs under at least nine tenths of the selection.
    covers: bool,
}

/// The underline of the selection `[x0, x1]` with baseline `y` and size `size`, as the paragraph
/// reader takes an underline: a thin bar a little below the baseline.
fn find_bar(rules: &[Rule], [x0, x1]: [f64; 2], y: f64, size: f64) -> Option<Found> {
    rules
        .iter()
        .enumerate()
        .find(|(_, r)| {
            let drop = (y - r.y) / size;
            drop > -0.05
                && drop < 0.35
                && r.thick <= size * 0.15
                && r.x[0] < x1
                && r.x[1] > x0
                && r.x[1].min(x1) - r.x[0].max(x0) > 0.5 * (x1 - x0)
        })
        .map(|(rule, r)| Found {
            rule,
            own: r.x[0] > x0 - size * 0.35 && r.x[1] < x1 + size * 0.35,
            covers: r.x[1].min(x1) - r.x[0].max(x0) >= 0.9 * (x1 - x0),
        })
}

/// The operators of a bar this editor drew (`q`, colour, `[] 0 d 0 J`, width, `m l S`, `Q`) with their
/// wrapper, so taking the bar off leaves nothing behind; any other bar is just its own path operators.
fn own_bar(ops: &[Op], bar: &std::ops::Range<usize>) -> std::ops::Range<usize> {
    sim_style::styled_bar(ops, bar).unwrap_or_else(|| bar.clone())
}

/// A bar to draw, in page space: its two ends, its height and its thickness.
#[derive(Clone, Copy, Debug)]
struct Bar {
    x: [f64; 2],
    y: f64,
    thick: f64,
}

/// What became of one selected show operator, to prove afterwards.
#[derive(Clone, Debug)]
struct RunInfo {
    show: usize,
    /// The selected stretch along the operator, text space.
    b: (f64, f64),
    /// Its change in width, in page units; later text of the line moves by the sum of these.
    delta_page: f64,
    /// The state it is drawn in, as displayed and as the glyphs read back.
    size: f64,
    tc: f64,
    tz: f64,
    /// Where its baseline moves, page space.
    shift: [f64; 2],
    face: Option<String>,
    fill: Option<[f64; 3]>,
    outlined: bool,
    /// The visual line it is on.
    chain: usize,
}

struct Planned {
    jobs: Vec<(Site, Vec<Op>)>,
    extra: Vec<Edit>,
    runs: Vec<RunInfo>,
    added: Vec<Bar>,
    removed: Vec<(Bar, bool)>,
    notes: Vec<String>,
    delta: f64,
}

pub struct CharMutation {
    page: usize,
    request: Request,
    cuts: Vec<Cut>,
    notes: Vec<String>,
    source_box: [f64; 4],
}

/// One selected operator's new state and the operators that draw it.
struct RunPlan {
    ops: Vec<Op>,
    changed: bool,
    delta: f64,
    tf: f64,
    tf2: f64,
    rise: f64,
    rise2: f64,
    tc2: f64,
    th2: f64,
    sx: f64,
    sy: f64,
}

impl CharMutation {
    pub fn parse(
        document: &Document,
        command: &Map<String, Value>,
        rendered: &PageText,
        control: Option<&ExecutionControl>,
    ) -> Result<Self, ErrorBody> {
        let request = Request::parse(command)?;
        let (page, sels) = select(document, command, rendered, control)?;
        let pages = pdfcraft_model::pages(document);
        let lines = source_lines(document, page)?;
        let (mut cuts, mut notes, mut source_box) = (Vec::new(), Vec::new(), None::<[f64; 4]>);
        for sel in &sels {
            let old = &lines[sel.line];
            if sel.picked.iter().any(|p| p.site.bold() || p.site.italic()) {
                return Err(refused(
                    "text_style_simulated_line",
                    "This line already carries simulated bold or italic; undo it before changing its size or spacing.",
                ));
            }
            let cut = if request.bold || request.italic {
                let (cut, found) = plan_cut(
                    document,
                    &pages[page],
                    (sel.line, old, sel.bbox),
                    &sel.picked,
                    (request.bold, request.italic),
                    false,
                )?
                .ok_or_else(unsupported)?;
                for note in found {
                    if !notes.contains(&note) {
                        notes.push(note);
                    }
                }
                cut
            } else {
                Cut {
                    line: sel.line,
                    old: old.clone(),
                    bbox: sel.bbox,
                    runs: sel.picked.iter().map(|p| p.run.clone()).collect(),
                    swap: None,
                    sim_bold: false,
                    want: (old.bold, old.italic),
                }
            };
            source_box = Some(source_box.map_or(sel.bbox, |b| union(b, sel.bbox)));
            cuts.push(cut);
        }
        Ok(Self {
            page,
            request,
            cuts,
            notes,
            source_box: source_box.ok_or_else(unsupported)?,
        })
    }

    /// The new state of the selected part of one show operator and the operators that draw it.
    fn plan_run(
        &self,
        document: &Document,
        page: &Page,
        (cut, run): (&Cut, &CutRun),
        site: &Site,
        parts: &Parts,
    ) -> Result<RunPlan, ErrorBody> {
        let req = &self.request;
        let (name, tf) = site.font().cloned().ok_or_else(unsupported)?;
        let (tc, tw, th) = site.spacing();
        let rise = site.rise();
        let m = sim_style::mul(site.tm(), site.ctm());
        let (sx, sy) = (m[0].hypot(m[1]), (m[0] * m[3] - m[1] * m[2]).abs().sqrt());
        if !(sx > 1e-9 && sy > 1e-9 && tf > 0. && th > 0.) {
            return Err(refused("text_style_run_unsupported", "This text has no readable scale."));
        }
        let (mut tf2, mut rise2) = (tf, rise);
        // A script already raised or lowered keeps its size; only a plain run is made smaller.
        let basis = if rise == 0. { tf } else { tf / SCRIPT_SIZE };
        let shrunk = if rise == 0. { tf * SCRIPT_SIZE } else { tf };
        match req.script {
            Some(Script::Super) => (tf2, rise2) = (shrunk, RAISE * basis),
            Some(Script::Sub) => (tf2, rise2) = (shrunk, -LOWER * basis),
            Some(Script::Normal) => rise2 = 0.,
            None => {}
        }
        if let Some(size) = req.size {
            tf2 = size / sy;
        }
        if let Some(r) = req.rise {
            rise2 = r / sy;
        }
        let th2 = req.scale.map_or(th, |p| p / 100.);
        let tc2 = req.spacing.map_or(tc, |c| c / (th2 * sx));
        if !(tf2 > 0. && tf2.is_finite() && rise2.is_finite() && tc2.is_finite()) {
            return Err(bad("The requested size, rise or spacing is not usable."));
        }
        let resource = cut.swap.clone();
        // The kerning just before the first selected letter stays with the text before it, in its own state.
        let [head, mid, tail] = parts.split_replace(run.lo, run.hi);
        let resource_name = std::str::from_utf8(&name).map_err(|_| unsupported())?;
        let old_metrics = Metrics::from_dict(document, &fallback::font_dict(document, page, resource_name)?);
        let new_metrics = resource
            .as_ref()
            .map(|r| fallback::font_dict(document, page, r).map(|d| crate::edit_metrics::Metrics::from_dict(document, &d)))
            .transpose()?;
        let mut middle = mid.clone();
        if let Some(metrics) = &new_metrics {
            let codes = metrics.encode(&parts.text(run.lo, run.hi)).ok_or_else(unsupported)?;
            middle = vec![partial::string(codes)];
        }
        let advance = |metrics: &Metrics, size: f64, tc: f64, th: f64, items: &[Object]| {
            partial::show(items.to_vec())
                .and_then(|op| Parts::read(metrics, size, (tc, tw, th), &op, false).ok())
                .map(|p| p.total_advance())
                .ok_or_else(unsupported)
        };
        let delta = advance(new_metrics.as_deref().unwrap_or(&old_metrics), tf2, tc2, th2, &middle)?
            - advance(&old_metrics, tf, tc, th, &mid)?;
        let (mut before, mut after) = sim_style::wrap(site, tf2, cut.sim_bold, false, req.color);
        if let Some(resource) = &resource {
            before.insert(0, partial::font_op(resource.as_bytes(), tf2));
            after.push(partial::font_op(&name, tf));
        } else if !same(tf2, tf) {
            before.push(partial::font_op(&name, tf2));
            after.push(partial::font_op(&name, tf));
        }
        if !same(tc2, tc) {
            before.push(Op::new("Tc", vec![num(tc2)]));
            after.push(Op::new("Tc", vec![num(tc)]));
        }
        if !same(th2, th) {
            before.push(Op::new("Tz", vec![num(th2 * 100.)]));
            after.push(Op::new("Tz", vec![num(th * 100.)]));
        }
        if !same(rise2, rise) {
            before.push(Op::new("Ts", vec![num(rise2)]));
            after.push(Op::new("Ts", vec![num(rise)]));
        }
        // The kerning that gives back the width the selection gained or lost, so what follows stays put.
        let hold = (req.keep && delta.abs() > EPS)
            .then(|| Op::new("TJ", vec![Object::Array(vec![num(delta * 1000. / (tf * th))])]));
        let changed = !same(tf2, tf)
            || !same(tc2, tc)
            || !same(th2, th)
            || !same(rise2, rise)
            || cut.swap.is_some()
            || cut.sim_bold
            || req.color.is_some_and(|c| c != cut.old.color);
        let ops = [partial::show_any(head)]
            .into_iter()
            .flatten()
            .chain(before)
            .chain(partial::show(middle))
            .chain(after)
            .chain(hold)
            .chain(partial::show_any(tail))
            .collect();
        Ok(RunPlan { ops, changed, delta, tf, tf2, rise, rise2, tc2, th2, sx, sy })
    }

    /// Everything the edit does to the page content, read from `document` alone.
    fn plan(&self, document: &Document, control: Option<&ExecutionControl>) -> Result<Planned, ErrorBody> {
        let pages = pdfcraft_model::pages(document);
        let page = pages.get(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        preflight(document, page, control)?;
        let lines = source_lines(document, self.page)?;
        let (_, ops, shows, rules, _) = sim_style::scan(document, page, control)?;
        let chain_of = chains(&ops, &shows);
        let mut sites = Vec::new();
        for cut in &self.cuts {
            let current = lines.get(cut.line).ok_or_else(unsupported)?;
            if !unchanged_line(&cut.old, current) {
                return Err(refused(
                    "text_edit_source_changed",
                    "The source text changed before editing; nothing was applied.",
                ));
            }
            for run in &cut.runs {
                checkpoint(control)?;
                let (site, parts) = if let Some(index) = run.op {
                    let site = sim_style::locate_run(document, page, &cut.old, control, index)?;
                    let parts = Parts::run(document, page, &site, false)?;
                    (site, parts)
                } else {
                    let site = sim_style::locate(document, page, &cut.old, control)?;
                    let parts = Parts::new(document, page, &cut.old, &site, false)?;
                    (site, parts)
                };
                sites.push((cut, run, site, parts));
            }
        }
        sites.sort_by_key(|s| s.2.index());
        let req = &self.request;
        let mut planned = Planned {
            jobs: vec![],
            extra: vec![],
            runs: vec![],
            added: vec![],
            removed: vec![],
            notes: self.notes.clone(),
            delta: 0.,
        };
        let mut shift: HashMap<usize, f64> = HashMap::new();
        let mut taken = BTreeSet::new();
        for (cut, run, site, parts) in sites {
            let plan = self.plan_run(document, page, (cut, run), &site, &parts)?;
            let show = shows.iter().find(|s| s.index == site.index());
            let (Some(at), Some(_)) = (show.and_then(|s| s.at), show.and_then(|s| s.parts.as_ref())) else {
                return Err(refused("text_style_run_unsupported", "The place of this text could not be read."));
            };
            let chain = *chain_of.get(&site.index()).ok_or_else(unsupported)?;
            let b = parts.bounds(run.lo, run.hi);
            // Page units by which earlier selections on this visual line move this one.
            let carried = if req.keep { 0. } else { *shift.get(&chain).unwrap_or(&0.) };
            let delta_page = plan.delta * at[0];
            if !req.keep {
                *shift.entry(chain).or_default() += delta_page;
            }
            let eff = plan.tf2 * plan.sy;
            let rise_shift = [(plan.rise2 - plan.rise) * at[2], (plan.rise2 - plan.rise) * at[3]];
            let old_x = [at[0] * b.0 + at[4], at[0] * b.1 + at[4]];
            let old_y = at[1] * b.0 + at[5];
            // The bar this text would have now; an underline that is only its own follows it there.
            let upright = at[1].abs() < 1e-6 && at[0] > 0. && at[3] > 0.;
            let x = old_x[0] + carried + rise_shift[0];
            let bar = Bar {
                x: [x, x + at[0] * ((b.1 - b.0) + plan.delta)],
                y: old_y + rise_shift[1] - BAR_DROP * eff,
                thick: (BAR_THICK * eff).clamp(0.05, 1.4),
            };
            let found = find_bar(&rules, old_x, old_y, plan.tf * plan.sy);
            let follows = |f: &Found| {
                let r = &rules[f.rule];
                f.own && upright && ((r.x[0] - bar.x[0]).abs() > 0.1 || (r.x[1] - bar.x[1]).abs() > 0.1 || (r.y - bar.y).abs() > 0.1)
            };
            let (mut remove, mut draw) = (false, false);
            match (req.underline, &found) {
                (Some(false), Some(f)) => {
                    if !f.own {
                        return Err(refused(
                            "text_style_underline_shared",
                            "The underline here runs on past the selection, so it cannot be taken off just this part. Select all of what it underlines.",
                        ));
                    }
                    remove = true;
                }
                (Some(true), Some(f)) => (remove, draw) = (follows(f), follows(f) || !f.covers),
                (Some(true), None) => draw = true,
                (None, Some(f)) => (remove, draw) = (follows(f), follows(f)),
                (Some(false), None) | (None, None) => {}
            }
            let mut anchored = false;
            if remove && let Some(f) = &found && taken.insert(f.rule) {
                let r = &rules[f.rule];
                let span = own_bar(&ops, &r.ops);
                planned.extra.push((ops[span.start].span.start..ops[span.end - 1].span.end, sim_style::bytes_of(&[])));
                planned.removed.push((Bar { x: r.x, y: r.y, thick: r.thick }, r.line));
                anchored = true;
            }
            if draw {
                let ctm = site.ctm();
                let plain = ctm[1].abs() < 1e-9 && ctm[2].abs() < 1e-9 && ctm[0] > 0. && ctm[3] > 0.;
                let (true, true, Some(end)) = (upright, plain, site.text_object_end()) else {
                    return Err(refused(
                        "text_style_underline_unsupported",
                        "An underline is drawn only under upright text in a plain text object; this text is not, so nothing was changed.",
                    ));
                };
                let to_user = |x: f64, y: f64| vec![num((x - ctm[4]) / ctm[0]), num((y - ctm[5]) / ctm[3])];
                let bar_ops = [Op::new("q", vec![])]
                    .into_iter()
                    .chain(site.stroke_like_fill(req.color))
                    .chain([
                        Op::new("d", vec![Object::Array(vec![]), num(0.)]),
                        Op::new("J", vec![num(0.)]),
                        Op::new("w", vec![num(bar.thick / ctm[3])]),
                        Op::new("m", to_user(bar.x[0], bar.y)),
                        Op::new("l", to_user(bar.x[1], bar.y)),
                        Op::new("S", vec![]),
                        Op::new("Q", vec![]),
                    ])
                    .collect::<Vec<_>>();
                planned.extra.push((end.end..end.end, sim_style::bytes_of(&bar_ops)));
                planned.added.push(bar);
                anchored = true;
            }
            // A link along the line that is not held would stay where the words it covers were.
            if !req.keep && delta_page.abs() > 0.05 {
                let band = [old_y - 0.3 * eff, old_y + 1.0 * eff];
                if crate::flow::links_of(document, page)?
                    .iter()
                    .any(|(_, _, r)| r[1] < band[1] && r[3] > band[0] && r[2] > old_x[0] - 0.5)
                {
                    return Err(refused(
                        "text_style_link_beside",
                        "A link on this line would not move with the text after the selection. Keep the text after it where it is (keep_positions), or style a word that is not beside a link.",
                    ));
                }
            }
            if plan.changed {
                planned.runs.push(RunInfo {
                    show: site.index(),
                    b,
                    delta_page,
                    size: eff,
                    tc: plan.tc2 * plan.th2 * plan.sx,
                    tz: plan.th2 * 100.,
                    shift: rise_shift,
                    face: cut.swap.clone(),
                    fill: req.color,
                    outlined: cut.sim_bold,
                    chain,
                });
                planned.delta += delta_page;
                planned.jobs.push((site, plan.ops));
            } else if anchored {
                // A bar edit rides on the page content; the run itself is written as it was.
                let same = vec![site.op().clone()];
                planned.jobs.push((site, same));
            }
        }
        Ok(planned)
    }

    fn reason(&self) -> String {
        let r = &self.request;
        let words = [
            (r.size.is_some(), "size"),
            (r.script.is_some(), "script"),
            (r.rise.is_some(), "baseline"),
            (r.underline.is_some(), "underline"),
            (r.spacing.is_some(), "character spacing"),
            (r.scale.is_some(), "horizontal scale"),
            (r.bold, "bold"),
            (r.italic, "italic"),
            (r.color.is_some(), "colour"),
        ]
        .into_iter()
        .filter_map(|(on, word)| on.then_some(word))
        .collect::<Vec<_>>()
        .join(" and ");
        std::iter::once(format!("Applied {words} to the selected text."))
            .chain(self.notes.iter().cloned())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl Mutation for CharMutation {
    fn label(&self) -> &str {
        "text.style"
    }

    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let planned = self.plan(document, control)?;
        // Nothing to write when every selected run is already drawn as asked.
        if planned.jobs.is_empty() && planned.extra.is_empty() {
            return Ok(None);
        }
        let pages = pdfcraft_model::pages(document);
        let page = pages.get(self.page).ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        let (delta, notes) = (planned.delta, planned.notes.clone());
        sim_style::replace_with(document, page, &planned.jobs, planned.extra)?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects: BTreeSet::from([page.obj.num]),
                new_objects: true,
                pages: [self.page].into_iter().collect(),
                moves_text: true,
                ..Default::default()
            },
            fields: Map::from_iter([
                ("reason".into(), json!(self.reason())),
                ("font".into(), json!(self.cuts[0].old.base_font)),
                ("delta".into(), json!((delta * 100.).round() / 100.)),
                ("notes".into(), json!(notes)),
            ]),
        }))
    }

    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let bad = |message: &str| failure("text_edit_style", message);
        let planned = self.plan(before, None)?;
        let (old_pages, new_pages) = (pdfcraft_model::pages(before), pdfcraft_model::pages(after));
        if old_pages.len() != new_pages.len() {
            return Err(failure("text_edit_pages", "Text editing changed the page structure."));
        }
        for (index, (a, b)) in old_pages.iter().zip(&new_pages).enumerate() {
            if a.obj != b.obj {
                return Err(failure("text_edit_pages", "Text editing changed a page identity."));
            }
            let (mut ad, mut bd) = (a.dict.clone(), b.dict.clone());
            if index == self.page {
                for key in [&b"Contents"[..], b"Resources", b"Annots"] {
                    ad.remove(key);
                    bd.remove(key);
                }
                if fallback::resource_snapshot(before, a) != fallback::resource_snapshot(after, b) {
                    return Err(failure(
                        "text_edit_fonts",
                        "Text editing changed a source font or unrelated resource.",
                    ));
                }
            }
            if !crate::subset_extend::same_dict(ad, bd) {
                return Err(failure(
                    "text_edit_page_attributes",
                    "Text editing changed unrelated page attributes.",
                ));
            }
        }
        let (old_page, new_page) = (&old_pages[self.page], &new_pages[self.page]);
        crate::flow::links_kept((before, old_page), (after, new_page), vec![], vec![])?;
        wrappers_kept(before, after, self.page)?;
        // Every glyph of the page, read from the operators: before and after must spell the same text.
        let (_, ops, shows, rules, _) = sim_style::scan(before, old_page, None)?;
        let (_, new_ops, new_shows, new_rules, _) = sim_style::scan(after, new_page, None)?;
        let (old, new) = (glyphs(&shows), glyphs(&new_shows));
        if old.len() != new.len() || old.iter().zip(&new).any(|(a, b)| a.text != b.text) {
            return Err(bad("The styled text did not read back exactly."));
        }
        let chain_of = chains(&ops, &shows);
        let req = &self.request;
        let run_of = |g: &Glyph| {
            planned
                .runs
                .iter()
                .find(|r| r.show == g.show && g.rel >= r.b.0 - 1e-6 && g.rel < r.b.1 - 1e-6)
        };
        let mut selected = vec![false; old.len()];
        let mut moved = vec![false; old.len()];
        for (k, (a, b)) in old.iter().zip(&new).enumerate() {
            let own = run_of(a);
            // Later text of the line moves with every earlier selection on it, unless it is held.
            let carried: f64 = if req.keep {
                0.
            } else {
                planned
                    .runs
                    .iter()
                    .filter(|r| {
                        Some(r.chain) == chain_of.get(&a.show).copied()
                            && (r.show, r.b.0) < (a.show, a.rel)
                            && own.is_none_or(|o| (o.show, o.b.0) != (r.show, r.b.0))
                    })
                    .map(|r| r.delta_page)
                    .sum()
            };
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            match own {
                None => {
                    if a.font != b.font
                        || a.bytes != b.bytes
                        || !same(a.size, b.size)
                        || !same(a.tc, b.tc)
                        || !same(a.tz, b.tz)
                        || a.fill != b.fill
                        || (dx - carried).abs() > 0.02
                        || dy.abs() > 0.02
                    {
                        return Err(bad("Text outside the selection moved or changed style."));
                    }
                    moved[k] = dx.abs() > 0.01;
                }
                Some(r) => {
                    let face = r.face.as_ref().map(|f| f.as_bytes()).unwrap_or(a.font.as_slice());
                    let colour_ok = match r.fill {
                        Some(c) => b.rgb.is_some_and(|g| g.iter().zip(c).all(|(x, y)| (x - y).abs() < 1e-3)),
                        None => a.fill == b.fill,
                    };
                    // Where the selection starts is proved; the letters after it follow its own width.
                    let first = k == 0 || run_of(&old[k - 1]).is_none_or(|p| (p.show, p.b.0) != (r.show, r.b.0));
                    if b.font != face
                        || (r.face.is_none() && a.bytes != b.bytes)
                        || !same(b.size, r.size)
                        || !same(b.tc, r.tc)
                        || !same(b.tz, r.tz)
                        || !colour_ok
                        || (dy - r.shift[1]).abs() > 0.05
                        || (first && (dx - carried - r.shift[0]).abs() > 0.05)
                    {
                        return Err(bad("The requested character style did not read back exactly."));
                    }
                    selected[k] = true;
                    moved[k] = true;
                }
            }
        }
        // A selection ends where its width change puts it.
        for r in planned.runs.iter().filter(|r| r.face.is_none()) {
            let inside = |g: &Glyph| g.show == r.show && g.rel >= r.b.0 - 1e-6 && g.rel < r.b.1 - 1e-6;
            let (Some(i), Some(j)) = (old.iter().position(inside), old.iter().rposition(inside)) else {
                continue;
            };
            if ((new[j].x1 - new[i].x) - ((old[j].x1 - old[i].x) + r.delta_page)).abs() > 0.05 {
                return Err(bad("A styled stretch has not the width it should have."));
            }
        }
        // Styled text may not run into text beside it that did not move with it.
        let boxed = |g: &Glyph| [g.x, g.y - 0.3 * g.size, g.x1.max(g.x + 0.01), g.y + 0.85 * g.size];
        let overlap = |a: [f64; 4], b: [f64; 4]| {
            let (w, h) = (a[2].min(b[2]) - a[0].max(b[0]), a[3].min(b[3]) - a[1].max(b[1]));
            if w > 0. && h > 0. { w * h / area(a).min(area(b)).max(1e-9) } else { 0. }
        };
        for k in (0..old.len()).filter(|k| selected[*k]) {
            let (a, b) = (&old[k], &new[k]);
            for j in (0..old.len()).filter(|j| !selected[*j]) {
                let (c, d) = (&old[j], &new[j]);
                if (d.y - b.y).abs() < 2. * b.size
                    && (d.x - b.x).abs() < 4. * b.size.max(d.size)
                    && overlap(boxed(b), boxed(d)) > 0.3
                    && overlap(boxed(a), boxed(c)) <= 0.3
                {
                    return Err(refused(
                        "text_style_overlap",
                        "The restyled text would run into text beside it that stays where it is; nothing was changed.",
                    ));
                }
            }
        }
        // Outlined bold is drawn once for every run that asked for it.
        let outlines = |ops: &[Op]| ops.iter().filter(|op| op.is("Tr") && op.num(0) == Some(2.)).count();
        if outlines(&new_ops) != outlines(&ops) + planned.runs.iter().filter(|r| r.outlined).count() {
            return Err(bad("The simulated bold did not read back exactly."));
        }
        // Underlines read back as exactly the ones that were drawn or taken away.
        let at = |r: &Rule, bar: &Bar, tolerance: f64| {
            (r.x[0] - bar.x[0]).abs() < tolerance
                && (r.x[1] - bar.x[1]).abs() < tolerance
                && (r.y - bar.y).abs() < tolerance
        };
        if new_rules.len() + planned.removed.len() != rules.len() + planned.added.len()
            || planned.removed.iter().any(|(bar, line)| new_rules.iter().any(|r| r.line == *line && at(r, bar, 0.05)))
            || !planned.added.iter().all(|bar| new_rules.iter().any(|r| r.line && at(r, bar, 0.3)))
        {
            return Err(bad("The underlines did not read back exactly."));
        }
        // The second reader still spells the same words.
        let mut renderer = None;
        let mut spell = |document: &Document| -> Result<String, ErrorBody> {
            let layer = crate::render::extract_text(document, &mut renderer, self.page, None)?;
            Ok(layer.glyphs.iter().flat_map(|g| g.text.chars()).filter(|c| !c.is_whitespace()).collect())
        };
        if spell(before)? != spell(after)? {
            return Err(failure("text_edit_text", "The page's text did not read back as before."));
        }
        // Only the styled places may differ in pixels: the selection, what moved with it and the bars.
        let mut region = self.source_box;
        let cover = |g: &Glyph| [g.x - 0.2 * g.size, g.y - 0.35 * g.size, g.x1 + 0.2 * g.size, g.y + 1.05 * g.size];
        let (w, h) = new_page.display_size(after);
        let outside = |r: [f64; 4]| (-r[0]).max(r[2] - w).max(-r[1]).max(r[3] - h).max(0.);
        for (k, (a, b)) in old.iter().zip(&new).enumerate().filter(|(k, _)| moved[*k]) {
            let (was, now) = (
                crate::overlay::displayed_box(old_page, before, cover(a))?,
                crate::overlay::displayed_box(new_page, after, cover(b))?,
            );
            if selected[k] && outside(now) > outside(was) + 0.5 {
                return Err(refused(
                    "text_edit_overflow",
                    "The restyled text would be drawn outside the page. Nothing was changed.",
                ));
            }
            region = union(union(region, was), now);
        }
        for bar in planned.added.iter().chain(planned.removed.iter().map(|(bar, _)| bar)) {
            let pad = bar.thick + 1.;
            let bar_box = [bar.x[0] - pad, bar.y - pad, bar.x[1] + pad, bar.y + pad];
            region = union(region, crate::overlay::displayed_box(old_page, before, bar_box)?);
        }
        pixel_guard(before, after, self.page, region)
    }
}

/// What a selection looks like now, for the controls: the same value for all of it, or `null` and the
/// name under `mixed`.
pub(super) fn probe(
    document: &Document,
    params: &Map<String, Value>,
    rendered: &PageText,
    geo: &str,
    control: Option<&ExecutionControl>,
) -> Result<Value, ErrorBody> {
    let (page, sels) = match select(document, params, rendered, control) {
        Ok(found) => found,
        Err(error) if error.reason == "no_editable_text" => return Ok(json!({"found": false, "geo": geo})),
        Err(error) => return Err(error),
    };
    let pages = pdfcraft_model::pages(document);
    let p = &pages[page];
    let lines = source_lines(document, page)?;
    let (_, _, shows, rules, _) = sim_style::scan(document, p, control)?;
    let round = |v: f64| json!((v * 100.).round() / 100.);
    let names = ["size", "font", "bold", "italic", "color", "underline", "rise", "char_spacing", "h_scale"];
    let mut rows: Vec<[Value; 9]> = Vec::new();
    let (mut real_bold, mut real_italic) = (true, true);
    for sel in &sels {
        let old = &lines[sel.line];
        let text = sel.picked.iter().map(|p| p.parts.text(p.run.lo, p.run.hi)).collect::<String>();
        real_bold &= fallback::sibling(document, p, &old.font, &text, true, old.italic).is_ok();
        real_italic &= fallback::sibling(document, p, &old.font, &text, old.bold, true).is_ok();
        for pick in &sel.picked {
            let site = &pick.site;
            let Some(at) = shows.iter().find(|s| s.index == site.index()).and_then(|s| s.at) else {
                return Err(refused("text_style_run_unsupported", "The place of this text could not be read."));
            };
            let (tf, (tc, _, th)) = (site.font().map_or(0., |f| f.1), site.spacing());
            let sy = (at[0] * at[3] - at[1] * at[2]).abs().sqrt();
            let b = pick.parts.bounds(pick.run.lo, pick.run.hi);
            let x = [at[0] * b.0 + at[4], at[0] * b.1 + at[4]];
            let under = find_bar(&rules, x, at[1] * b.0 + at[5], tf * sy).is_some_and(|f| f.covers);
            rows.push([
                round(tf * sy),
                json!(old.base_font),
                json!(old.bold || site.bold()),
                json!(old.italic || site.italic()),
                json!(old.color),
                json!(under),
                round(site.rise() * sy),
                round(tc * th * at[0].hypot(at[1])),
                round(th * 100.),
            ]);
        }
    }
    let mut out = Map::new();
    let mut mixed = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let first = &rows[0][i];
        if rows.iter().all(|r| &r[i] == first) {
            out.insert((*name).into(), first.clone());
        } else {
            out.insert((*name).into(), Value::Null);
            mixed.push(*name);
        }
    }
    out.insert("mixed".into(), json!(mixed));
    out.insert("runs".into(), json!(rows.len()));
    out.insert("lines".into(), json!(sels.len()));
    out.insert("real_bold".into(), json!(real_bold));
    out.insert("real_italic".into(), json!(real_italic));
    Ok(json!({"found": true, "geo": geo, "char_style": out}))
}

/// A short raised, lowered or smaller run in the page's body family (its bold included) is styled body text
/// (a superscript or a word someone set smaller), not math: TeX scripts come in a math font or a smaller
/// design size (CMR7 beside CMR10), which are other families.
pub(super) fn body_script(lines: &[TextLine], line: &TextLine) -> bool {
    let mut by_family = std::collections::HashMap::<String, usize>::new();
    for l in lines {
        *by_family.entry(fallback::family(&l.base_font)).or_default() += l.text.trim().chars().count();
    }
    let body = by_family.into_iter().max_by_key(|(f, n)| (*n, f.clone())).map(|(f, _)| f);
    !line.italic && body.is_some_and(|b| b == fallback::family(&line.base_font))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::{Dict, Stream};
    use pdfcraft_render::text::TextGlyph;

    /// Helvetica at 12 points with every glyph 500 wide: each character advances 6 points.
    const TWO_LINES: &str = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line of text) Tj 1 0 0 1 10 180 Tm (Second line here) Tj ET";

    fn make(content: &str, bold_face: bool) -> (Document, PageText) {
        let mut document = Document::new_empty();
        let page = pdfcraft_organize::insert_blank_page(&mut document, 0, 300., 300.).unwrap();
        let face = |base: &str| {
            let mut font = Dict::new();
            font.set(b"Type".to_vec(), Object::name("Font"));
            font.set(b"Subtype".to_vec(), Object::name("Type1"));
            font.set(b"BaseFont".to_vec(), Object::name(base));
            font.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
            font.set(b"FirstChar".to_vec(), Object::Int(0));
            font.set(b"LastChar".to_vec(), Object::Int(255));
            font.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
            Object::Dict(font)
        };
        let mut fonts = Dict::new();
        fonts.set(b"Body".to_vec(), face("Helvetica"));
        if bold_face {
            fonts.set(b"BodyB".to_vec(), face("Helvetica-Bold"));
        }
        let mut resources = Dict::new();
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        let stream = document.add(Object::Stream(Stream::from_raw(Dict::new(), content.as_bytes().to_vec())));
        document
            .update_dict(page, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources));
                d.set(b"Contents".to_vec(), Object::Ref(stream));
            })
            .unwrap();
        reopened(&document)
    }

    /// Verification compares reopened bytes, so every test starts from reopened bytes.
    fn reopened(document: &Document) -> (Document, PageText) {
        let bytes = pdfcraft_cos::write_incremental(document, &pdfcraft_cos::SaveOptions::default()).unwrap();
        let document = Document::open(std::sync::Arc::new(bytes)).unwrap();
        let page = pdfcraft_model::pages(&document).remove(0);
        let glyphs: Vec<_> = source_lines(&document, 0)
            .unwrap()
            .iter()
            .map(|line| {
                let [x0, y0, x1, y1] = crate::overlay::displayed_box(&page, &document, line.rect).unwrap().map(|v| v as f32);
                TextGlyph {
                    // The renderer gives letters, so a run's leading or trailing space is never part of its match.
                    text: line.text.trim().to_owned(),
                    rect: [x0, y0, x1, y1],
                    quad: [[x0, y0], [x1, y0], [x1, y1], [x0, y1]],
                    direction: [1., 0.],
                }
            })
            .collect();
        let text = PageText {
            line_of: (0..glyphs.len()).map(|i| i as u32).collect(),
            space_before: vec![false; glyphs.len()],
            glyphs,
        };
        (document, text)
    }

    /// The rectangle holding the centres of characters `first..=last` of a line at `baseline`.
    fn chars(first: usize, last: usize, baseline: f64) -> [f64; 4] {
        let shown = 300. - baseline;
        [10. + 6. * first as f64 + 1., shown - 10., 10. + 6. * last as f64 + 5., shown + 5.]
    }

    fn style(before: &Document, rendered: &PageText, rects: &[[f64; 4]], more: Value) -> Result<CharMutation, ErrorBody> {
        let mut command = json!({"kind": "text.style", "page": 0, "rects": rects});
        command.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        assert!(crate::text_edit::is_character_style(command.as_object().unwrap()));
        CharMutation::parse(before, command.as_object().unwrap(), rendered, None)
    }

    /// Apply to a copy, write, reopen and check; the reopened document and its text layer. The verified
    /// document the edit started from is the same bytes afterwards, which is what undo returns to.
    fn written(before: &Document, mutation: &CharMutation) -> (Document, PageText) {
        let original = before.bytes().clone();
        let mut candidate = before.clone();
        mutation.apply(&mut candidate, None).unwrap().unwrap();
        let (after, text) = reopened(&candidate);
        mutation.check(before, &after).unwrap();
        assert_eq!(*before.bytes(), original);
        (after, text)
    }

    fn table(document: &Document) -> Vec<Glyph> {
        let page = pdfcraft_model::pages(document).remove(0);
        let (_, _, shows, ..) = sim_style::scan(document, &page, None).unwrap();
        glyphs(&shows)
    }

    fn bars(document: &Document) -> Vec<Rule> {
        let page = pdfcraft_model::pages(document).remove(0);
        sim_style::scan(document, &page, None).unwrap().3
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 0.02
    }

    fn word_size_change(keep: bool) -> (Vec<Glyph>, Vec<Glyph>) {
        let (before, text) = make(TWO_LINES, false);
        // "line" is characters 6 to 9 of the first line.
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"size": 8., "keep_positions": keep})).unwrap();
        let (after, _) = written(&before, &mutation);
        (table(&before), table(&after))
    }

    #[test]
    fn a_size_change_closes_up_the_rest_of_the_line_or_keeps_it_in_place() {
        let (old, new) = word_size_change(false);
        for (i, (a, b)) in old.iter().zip(&new).enumerate() {
            match i {
                6..=9 => assert!(close(b.size, 8.) && close(b.x, a.x + if i == 6 { 0. } else { (i - 6) as f64 * -2. }), "glyph {i}"),
                10..=17 => assert!(close(b.x, a.x - 8.) && close(b.size, 12.), "the rest of the line moves up by the 8 points the word lost: glyph {i}"),
                _ => assert!(close(b.x, a.x) && close(b.y, a.y) && close(b.size, a.size), "glyph {i} stays"),
            }
        }
        let (old, new) = word_size_change(true);
        for (i, (a, b)) in old.iter().zip(&new).enumerate() {
            assert!(close(b.size, if (6..10).contains(&i) { 8. } else { 12. }), "glyph {i}");
            assert!(close(b.x, a.x) || (7..=9).contains(&i), "held: glyph {i} stays where it was");
        }
    }

    #[test]
    fn a_size_over_runs_of_different_sizes_and_faces_sets_every_run_and_keeps_each_face() {
        let content = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (Hello) Tj /BodyB 8 Tf (big) Tj /Body 12 Tf (world) Tj ET";
        let (before, text) = make(content, true);
        assert_eq!(source_lines(&before, 0).unwrap().len(), 3);
        let mutation = style(&before, &text, &[[0., 90., 200., 110.]], json!({"size": 10.})).unwrap();
        let (after, _) = written(&before, &mutation);
        assert!(table(&after).iter().all(|g| close(g.size, 10.)));
        let lines = source_lines(&after, 0).unwrap();
        assert_eq!(lines.iter().map(|l| (l.text.as_str(), l.bold)).collect::<Vec<_>>(), [("Hello", false), ("big", true), ("world", false)]);
    }

    #[test]
    fn a_superscript_is_smaller_and_raised_and_each_step_can_be_undone_by_the_next() {
        let (before, text) = make(TWO_LINES, false);
        let first = table(&before);
        // The last "t" of the first line.
        let up = style(&before, &text, &[chars(17, 17, 200.)], json!({"script": "super"})).unwrap();
        let (raised, text) = written(&before, &up);
        let g = &table(&raised)[17];
        assert!(close(g.size, 7.8) && close(g.y, first[17].y + 3.96) && close(g.x, first[17].x));
        // Back to the plain baseline, then to the plain size: the page reads as it first did.
        let level = style(&raised, &text, &[chars(17, 17, 203.96)], json!({"script": "normal"})).unwrap();
        let (level, text) = written(&raised, &level);
        let full = style(&level, &text, &[chars(17, 17, 200.)], json!({"size": 12.})).unwrap();
        let (full, _) = written(&level, &full);
        for (a, b) in first.iter().zip(table(&full)) {
            assert!(close(a.x, b.x) && close(a.y, b.y) && close(a.size, b.size) && a.text == b.text);
        }
    }

    #[test]
    fn a_subscript_goes_below_the_baseline_and_a_raised_script_is_not_shrunk_twice() {
        let (before, text) = make(TWO_LINES, false);
        let first = table(&before);
        let down = style(&before, &text, &[chars(17, 17, 200.)], json!({"script": "sub"})).unwrap();
        let (lowered, text) = written(&before, &down);
        let g = &table(&lowered)[17];
        assert!(close(g.size, 7.8) && close(g.y, first[17].y - 0.14 * 12.));
        let up = style(&lowered, &text, &[chars(17, 17, 198.32)], json!({"script": "super"})).unwrap();
        let (raised, _) = written(&lowered, &up);
        assert!(close(table(&raised)[17].size, 7.8), "already small, so only the baseline moves");
    }

    #[test]
    fn character_spacing_and_horizontal_scale_widen_the_selection() {
        let (before, text) = make(TWO_LINES, false);
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"char_spacing": 2., "h_scale": 150.})).unwrap();
        let (after, _) = written(&before, &mutation);
        let (old, new) = (table(&before), table(&after));
        assert!(close(new[6].tc, 2.) && close(new[6].tz, 150.) && close(new[5].tz, 100.));
        // Each character advances (6 + 2 / 1.5) * 1.5 = 11 points instead of 6.
        assert!(close(new[10].x, old[10].x + 20.) && close(new[7].x - new[6].x, 11.));
    }

    #[test]
    fn an_underline_is_drawn_follows_the_text_and_is_taken_off_again() {
        let (before, text) = make(TWO_LINES, false);
        let on = style(&before, &text, &[chars(6, 9, 200.)], json!({"underline": true})).unwrap();
        let (underlined, text) = written(&before, &on);
        let bar = &bars(&underlined)[0];
        assert!(close(bar.x[0], 46.) && close(bar.x[1], 70.) && close(bar.y, 200. - 0.12 * 12.) && bars(&underlined).len() == 1);
        assert_eq!(table(&before).iter().map(|g| (g.text.clone(), g.x)).collect::<Vec<_>>(), table(&underlined).iter().map(|g| (g.text.clone(), g.x)).collect::<Vec<_>>());
        // Smaller text keeps its own underline, shorter.
        let small = style(&underlined, &text, &[chars(6, 9, 200.)], json!({"size": 8.})).unwrap();
        let (small, text) = written(&underlined, &small);
        let bars_now = bars(&small);
        assert!(bars_now.len() == 1 && close(bars_now[0].x[0], 46.) && close(bars_now[0].x[1], 62.));
        let off = style(&small, &text, &[[47., 90., 61., 105.]], json!({"underline": false})).unwrap();
        let (off, _) = written(&small, &off);
        assert!(bars(&off).is_empty());
    }

    #[test]
    fn an_underline_that_runs_past_the_selection_cannot_lose_part_of_itself() {
        let (before, text) = make(TWO_LINES, false);
        let whole = style(&before, &text, &[chars(0, 17, 200.)], json!({"underline": true})).unwrap();
        let (underlined, text) = written(&before, &whole);
        let part = style(&underlined, &text, &[chars(6, 9, 200.)], json!({"underline": false})).unwrap();
        let error = part.apply(&mut underlined.clone(), None).err().unwrap();
        assert_eq!(error.reason, "text_style_underline_shared");
    }

    #[test]
    fn a_selection_crossing_show_operators_and_lines_is_styled_in_each() {
        let two_runs = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (Hello ) Tj (brave new world) Tj 1 0 0 1 10 180 Tm (Second line here) Tj ET";
        let (before, text) = make(two_runs, false);
        // From "lo" of the first operator through "bra" of the second, and on into the second line's start.
        let rects = [chars(3, 8, 200.), chars(0, 3, 180.)];
        let mutation = style(&before, &text, &rects, json!({"size": 9., "color": [1., 0., 0.]})).unwrap();
        let (after, _) = written(&before, &mutation);
        let (old, new) = (table(&before), table(&after));
        assert_eq!(old.iter().map(|g| &g.text).collect::<Vec<_>>(), new.iter().map(|g| &g.text).collect::<Vec<_>>());
        for (i, g) in new.iter().enumerate() {
            let selected = (3..9).contains(&i) || (21..25).contains(&i);
            assert!(close(g.size, if selected { 9. } else { 12. }), "glyph {i}");
            assert_eq!(g.rgb == Some([1., 0., 0.]), selected, "glyph {i}");
        }
    }

    #[test]
    fn a_bold_face_of_the_family_and_a_size_apply_together() {
        let (before, text) = make(TWO_LINES, true);
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"bold": true, "size": 14.})).unwrap();
        let (after, _) = written(&before, &mutation);
        let new = table(&after);
        assert!(new[6..10].iter().all(|g| g.font == b"BodyB" && close(g.size, 14.)));
        assert!(new[..6].iter().all(|g| g.font == b"Body"));
    }

    #[test]
    fn what_cannot_be_styled_safely_refuses_by_name() {
        let (before, text) = make(TWO_LINES, false);
        let word = [chars(6, 9, 200.)];
        let refusal = |more: Value| style(&before, &text, &word, more).err().map(|e| e.reason.to_string());
        // Italic without an italic face would slant part of a run.
        assert_eq!(refusal(json!({"italic": true, "size": 9.})).as_deref(), Some("text_style_slant_unsafe"));
        // A size or rise that is not a usable number, and two ways to say one thing.
        assert!(refusal(json!({"size": 0.})).is_some() && refusal(json!({"h_scale": 5.})).is_some());
        assert!(refusal(json!({"script": "super", "rise": 3.})).is_some() && refusal(json!({"script": "up"})).is_some());
        // Already outlined text keeps its outline width.
        let outlined = "BT /Body 12 Tf 2 Tr 1 0 0 1 10 200 Tm (First line of text) Tj ET";
        let (stroked, shown) = make(outlined, false);
        let error = style(&stroked, &shown, &word, json!({"size": 9.})).err().unwrap();
        assert_eq!(error.reason, "text_style_simulated_line");
        // Nothing selected.
        assert_eq!(style(&before, &text, &[[250., 0., 260., 300.]], json!({"size": 9.})).err().unwrap().reason, "no_editable_text");
    }

    #[test]
    fn an_underline_needs_a_plain_text_object_to_draw_in() {
        let content = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line of text) Tj 1 0 0 1 0 0 cm ET";
        let (before, text) = make(content, false);
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"underline": true})).unwrap();
        let error = mutation.apply(&mut before.clone(), None).err().unwrap();
        assert_eq!(error.reason, "text_style_underline_unsupported");
    }

    #[test]
    fn growth_into_text_that_stays_is_refused_after_the_readback() {
        // A second piece of the row is placed by itself at x = 100: it does not move with the first.
        let content = "BT /Body 12 Tf 1 0 0 1 10 200 Tm (First line) Tj 1 0 0 1 100 200 Tm (right) Tj ET";
        let (before, text) = make(content, false);
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"size": 36.})).unwrap();
        let mut candidate = before.clone();
        mutation.apply(&mut candidate, None).unwrap().unwrap();
        let (after, _) = reopened(&candidate);
        assert_eq!(mutation.check(&before, &after).err().unwrap().reason, "text_style_overlap");
    }

    #[test]
    fn a_selection_reports_its_style_and_what_is_mixed() {
        let (before, text) = make(TWO_LINES, false);
        let ask = |rects: &[[f64; 4]], document: &Document, text: &PageText| {
            let params = json!({"page": 0, "x": 20., "y": 100., "rects": rects});
            probe(document, params.as_object().unwrap(), text, "g", None).unwrap()["char_style"].clone()
        };
        let plain = ask(&[chars(6, 9, 200.)], &before, &text);
        assert_eq!((plain["size"].as_f64(), plain["underline"].as_bool(), plain["rise"].as_f64()), (Some(12.), Some(false), Some(0.)));
        assert_eq!(plain["mixed"], json!([]));
        let mutation = style(&before, &text, &[chars(6, 9, 200.)], json!({"size": 8.})).unwrap();
        let (after, text) = written(&before, &mutation);
        let both = ask(&[chars(0, 17, 200.)], &after, &text);
        assert!(both["size"].is_null() && both["mixed"] == json!(["size"]), "{both}");
    }
}
