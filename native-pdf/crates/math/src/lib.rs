//! D4.12 spike (NON-COUNTING): lay out the frozen corpus with RaTeX 0.1.14.
//!
//! usage: probe-ratex <corpus.json> <out_dir>
//!        probe-ratex --stems <ids.json>
//! Writes <out_dir>/results.json and <out_dir>/svg/<file_stem(id)>.svg; each ok
//! result names its file. IDs are never used raw as file names.
//! Glyph outlines come only from the embedded KaTeX TTFs (ratex-katex-fonts);
//! the system Unicode fallback in ratex-font-loader is never used. A glyph the
//! bundled fonts lack is a `missing_glyph` refusal, like the reference helper.
//! Metrics follow render.mjs: points, origin at the left baseline, y up.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use ratex_layout::{LayoutBox, LayoutOptions, layout, layout_box::BoxContent, to_display_list};
use ratex_lexer::{Lexer, token::Token};
use ratex_parser::macro_expander::{MacroDefinition, MacroExpander};
use ratex_parser::{ParseError, ParseResult};
use ratex_types::display_item::DisplayItem;
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;
use serde_json::{Value, json};

// Probe boundaries mirror the frozen renderer's per-expression source/size/SVG
// limits. They do not bound allocations inside RaTeX parse/layout; those calls
// still require a separately killable, allocation-limited worker before adoption.
const MAX_SOURCE: usize = 16 * 1024;
const MAX_SVG: usize = 4 * 1024 * 1024;
const MAX_AST_BYTES: usize = 8 * 1024 * 1024;
const MAX_ITEMS: usize = 32768;
const MAX_PATH_COMMANDS: usize = 65536;
const MAX_COORD: f64 = 1_000_000.0;
const MIN_BOX: f64 = 1.0;

// Fixed host-owned compatibility names, installed through the existing parser
// API. The caller's exact source is never rewritten; defining commands are
// refused by the source policy before these aliases are installed.
// The mathup family and the symrm..symsfit family are byte-equivalent to their canonical forms in the
// frozen MathJax reference (tools/alias_screen.py, 9 contexts each); so are \Small, \SMALL and \Arrowvert.
const COMPATIBILITY_ALIASES: [(&str, &str); 20] = [
    ("\\mathup", "\\mathrm"),
    ("\\mathsfup", "\\mathsf"),
    ("\\mathbfup", "\\mathbf"),
    ("\\symrm", "\\mathrm"),
    ("\\symup", "\\mathrm"),
    ("\\symbf", "\\mathbf"),
    ("\\symbfup", "\\mathbf"),
    ("\\symsf", "\\mathsf"),
    ("\\symsfup", "\\mathsf"),
    ("\\symtt", "\\mathtt"),
    ("\\symbb", "\\mathbb"),
    ("\\symfrak", "\\mathfrak"),
    ("\\symscr", "\\mathscr"),
    ("\\symcal", "\\mathcal"),
    ("\\symnormal", "\\mathnormal"),
    ("\\symsfit", "\\mathsfit"),
    ("\\Small", "\\footnotesize"),
    ("\\SMALL", "\\scriptsize"),
    ("\\Arrowvert", "\\Vert"),
    ("\\dotsi", "\\cdots"),
];

/// Source-order tokens of `text`.
fn lex(text: &str) -> Vec<Token> {
    let mut lexer = Lexer::new(text);
    let mut tokens = Vec::new();
    loop {
        let token = lexer.lex();
        if token.is_eof() {
            return tokens;
        }
        tokens.push(token);
    }
}

/// Tokens before `delim` at brace depth 0, exactly as written (braces kept), without edge spaces.
fn raw_until(me: &mut MacroExpander, delim: &str) -> ParseResult<Vec<Token>> {
    let (mut out, mut depth) = (Vec::new(), 0_i32);
    loop {
        let token = me.pop_token();
        match token.text.as_str() {
            _ if token.is_eof() => {
                return Err(ParseError::new(
                    "Unexpected end of input in a macro argument",
                    Some(&token),
                ));
            }
            "{" => depth += 1,
            "}" => depth -= 1,
            text if depth == 0 && text == delim => break,
            _ => {}
        }
        if depth < 0 {
            return Err(ParseError::new("Extra }", Some(&token)));
        }
        out.push(token);
    }
    while out.first().is_some_and(|t| t.text == " ") {
        out.remove(0);
    }
    while out.last().is_some_and(|t| t.text == " ") {
        out.pop();
    }
    Ok(out)
}

/// One TeX argument, outer braces removed once, in source order.
fn one_arg(me: &mut MacroExpander) -> ParseResult<Vec<Token>> {
    let mut tokens = me.consume_arg(None)?.tokens;
    tokens.reverse();
    Ok(tokens)
}

/// Pieces in source order become the stack order the expander wants.
fn stack(parts: &[&[Token]]) -> Vec<Token> {
    parts.iter().flat_map(|p| p.iter().cloned()).rev().collect()
}

// Delimited/shape-sensitive forms from the frozen MathJax reference (9 contexts each, tools/alias_screen.py):
// \root I \of B = \sqrt[I]{B} with I as written (braces kept); \buildrel T \over B = \mathrel{\overset{T}{B}}
// with T as written; \mspace takes a braced or bare dimension like \mkern.
fn root_macro(me: &mut MacroExpander) -> ParseResult<Vec<Token>> {
    let index = raw_until(me, "\\of")?;
    let body = one_arg(me)?;
    Ok(stack(&[
        &lex("\\sqrt["),
        &index,
        &lex("]{"),
        &body,
        &lex("}"),
    ]))
}

fn buildrel_macro(me: &mut MacroExpander) -> ParseResult<Vec<Token>> {
    let top = raw_until(me, "\\over")?;
    let base = one_arg(me)?;
    Ok(stack(&[
        &lex("\\mathrel{\\overset{"),
        &top,
        &lex("}{"),
        &base,
        &lex("}}"),
    ]))
}

fn mspace_macro(me: &mut MacroExpander) -> ParseResult<Vec<Token>> {
    let braced = me.future().text == "{";
    let amount = if braced { one_arg(me)? } else { Vec::new() };
    Ok(stack(&[&lex("\\mkern"), &amount]))
}

type Handler = fn(&mut MacroExpander) -> ParseResult<Vec<Token>>;
const FUNCTION_ALIASES: [(&str, Handler); 3] = [
    ("\\root", root_macro),
    ("\\buildrel", buildrel_macro),
    ("\\mspace", mspace_macro),
];

fn refusal(code: &str, message: &str) -> Value {
    json!({"ok":false,"error":{"code":code,"message":message}})
}

/// A failing writer stops serialization before retaining an oversized result.
struct CappedBytes {
    bytes: Vec<u8>,
    limit: usize,
}
impl std::io::Write for CappedBytes {
    fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
        if value.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(std::io::Error::other(
                "structural serialization budget exceeded",
            ));
        }
        self.bytes.extend_from_slice(value);
        Ok(value.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct CappedText {
    text: String,
    limit: usize,
    exceeded: bool,
}
impl CappedText {
    fn new(limit: usize) -> Self {
        Self {
            text: String::new(),
            limit,
            exceeded: false,
        }
    }
    fn push(&mut self, c: char) {
        let _ = self.write_char(c);
    }
    fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}
impl std::fmt::Write for CappedText {
    fn write_str(&mut self, value: &str) -> std::fmt::Result {
        if self.exceeded || value.len() > self.limit.saturating_sub(self.text.len()) {
            self.exceeded = true;
            return Err(std::fmt::Error);
        }
        self.text.push_str(value);
        Ok(())
    }
}
impl std::fmt::Display for CappedText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

fn forbidden(tex: &str) -> bool {
    let bytes = tex.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i == start {
            i = i.saturating_add(1);
            continue;
        }
        let word = &tex[start..i];
        if matches!(
            word,
            "require"
                | "def"
                | "edef"
                | "gdef"
                | "xdef"
                | "let"
                | "futurelet"
                | "newcommand"
                | "renewcommand"
                | "providecommand"
                | "DeclareMathOperator"
                | "newenvironment"
                | "renewenvironment"
                | "Newextarrow"
                | "csname"
                | "expandafter"
                | "input"
                | "include"
                | "includegraphics"
                | "InputIfFileExists"
                | "openin"
                | "read"
                | "write"
                | "immediate"
                | "special"
                | "href"
                | "url"
                | "class"
                | "cssId"
                | "style"
                | "data"
                | "html"
                | "unicode"
                | "mmlToken"
                | "texttip"
                | "toggle"
                | "mathtip"
                | "documentclass"
                | "usepackage"
                | "label"
                | "ref"
                | "eqref"
                | "tag"
        ) {
            return true;
        }
        if matches!(word, "begin" | "end") {
            let rest = tex[i..].trim_start();
            if let Some(rest) = rest.strip_prefix('{')
                && let Some((env, _)) = rest.split_once('}')
                && env.trim() == "document"
            {
                return true;
            }
        }
    }
    false
}

fn finite(values: &[f64]) -> bool {
    values.iter().all(|v| v.is_finite() && v.abs() <= MAX_COORD)
}

struct Ink(Option<[f64; 4]>); // x0, y0, x1, y1 in pt, y up
impl Ink {
    fn add(&mut self, x: f64, y: f64) {
        match &mut self.0 {
            None => self.0 = Some([x, y, x, y]),
            Some(b) => {
                b[0] = b[0].min(x);
                b[1] = b[1].min(y);
                b[2] = b[2].max(x);
                b[3] = b[3].max(y);
            }
        }
    }
    /// Exact extent of a cubic in SVG coordinates (y down): its end point plus
    /// interior extrema, never the control points (the drawn outline's box).
    fn cubic(&mut self, p: [(f64, f64); 4], baseline: f64) {
        let at = |t: f64, a: f64, b: f64, c: f64, d: f64| {
            let u = 1.0 - t;
            u * u * u * a + 3.0 * u * u * t * b + 3.0 * u * t * t * c + t * t * t * d
        };
        let mut ts = vec![1.0];
        for axis in [0, 1] {
            let v = p.map(|q| if axis == 0 { q.0 } else { q.1 });
            let (a, b, c) = (
                -v[0] + 3.0 * v[1] - 3.0 * v[2] + v[3],
                2.0 * (v[0] - 2.0 * v[1] + v[2]),
                v[1] - v[0],
            );
            if a.abs() < 1e-12 {
                if b.abs() > 1e-12 {
                    ts.push(-c / b);
                }
            } else if b * b - 4.0 * a * c >= 0.0 {
                let r = (b * b - 4.0 * a * c).sqrt();
                ts.extend([(-b + r) / (2.0 * a), (-b - r) / (2.0 * a)]);
            }
        }
        for t in ts.into_iter().filter(|t| (0.0..=1.0).contains(t)) {
            let x = at(t, p[0].0, p[1].0, p[2].0, p[3].0);
            let y = at(t, p[0].1, p[1].1, p[2].1, p[3].1);
            self.add(x, baseline - y);
        }
    }
    fn quad(&mut self, p0: (f64, f64), p1: (f64, f64), p2: (f64, f64), baseline: f64) {
        let lerp = |a: (f64, f64), b: (f64, f64)| {
            (a.0 + 2.0 / 3.0 * (b.0 - a.0), a.1 + 2.0 / 3.0 * (b.1 - a.1))
        };
        self.cubic([p0, lerp(p0, p1), lerp(p2, p1), p2], baseline);
    }
}

/// ttf-parser outline -> SVG path data, already placed (pt, y down for SVG).
struct Pen<'a> {
    d: &'a mut CappedText,
    ink: &'a mut Ink,
    ox: f64,
    oy: f64,
    s: f64,
    baseline: f64,
    cur: (f64, f64),
}
impl Pen<'_> {
    fn p(&self, x: f32, y: f32) -> (f64, f64) {
        (self.ox + x as f64 * self.s, self.oy - y as f64 * self.s) // SVG y down
    }
}
impl ttf_parser::OutlineBuilder for Pen<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.cur = (a, b);
        let _ = write!(self.d, "M{a:.3} {b:.3}");
    }
    fn line_to(&mut self, x: f32, y: f32) {
        let (a, b) = self.p(x, y);
        self.ink.add(self.cur.0, self.baseline - self.cur.1);
        self.ink.add(a, self.baseline - b);
        self.cur = (a, b);
        let _ = write!(self.d, "L{a:.3} {b:.3}");
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let (a, b) = self.p(x1, y1);
        let (c, e) = self.p(x, y);
        self.ink.add(self.cur.0, self.baseline - self.cur.1);
        self.ink.quad(self.cur, (a, b), (c, e), self.baseline);
        self.cur = (c, e);
        let _ = write!(self.d, "Q{a:.3} {b:.3} {c:.3} {e:.3}");
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let (a, b) = self.p(x1, y1);
        let (c, e) = self.p(x2, y2);
        let (f, g) = self.p(x, y);
        self.ink.add(self.cur.0, self.baseline - self.cur.1);
        self.ink
            .cubic([self.cur, (a, b), (c, e), (f, g)], self.baseline);
        self.cur = (f, g);
        let _ = write!(self.d, "C{a:.3} {b:.3} {c:.3} {e:.3} {f:.3} {g:.3}");
    }
    fn close(&mut self) {
        self.d.push('Z');
    }
}

fn font_bytes(name: &str, cache: &mut HashMap<String, Option<Vec<u8>>>) -> Option<Vec<u8>> {
    cache
        .entry(name.to_string())
        .or_insert_with(|| {
            ratex_katex_fonts::ttf_bytes(&format!("KaTeX_{name}.ttf")).map(|c| c.into_owned())
        })
        .clone()
}

/// Case ID -> file stem; mirror of tools/fsname.py (check_fsname.py compares them).
/// Kept raw: a-z 0-9 '-'; every other UTF-8 byte -> '_' + 2 lower-case hex digits,
/// so stems are lower case (no merge on case-insensitive filesystems) and decode
/// back to the ID. Windows device names get their last byte escaped; a stem over
/// MAX_STEM bytes becomes '=' + sha256(id) (escaped stems never contain '=').
const MAX_STEM: usize = 120;
pub fn file_stem(id: &str) -> String {
    assert!(!id.is_empty(), "empty case id");
    let b = id.as_bytes();
    let mut parts: Vec<String> = b
        .iter()
        .map(|&c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' {
                (c as char).to_string()
            } else {
                format!("_{c:02x}")
            }
        })
        .collect();
    let joined = parts.concat();
    let reserved = matches!(joined.as_str(), "con" | "prn" | "aux" | "nul")
        || ((joined.starts_with("com") || joined.starts_with("lpt"))
            && joined.len() == 4
            && matches!(joined.as_bytes()[3], b'1'..=b'9'));
    if reserved {
        let last = parts.len() - 1;
        parts[last] = format!("_{:02x}", b[last]);
    }
    let s = parts.concat();
    if s.len() > MAX_STEM {
        use sha2::Digest;
        let h = sha2::Sha256::digest(b);
        return format!(
            "={}",
            h.iter().map(|x| format!("{x:02x}")).collect::<String>()
        );
    }
    s
}

fn pad_fraction(root: &mut LayoutBox, style: Option<MathStyle>) {
    match &mut root.content {
        BoxContent::HBox(children) => {
            let before = children.iter().fold((0_f64, 0_f64), |(h, d), c| {
                (h.max(c.height), d.max(c.depth))
            });
            for child in children.iter_mut() {
                let old_width = child.width;
                pad_fraction(child, style);
                root.width += child.width - old_width;
            }
            let after = children.iter().fold((0_f64, 0_f64), |(h, d), c| {
                (h.max(c.height), d.max(c.depth))
            });
            root.height += after.0 - before.0;
            root.depth += after.1 - before.1;
        }
        BoxContent::Fraction {
            numer,
            denom,
            numer_scale,
            denom_scale,
            bar_thickness,
            numer_shift,
            denom_shift,
        } => {
            if let Some(style) = style
                && *bar_thickness > 0.
                && (*numer_scale - style.numerator().size_multiplier() / style.size_multiplier())
                    .abs()
                    < 1e-9
                && (*denom_scale - style.denominator().size_multiplier() / style.size_multiplier())
                    .abs()
                    < 1e-9
            {
                let reference_size = |s| match s {
                    MathStyle::Display
                    | MathStyle::DisplayCramped
                    | MathStyle::Text
                    | MathStyle::TextCramped => 1.,
                    MathStyle::Script | MathStyle::ScriptCramped => 0.707,
                    MathStyle::ScriptScript | MathStyle::ScriptScriptCramped => 0.707 * 0.707,
                };
                newcm_script_spacing(numer, Some(style.numerator()));
                newcm_script_spacing(denom, Some(style.denominator()));
                pad_fraction(numer, Some(style.numerator()));
                pad_fraction(denom, Some(style.denominator()));
                *numer_scale = reference_size(style.numerator()) / reference_size(style);
                *denom_scale = reference_size(style.denominator()) / reference_size(style);
                *bar_thickness = 0.06;
                let display = style.is_display();
                // Pinned MathJax mfrac.getTUV: half-rule plus the minimum clearance on each side.
                let clearance = if display { 3.5 } else { 1.5 } * *bar_thickness;
                *numer_shift = (if display { 0.676_f64 } else { 0.394_f64 })
                    .max(0.25 + clearance + numer.depth * *numer_scale);
                *denom_shift = (if display { 0.686_f64 } else { 0.345_f64 })
                    .max(denom.height * *denom_scale + clearance - 0.25);
                root.height = numer.height * *numer_scale + *numer_shift;
                root.depth = denom.depth * *denom_scale + *denom_shift;
            } else {
                pad_fraction(numer, None);
                pad_fraction(denom, None);
            }
            root.width = (numer.width * *numer_scale).max(denom.width * *denom_scale)
                + if *bar_thickness > 0. { 0.2 } else { 0. };
        }
        BoxContent::Radical { body, .. } | BoxContent::LeftRight { inner: body, .. } => {
            let old_width = body.width;
            pad_fraction(body, None);
            root.width += body.width - old_width;
        }
        BoxContent::Scaled { body, child_scale } => {
            let old_width = body.width;
            pad_fraction(body, None);
            root.width += (body.width - old_width) * *child_scale;
        }
        // shortcut: scripts and other wrappers retain their original layout until their position propagation is qualified.
        _ => {}
    }
}

fn newcm_base(
    root: &LayoutBox,
) -> Option<(
    &'static ratex_font::newcm::Glyph,
    Option<ratex_font::FontId>,
)> {
    // Text runs have no glyph italic correction in their logical advance.
    match &root.content {
        BoxContent::Glyph { font_id, char_code } => {
            ratex_font::newcm::glyph(*font_id, *char_code).map(|g| (g, Some(*font_id)))
        }
        BoxContent::GlyphRun { glyphs } if glyphs.len() == 1 && glyphs[0].x == 0. => {
            ratex_font::newcm::glyph(glyphs[0].font_id, glyphs[0].char_code).map(|g| (g, None))
        }
        BoxContent::HBox(children) if children.len() == 1 => newcm_base(&children[0]),
        _ => None,
    }
}

fn newcm_script_child(root: &LayoutBox) -> bool {
    match &root.content {
        BoxContent::Glyph { .. } | BoxContent::GlyphRun { .. } => newcm_base(root).is_some(),
        BoxContent::Kern => true,
        BoxContent::HBox(children) => children.iter().all(newcm_script_child),
        BoxContent::SupSub {
            base,
            sup,
            sub,
            center_scripts,
            ..
        } => {
            !center_scripts
                && newcm_base(base).is_some()
                && sup.as_ref().is_none_or(|s| newcm_script_child(s))
                && sub.as_ref().is_none_or(|s| newcm_script_child(s))
        }
        _ => false,
    }
}

fn newcm_script_spacing(root: &mut LayoutBox, style: Option<MathStyle>) {
    match &mut root.content {
        BoxContent::HBox(children) => {
            let before = children.iter().fold((0_f64, 0_f64), |(h, d), c| {
                (h.max(c.height), d.max(c.depth))
            });
            for child in children.iter_mut() {
                let old = child.width;
                newcm_script_spacing(child, style);
                root.width += child.width - old;
            }
            let after = children.iter().fold((0_f64, 0_f64), |(h, d), c| {
                (h.max(c.height), d.max(c.depth))
            });
            root.height += after.0 - before.0;
            root.depth += after.1 - before.1;
        }
        BoxContent::RaiseBox { body, .. } => {
            let (w, h, d) = (body.width, body.height, body.depth);
            newcm_script_spacing(body, style);
            root.width += body.width - w;
            root.height += body.height - h;
            root.depth += body.depth - d;
        }
        BoxContent::SupSub {
            base,
            sup,
            sub,
            sup_scale,
            sub_scale,
            center_scripts,
            italic_correction,
            sub_h_kern,
            sup_shift,
            sub_shift,
            ..
        } => {
            // shortcut: other wrappers retain native geometry; qualify their style/parent propagation before extending vertical repair.
            let native_scale = style.map_or(0.7, |s| {
                s.superscript().size_multiplier() / s.size_multiplier()
            });
            if !*center_scripts
                && (*sup_scale - native_scale).abs() < 1e-9
                && let Some((glyph, font)) = newcm_base(base)
                && (base.width
                    - glyph.metrics.width
                    - if font.is_none() {
                        0.
                    } else {
                        glyph.metrics.italic
                    })
                .abs()
                    < 1e-9
            {
                let ic = if font.is_none() {
                    0.
                } else {
                    glyph.metrics.italic
                };
                // MathJax scriptbase: extra_ic=.033, adjusted_ic=1.05*ic+.05 when ic is nonzero.
                *italic_correction = 0.033 + if ic != 0. { 0.05 * ic + 0.05 } else { 0. };
                *sub_h_kern = 0.033 - ic;
                if let Some(style) = style
                    && sup.as_ref().is_none_or(|s| newcm_script_child(s))
                    && sub.as_ref().is_none_or(|s| newcm_script_child(s))
                {
                    if let Some(s) = sup.as_mut() {
                        newcm_script_spacing(s, Some(style.superscript()));
                    }
                    if let Some(s) = sub.as_mut() {
                        newcm_script_spacing(s, Some(style.subscript()));
                    }
                    // Pinned MathJax scriptbase/msubsup: script scale, drops, x-height and 3-rule gap.
                    // MathJax clamps absolute script level at two, so deeper children keep their parent's size.
                    let scale = if matches!(
                        style,
                        MathStyle::ScriptScript | MathStyle::ScriptScriptCramped
                    ) {
                        1.
                    } else {
                        0.707
                    };
                    *sup_scale = scale;
                    *sub_scale = scale;
                    let is_char = font.is_some_and(|f| {
                        !matches!(
                            f,
                            ratex_font::FontId::Size1Regular | ratex_font::FontId::Size2Regular
                        )
                    });
                    let sup_depth = sup.as_ref().map_or(0., |s| s.depth * *sup_scale);
                    let sub_height = sub.as_ref().map_or(0., |s| s.height * *sub_scale);
                    let min_sup = if style.is_cramped() {
                        0.289
                    } else if style.is_display() {
                        0.413
                    } else {
                        0.363
                    };
                    if sup.is_some() {
                        *sup_shift = (if is_char {
                            0.
                        } else {
                            base.height - 0.386 * *sup_scale
                        })
                        .max(min_sup)
                        .max(sup_depth + 0.25 * 0.442);
                    }
                    if sub.is_some() {
                        *sub_shift = (if is_char {
                            0.
                        } else {
                            base.depth + 0.05 * *sub_scale
                        })
                        .max(if sup.is_some() { 0.247 } else { 0.15 });
                        if sup.is_some() {
                            let gap = *sup_shift - sup_depth - (sub_height - *sub_shift);
                            if gap < 0.18 {
                                *sub_shift += 0.18 - gap;
                                let correction = (0.8 * 0.442 - (*sup_shift - sup_depth)).max(0.);
                                *sup_shift += correction;
                                *sub_shift -= correction;
                            }
                        } else {
                            *sub_shift = (*sub_shift).max(sub_height - 0.8 * 0.442);
                        }
                    }
                    root.height = base.height;
                    root.depth = base.depth;
                    if let Some(s) = sup.as_ref() {
                        root.height = root.height.max(*sup_shift + s.height * *sup_scale);
                        root.depth = root.depth.max(s.depth * *sup_scale - *sup_shift);
                    }
                    if let Some(s) = sub.as_ref() {
                        root.depth = root.depth.max(*sub_shift + s.depth * *sub_scale);
                        root.height = root.height.max(s.height * *sub_scale - *sub_shift);
                    }
                }
                root.width = base.width;
                if let Some(s) = sup {
                    root.width = root
                        .width
                        .max(base.width + *italic_correction + s.width * *sup_scale + 0.05);
                }
                if let Some(s) = sub {
                    root.width = root
                        .width
                        .max(base.width + *sub_h_kern + s.width * *sub_scale + 0.05);
                }
            }
        }
        BoxContent::Fraction {
            numer,
            denom,
            numer_scale,
            denom_scale,
            ..
        } => {
            let before = (numer.width * *numer_scale).max(denom.width * *denom_scale);
            newcm_script_spacing(numer, None);
            newcm_script_spacing(denom, None);
            root.width += (numer.width * *numer_scale).max(denom.width * *denom_scale) - before;
        }
        BoxContent::Radical { body, .. } | BoxContent::LeftRight { inner: body, .. } => {
            let before = body.width;
            newcm_script_spacing(body, None);
            root.width += body.width - before;
        }
        BoxContent::Scaled { body, child_scale } => {
            let before = body.width;
            newcm_script_spacing(body, None);
            root.width += (body.width - before) * *child_scale;
        }
        _ => {}
    }
}

fn outline_commands(commands: &[PathCommand], pen: &mut Pen<'_>) {
    use ttf_parser::OutlineBuilder;
    for command in commands {
        match *command {
            PathCommand::MoveTo { x, y } => pen.move_to(x as f32, y as f32),
            PathCommand::LineTo { x, y } => pen.line_to(x as f32, y as f32),
            PathCommand::QuadTo { x1, y1, x, y } => {
                pen.quad_to(x1 as f32, y1 as f32, x as f32, y as f32)
            }
            PathCommand::CubicTo {
                x1,
                y1,
                x2,
                y2,
                x,
                y,
            } => pen.curve_to(
                x1 as f32, y1 as f32, x2 as f32, y2 as f32, x as f32, y as f32,
            ),
            PathCommand::Close => pen.close(),
        }
    }
}

fn align_matrix_rows(root: &mut LayoutBox) {
    match &mut root.content {
        BoxContent::LeftRight { inner, .. } => {
            let mut adjusted = (**inner).clone();
            align_matrix_rows(&mut adjusted);
            // shortcut: preserve delimiters unless inner extents stay equal; resizing needs separate qualification.
            if (adjusted.height - inner.height).abs() < 1e-9
                && (adjusted.depth - inner.depth).abs() < 1e-9
            {
                **inner = adjusted;
            }
        }
        BoxContent::HBox(children) => {
            for child in children.iter_mut() {
                align_matrix_rows(child);
            }
            root.height = children.iter().map(|c| c.height).fold(0., f64::max);
            root.depth = children.iter().map(|c| c.depth).fold(0., f64::max);
        }
        BoxContent::Array {
            cells,
            row_heights,
            row_depths,
            offset,
            ..
        } => {
            let axis = *offset - (root.height + root.depth) / 2.;
            for (r, row) in cells.iter().enumerate() {
                row_heights[r] = row.iter().map(|c| c.height).fold(0.75, f64::max);
                row_depths[r] = row.iter().map(|c| c.depth).fold(0.25, f64::max)
                    + if r + 1 < cells.len() { 0.4 } else { 0. };
            }
            let total: f64 = row_heights
                .iter()
                .zip(row_depths.iter())
                .map(|(h, d)| h + d)
                .sum();
            *offset = total / 2. + axis;
            root.height = *offset;
            root.depth = total - *offset;
        }
        _ => {}
    }
}

pub fn render(
    tex: &str,
    display: bool,
    size: f64,
    fonts: &mut HashMap<String, Option<Vec<u8>>>,
) -> Value {
    if tex.len() > MAX_SOURCE {
        return refusal("source_too_large", "expression exceeds 16384 UTF-8 bytes");
    }
    if !size.is_finite() || !(1.0..=400.0).contains(&size) {
        return refusal("bad_request", "size_pt out of range");
    }
    if forbidden(tex) {
        return refusal(
            "forbidden_command",
            "command is not allowed in an expression",
        );
    }
    let mut nodes = match std::panic::catch_unwind(|| {
        let mut parser = ratex_parser::Parser::new(tex);
        // The reference glyph has no KaTeX 15pt strut; its paired profile provides the actual extents.
        parser.gullet.set_text_macro(r"\vdots", r"\varvdots");
        for (name, canonical) in COMPATIBILITY_ALIASES {
            parser.gullet.set_text_macro(name, canonical);
        }
        for (name, handler) in FUNCTION_ALIASES {
            parser
                .gullet
                .set_macro(name.to_string(), MacroDefinition::Function(handler));
        }
        parser.parse()
    }) {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            // `code` stays the helper-level code the reference corpus records;
            // `kind` is the pdf_latex issue code (unknown names vs malformed input).
            let unknown = e
                .message
                .strip_prefix("Undefined control sequence: ")
                .or_else(|| e.message.strip_prefix("No such environment: "));
            let mut error = json!({"code": "tex_error", "message": format!("{e}"),
                "kind": if unknown.is_some() || e.message.starts_with("Unsupported: ") { "unsupported_syntax" } else { "invalid_syntax" }});
            if let Some(name) = unknown {
                error["command"] = json!(name.trim_start_matches('\\'));
            }
            if let Some(loc) = e.loc {
                error["range"] = json!([loc.start, loc.end]);
            }
            return json!({"ok": false, "error": error});
        }
        Err(_) => {
            return json!({"ok": false, "error": {"code": "internal", "message": "parse panicked"}});
        }
    };
    let mut legacy_darray = false;
    // The frozen reference's darray has matrix side gaps; RaTeX otherwise loses that environment identity.
    // shortcut: only a literal outer darray; nested/macro-produced arrays need parser-level provenance.
    if tex.trim().starts_with(r"\begin{darray}")
        && tex.trim().ends_with(r"\end{darray}")
        && let [
            ratex_parser::parse_node::ParseNode::Array {
                hskip_before_and_after,
                ..
            },
        ] = nodes.as_mut_slice()
    {
        *hskip_before_and_after = Some(false);
        legacy_darray = true;
    }
    let mut ast = CappedBytes {
        bytes: Vec::new(),
        limit: MAX_AST_BYTES,
    };
    if serde_json::to_writer(&mut ast, &nodes).is_err() {
        return refusal("resource_limit", "AST representation exceeds budget");
    }
    let ast: Value = match serde_json::from_slice(&ast.bytes) {
        Ok(v) => v,
        Err(_) => return refusal("resource_limit", "AST nesting exceeds budget"),
    };
    let mut pending = vec![(&ast, 0_usize)];
    let mut count = 0_usize;
    let mut unknown_script_context = false;
    let mut explicit_fraction_context = false;
    while let Some((value, depth)) = pending.pop() {
        count += 1;
        if depth > 96 || count > 262144 {
            return refusal("resource_limit", "AST depth/node budget exceeded");
        }
        match value {
            Value::Array(values) => pending.extend(values.iter().map(|v| (v, depth + 1))),
            Value::Object(values) => {
                explicit_fraction_context |= values.get("type").and_then(Value::as_str)
                    == Some("genfrac")
                    && (values.get("barSize").is_some_and(|v| !v.is_null())
                        || values.get("continued").and_then(Value::as_bool) == Some(true));
                unknown_script_context |= matches!(
                    values.get("type").and_then(Value::as_str),
                    Some("styling" | "sizing" | "operatorname")
                ) || (values.get("type").and_then(Value::as_str)
                    == Some("op")
                    && values.get("symbol").and_then(Value::as_bool) == Some(false));
                pending.extend(values.values().map(|v| (v, depth + 1)));
            }
            _ => {}
        }
    }
    let opts = LayoutOptions {
        // The existing outer-darray workaround does not preserve genuine matrix provenance.
        reference_array_rows: !legacy_darray,
        reference_parentheses: true,
        reference_stacked_parentheses: true,
        reference_text_unicode: true,
        style: if display {
            MathStyle::Display
        } else {
            MathStyle::Text
        },
        ..LayoutOptions::default()
    };
    let matrix_nodes = match nodes.as_slice() {
        [ratex_parser::parse_node::ParseNode::LeftRight { body, .. }] => body.as_slice(),
        other => other,
    };
    // shortcut: literal outer matrices only; nested/other environments need their own spacing/provenance checks.
    let plain_matrix = [
        "matrix", "darray", "pmatrix", "bmatrix", "Bmatrix", "vmatrix", "Vmatrix",
    ]
    .iter()
    .any(|env| {
        tex.trim().starts_with(&format!("\\begin{{{env}}}"))
            && tex.trim().ends_with(&format!("\\end{{{env}}}"))
    }) && matches!(matrix_nodes, [ratex_parser::parse_node::ParseNode::Array {
        arraystretch, add_jot, row_gaps, hlines_before_row, tags, col_separation_type, cols, ..
    }] if *arraystretch == 1. && !add_jot.unwrap_or(false)
        && row_gaps.iter().all(Option::is_none)
        && hlines_before_row.iter().all(Vec::is_empty)
        && tags.is_none() && col_separation_type.is_none()
        && cols.as_ref().is_none_or(|cols| cols.iter().all(|c|
            matches!(c.align_type, ratex_parser::parse_node::AlignType::Align))));
    // RaTeX can panic on inputs it does not handle; a panic is a refusal here.
    let (list, advance) = match std::panic::catch_unwind(|| {
        let mut root = layout(&nodes, &opts);
        // Style commands and named operators lose provenance in public boxes.
        newcm_script_spacing(&mut root, (!unknown_script_context).then_some(opts.style));
        // Frozen reference bars extend 0.1 em beyond each side of their widest child.
        pad_fraction(
            &mut root,
            (!unknown_script_context && !explicit_fraction_context).then_some(opts.style),
        );
        if plain_matrix {
            // Reference mtable: 0.75/0.25-em minimum row extents, 4pt between rows at its 10pt design size.
            align_matrix_rows(&mut root);
        }
        let advance = root.width;
        // The display helper expands/shifts zero-width roots for pixmaps; a frame
        // preserves the original child's TeX advance and left-overlapping ink.
        let frame = LayoutBox {
            width: root.width.max(0.01),
            height: root.height,
            depth: root.depth,
            color: root.color,
            content: BoxContent::HBox(vec![root]),
        };
        (to_display_list(&frame), advance)
    }) {
        Ok(result) => result,
        Err(_) => {
            return json!({"ok": false, "error": {"code": "internal", "message": "layout panicked"}});
        }
    };
    if list.items.len() > MAX_ITEMS
        || !finite(&[advance * size, list.height * size, list.depth * size])
    {
        return refusal(
            "resource_limit",
            "display dimensions/item count exceed budget",
        );
    }
    let baseline = list.height * size; // SVG y of the baseline (pt)
    let mut body = CappedText::new(MAX_SVG - 512);
    let mut ink = Ink(None);
    let mut missing = BTreeSet::new();
    let mut missing_fonts = BTreeSet::new();
    let mut counts: HashMap<&str, u32> = HashMap::new();
    let mut fonts_used = BTreeSet::new();
    for item in &list.items {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                ..
            } => {
                if !finite(&[x * size, y * size, *scale]) {
                    return refusal("resource_limit", "invalid glyph coordinates");
                }
                *counts.entry("glyphs").or_default() += 1;
                if *scale < 0.99 {
                    *counts.entry("script_glyphs").or_default() += 1;
                }
                let profile_font = match font.as_str() {
                    "Main-Regular" => Some(ratex_font::FontId::MainRegular),
                    "Main-Bold" => Some(ratex_font::FontId::MainBold),
                    "Main-Italic" => Some(ratex_font::FontId::MainItalic),
                    "Typewriter-Regular" => Some(ratex_font::FontId::TypewriterRegular),
                    "Math-BoldItalic" => Some(ratex_font::FontId::MathBoldItalic),
                    "SansSerif-Bold" => Some(ratex_font::FontId::SansSerifBold),
                    "Fraktur-Bold" => Some(ratex_font::FontId::FrakturBold),
                    "SansSerif-Regular" => Some(ratex_font::FontId::SansSerifRegular),
                    "Math-Italic" => Some(ratex_font::FontId::MathItalic),
                    "Size1-Regular" => Some(ratex_font::FontId::Size1Regular),
                    "Size2-Regular" => Some(ratex_font::FontId::Size2Regular),
                    _ => None,
                };
                if let Some(glyph) =
                    profile_font.and_then(|f| ratex_font::newcm::glyph(f, *char_code))
                {
                    fonts_used.insert(format!("MathJax-NewCM-{font}"));
                    let mut d = CappedText::new(MAX_SVG - 512);
                    outline_commands(
                        &glyph.outline.commands(),
                        &mut Pen {
                            d: &mut d,
                            ink: &mut ink,
                            ox: x * size,
                            oy: y * size,
                            s: size * scale / 1000.,
                            baseline,
                            cur: (0., 0.),
                        },
                    );
                    if d.exceeded {
                        return refusal("output_too_large", "glyph path exceeds SVG budget");
                    }
                    let _ = write!(body, r#"<path d="{d}"/>"#);
                    continue;
                }
                let ch = char::from_u32(*char_code);
                let bytes = font_bytes(font, fonts);
                let face = bytes
                    .as_deref()
                    .and_then(|b| ttf_parser::Face::parse(b, 0).ok());
                let gid = face
                    .as_ref()
                    .and_then(|f| ch.and_then(|c| f.glyph_index(c)));
                match (face, gid) {
                    (Some(f), Some(g)) => {
                        fonts_used.insert(font.clone());
                        let s = size * scale / f.units_per_em() as f64;
                        let mut d = CappedText::new(MAX_SVG - 512);
                        let mut pen = Pen {
                            d: &mut d,
                            ink: &mut ink,
                            ox: x * size,
                            oy: y * size,
                            s,
                            baseline,
                            cur: (0.0, 0.0),
                        };
                        f.outline_glyph(g, &mut pen);
                        if d.exceeded {
                            return refusal("output_too_large", "glyph path exceeds SVG budget");
                        }
                        if !d.is_empty() {
                            let _ = write!(body, r#"<path d="{d}"/>"#);
                        }
                    }
                    _ => {
                        missing.insert(format!("U+{:04X}", char_code));
                        missing_fonts.insert(font.clone());
                    }
                }
            }
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                dashed,
                ..
            } => {
                *counts.entry("lines").or_default() += 1;
                let (x0, w, t) = (x * size, width * size, (thickness * size).max(1e-6));
                let yc = y * size;
                if !finite(&[x0, w, t, yc]) {
                    return refusal("resource_limit", "invalid line geometry");
                }
                if *dashed && (w / (6.0 * t)).ceil() > MAX_ITEMS as f64 {
                    return refusal("resource_limit", "dash segment budget exceeded");
                }
                let mut segs = vec![(x0, w)];
                if *dashed {
                    *counts.entry("dashed_lines").or_default() += 1;
                    segs.clear();
                    let mut s = 0.0;
                    while s < w {
                        segs.push((x0 + s, (3.0 * t).min(w - s)));
                        s += 6.0 * t;
                    }
                }
                // A zero-area rule (a strut) draws nothing, so it is not ink.
                for (sx, sw) in segs.into_iter().filter(|s| s.1 > 0.0 && *thickness > 0.0) {
                    let _ = write!(
                        body,
                        r#"<rect x="{sx:.3}" y="{:.3}" width="{sw:.3}" height="{t:.3}"/>"#,
                        yc - t / 2.0
                    );
                    ink.add(sx, baseline - (yc - t / 2.0));
                    ink.add(sx + sw, baseline - (yc + t / 2.0));
                }
            }
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                ..
            } => {
                *counts.entry("rects").or_default() += 1;
                let (rx, ry, rw, rh) = (x * size, y * size, width * size, height * size);
                if !finite(&[rx, ry, rw, rh]) {
                    return refusal("resource_limit", "invalid rectangle geometry");
                }
                if rw <= 0.0 || rh <= 0.0 {
                    continue;
                }
                let _ = write!(
                    body,
                    r#"<rect x="{rx:.3}" y="{ry:.3}" width="{rw:.3}" height="{rh:.3}"/>"#
                );
                ink.add(rx, baseline - ry);
                ink.add(rx + rw, baseline - ry - rh);
            }
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                ..
            } => {
                *counts.entry("paths").or_default() += 1;
                if !fill {
                    *counts.entry("stroked_paths").or_default() += 1;
                }
                let (ox, oy) = (x * size, y * size);
                if !finite(&[ox, oy]) || commands.len() > MAX_PATH_COMMANDS {
                    return refusal("resource_limit", "path geometry/command budget exceeded");
                }
                let mut d = CappedText::new(MAX_SVG - 512);
                let mut cur = (0.0, 0.0);
                let pt = |px: f64, py: f64, d: &mut CappedText, c: char| {
                    let (a, b) = (ox + px * size, oy + py * size);
                    if !finite(&[a, b]) {
                        d.exceeded = true;
                    }
                    let _ = write!(d, "{c}{a:.3} {b:.3}");
                    (a, b)
                };
                for c in commands {
                    match *c {
                        PathCommand::MoveTo { x, y } => cur = pt(x, y, &mut d, 'M'),
                        PathCommand::LineTo { x, y } => {
                            let e = pt(x, y, &mut d, 'L');
                            ink.add(cur.0, baseline - cur.1);
                            ink.add(e.0, baseline - e.1);
                            cur = e;
                        }
                        PathCommand::QuadTo { x1, y1, x, y } => {
                            let c1 = pt(x1, y1, &mut d, 'Q');
                            let e = pt(x, y, &mut d, ' ');
                            ink.add(cur.0, baseline - cur.1);
                            ink.quad(cur, c1, e, baseline);
                            cur = e;
                        }
                        PathCommand::CubicTo {
                            x1,
                            y1,
                            x2,
                            y2,
                            x,
                            y,
                        } => {
                            let c1 = pt(x1, y1, &mut d, 'C');
                            let c2 = pt(x2, y2, &mut d, ' ');
                            let e = pt(x, y, &mut d, ' ');
                            ink.add(cur.0, baseline - cur.1);
                            ink.cubic([cur, c1, c2, e], baseline);
                            cur = e;
                        }
                        PathCommand::Close => d.push('Z'),
                    }
                }
                if d.exceeded {
                    return refusal("output_too_large", "path exceeds SVG budget");
                }
                let _ = write!(
                    body,
                    r#"<path d="{d}"{}/>"#,
                    if *fill {
                        ""
                    } else {
                        r#" fill="none" stroke="black""#
                    }
                );
            }
        }
        if body.exceeded {
            return refusal("output_too_large", "SVG exceeds 4 MiB");
        }
    }
    if !missing.is_empty() {
        return json!({"ok": false, "error": {"code": "missing_glyph", "message": "characters have no outline in the bundled KaTeX fonts",
                      "code_points": missing.into_iter().collect::<Vec<_>>(),
                      "fonts": missing_fonts.into_iter().collect::<Vec<_>>()}});
    }
    let (w, h, dp) = (advance * size, list.height * size, list.depth * size);
    // MuPDF falls back to a 1x1 page for sub-point SVG viewports; keep its
    // viewport at least 1 pt while zero-advance math metrics stay unchanged.
    let (bw, bh) = (w.max(MIN_BOX), (h + dp).max(MIN_BOX));
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {bw:.3} {bh:.3}" width="{bw:.3}pt" height="{bh:.3}pt" overflow="visible"><g fill="#000000">{body}</g></svg>"##
    );
    if svg.len() > MAX_SVG {
        return refusal("output_too_large", "SVG exceeds 4 MiB");
    }
    json!({"ok": true, "svg": svg,
           "metrics": {"advance": w, "ascent": h, "descent": dp,
                       "ink": ink.0.map(|b| json!({"x0": b[0], "y0": b[1], "x1": b[2], "y1": b[3]}))},
           "structure": counts, "fonts": fonts_used.into_iter().collect::<Vec<_>>()})
}

// ---- Typed formula API (used by the editing engine) -------------------------------------------

/// Measurements in points from the baseline origin (y up), as the reference helper reports them.
#[derive(Debug, Clone, PartialEq)]
pub struct Metrics {
    pub advance: f64,
    pub ascent: f64,
    pub descent: f64,
    /// Ink bounds `[x0, y0, x1, y1]` (y up), `None` for an inkless formula.
    pub ink: Option<[f64; 4]>,
}

/// One rendered formula: the restricted SVG plus its metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct Artifact {
    pub svg: String,
    pub metrics: Metrics,
}

/// A typed refusal. `code` is the product code (`invalid_syntax`, `unsupported_syntax`,
/// `missing_glyph`, `source_too_large`, `renderer_output_limit`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormulaError {
    pub code: String,
    pub message: String,
}

fn typed(value: &Value) -> Result<Artifact, FormulaError> {
    let bad = |m: &str| FormulaError {
        code: "renderer_failed".into(),
        message: m.into(),
    };
    if value["ok"] != true {
        let e = &value["error"];
        let text = |k: &str| e[k].as_str().map(str::to_owned);
        return Err(FormulaError {
            code: text("kind")
                .or_else(|| text("code"))
                .unwrap_or_else(|| "renderer_failed".into()),
            message: text("message").unwrap_or_default(),
        });
    }
    let m = &value["metrics"];
    let num = |k: &str| m[k].as_f64().ok_or_else(|| bad("missing metric"));
    let ink = match m["ink"].as_object() {
        Some(i) => Some([
            i["x0"].as_f64().ok_or_else(|| bad("bad ink"))?,
            i["y0"].as_f64().ok_or_else(|| bad("bad ink"))?,
            i["x1"].as_f64().ok_or_else(|| bad("bad ink"))?,
            i["y1"].as_f64().ok_or_else(|| bad("bad ink"))?,
        ]),
        None => None,
    };
    Ok(Artifact {
        svg: value["svg"]
            .as_str()
            .ok_or_else(|| bad("missing svg"))?
            .to_owned(),
        metrics: Metrics {
            advance: num("advance")?,
            ascent: num("ascent")?,
            descent: num("descent")?,
            ink,
        },
    })
}

/// Owns the font cache; reuse one `Renderer` across calls.
#[derive(Default)]
pub struct Renderer {
    fonts: HashMap<String, Option<Vec<u8>>>,
}

impl Renderer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Render one LaTeX expression (no delimiters). Panics inside layout become typed refusals.
    pub fn render(
        &mut self,
        tex: &str,
        display: bool,
        size_pt: f64,
    ) -> Result<Artifact, FormulaError> {
        typed(&render(tex, display, size_pt, &mut self.fonts))
    }
}

/// A formula as PDF Form XObject content: origin at the baseline, y up, paths and one fill colour only.
#[derive(Debug, Clone, PartialEq)]
pub struct FormContent {
    pub content: String,
    /// `[llx, lly, urx, ury]` covering the logical box and all ink.
    pub bbox: [f64; 4],
}

fn pdf_number(v: f64) -> String {
    let t = format!("{v:.3}");
    let t = t.trim_end_matches('0').trim_end_matches('.');
    if t.is_empty() || t == "-0" {
        "0".into()
    } else {
        t.to_owned()
    }
}

/// Convert the probe's SVG subset (`<g fill="#rrggbb">` holding absolute `path` and `rect` elements)
/// to PDF content. Anything else is refused: the form must hold paths and a fill colour only.
pub fn svg_to_pdf_content(svg: &str, m: &Metrics) -> Result<FormContent, FormulaError> {
    let bad = |m: &str| FormulaError {
        code: "renderer_failed".into(),
        message: m.into(),
    };
    let g = svg
        .find("<g fill=\"#")
        .ok_or_else(|| bad("svg has no fill group"))?;
    let hex = svg.get(g + 10..g + 16).ok_or_else(|| bad("bad fill"))?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || svg.get(g + 16..g + 18) != Some("\">") {
        return Err(bad("bad fill colour"));
    }
    let channel = |i: usize| f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap_or(0)) / 255.0;
    let mut out = format!(
        "{} {} {} rg\n",
        pdf_number(channel(0)),
        pdf_number(channel(2)),
        pdf_number(channel(4))
    );
    let flip = |y: f64| pdf_number(m.ascent - y);
    let mut rest = &svg[g + 18..];
    loop {
        if let Some(tail) = rest.strip_prefix("</g></svg>") {
            if !tail.trim().is_empty() {
                return Err(bad("trailing svg content"));
            }
            break;
        } else if let Some(r) = rest.strip_prefix("<path d=\"") {
            let end = r.find('"').ok_or_else(|| bad("unterminated path"))?;
            if r[end..].starts_with("\" stroke=") || r[end..].starts_with("\" fill=\"none\"") {
                return Err(FormulaError {
                    code: "unsupported_syntax".into(),
                    message:
                        "this formula draws stroked outlines, which formula forms do not allow"
                            .into(),
                });
            }
            if !r[end..].starts_with("\"/>") {
                return Err(bad("unexpected path attribute"));
            }
            let mut i = 0;
            let d = &r.as_bytes()[..end];
            let mut args: Vec<f64> = Vec::new();
            let mut cmd = 0u8;
            // Commands may be glued to the neighbouring numbers ("9.194C7.180"), so scan characters.
            // State: current and sub-path start point (SVG space), needed to turn quadratics into cubics.
            let (mut cur, mut start) = ((0.0_f64, 0.0_f64), (0.0_f64, 0.0_f64));
            let mut flush =
                |cmd: u8, args: &mut Vec<f64>, out: &mut String| -> Result<(), FormulaError> {
                    let arity = match cmd {
                        b'M' | b'L' => 2,
                        b'Q' => 4,
                        b'C' => 6,
                        b'Z' => 0,
                        _ => return Err(bad("unsupported path command")),
                    };
                    if args.len() != arity {
                        return Err(bad("wrong path argument count"));
                    }
                    match cmd {
                        b'M' => {
                            *out += &format!("{} {} m\n", pdf_number(args[0]), flip(args[1]));
                            cur = (args[0], args[1]);
                            start = cur;
                        }
                        b'L' => {
                            *out += &format!("{} {} l\n", pdf_number(args[0]), flip(args[1]));
                            cur = (args[0], args[1]);
                        }
                        b'Q' => {
                            // Exact degree elevation: C1 = P0 + 2/3 (Q - P0), C2 = P2 + 2/3 (Q - P2).
                            let (c1, c2) = (
                                (
                                    cur.0 + 2.0 / 3.0 * (args[0] - cur.0),
                                    cur.1 + 2.0 / 3.0 * (args[1] - cur.1),
                                ),
                                (
                                    args[2] + 2.0 / 3.0 * (args[0] - args[2]),
                                    args[3] + 2.0 / 3.0 * (args[1] - args[3]),
                                ),
                            );
                            *out += &format!(
                                "{} {} {} {} {} {} c\n",
                                pdf_number(c1.0),
                                flip(c1.1),
                                pdf_number(c2.0),
                                flip(c2.1),
                                pdf_number(args[2]),
                                flip(args[3])
                            );
                            cur = (args[2], args[3]);
                        }
                        b'C' => {
                            *out += &format!(
                                "{} {} {} {} {} {} c\n",
                                pdf_number(args[0]),
                                flip(args[1]),
                                pdf_number(args[2]),
                                flip(args[3]),
                                pdf_number(args[4]),
                                flip(args[5])
                            );
                            cur = (args[4], args[5]);
                        }
                        _ => {
                            *out += "h\n";
                            cur = start;
                        }
                    }
                    args.clear();
                    Ok(())
                };
            while i < d.len() {
                match d[i] {
                    b' ' => i += 1,
                    c @ (b'M' | b'L' | b'Q' | b'C' | b'Z') => {
                        if cmd != 0 {
                            flush(cmd, &mut args, &mut out)?;
                        }
                        cmd = c;
                        i += 1;
                    }
                    b'-' | b'.' | b'0'..=b'9' => {
                        let start = i;
                        i += 1;
                        while i < d.len() && (d[i].is_ascii_digit() || d[i] == b'.') {
                            i += 1;
                        }
                        let v = std::str::from_utf8(&d[start..i])
                            .ok()
                            .and_then(|t| t.parse::<f64>().ok())
                            .filter(|v| v.is_finite());
                        args.push(v.ok_or_else(|| bad("bad path number"))?);
                    }
                    other => {
                        return Err(bad(&format!(
                            "unsupported path character {:?}",
                            other as char
                        )));
                    }
                }
            }
            if cmd == 0 {
                return Err(bad("empty path"));
            }
            flush(cmd, &mut args, &mut out)?;
            out += "f\n";
            rest = &r[end + 3..];
        } else if let Some(r) = rest.strip_prefix("<rect ") {
            let end = r.find("/>").ok_or_else(|| bad("unterminated rect"))?;
            let attr = |k: &str| -> Result<f64, FormulaError> {
                let key = format!("{k}=\"");
                let at = r[..end].find(&key).ok_or_else(|| bad("rect attribute"))? + key.len();
                let stop = r[at..end].find('"').ok_or_else(|| bad("rect attribute"))?;
                r[at..at + stop]
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| bad("rect number"))
            };
            let (x, y, w, h) = (attr("x")?, attr("y")?, attr("width")?, attr("height")?);
            out += &format!(
                "{} {} {} {} re\nf\n",
                pdf_number(x),
                flip(y + h),
                pdf_number(w),
                pdf_number(h)
            );
            rest = &r[end + 2..];
        } else {
            return Err(bad("unsupported svg element"));
        }
    }
    let mut bbox = [
        0.0_f64.min(m.ink.map_or(0.0, |i| i[0])),
        -m.descent,
        m.advance.max(m.ink.map_or(0.0, |i| i[2])),
        m.ascent,
    ];
    if let Some(i) = m.ink {
        bbox[1] = bbox[1].min(i[1]);
        bbox[3] = bbox[3].max(i[3]);
    }
    Ok(FormContent {
        content: out,
        // Round outward so the form's bbox never clips ink or the logical box.
        bbox: [
            (bbox[0] * 1000.0).floor() / 1000.0,
            (bbox[1] * 1000.0).floor() / 1000.0,
            (bbox[2] * 1000.0).ceil() / 1000.0,
            (bbox[3] * 1000.0).ceil() / 1000.0,
        ],
    })
}

#[cfg(test)]
mod formula_api_tests {
    use super::*;

    #[test]
    fn renderer_returns_typed_artifacts_and_typed_refusals() {
        let mut r = Renderer::new();
        let a = r.render(r"\frac{a}{b}+x^{2}", false, 10.0).unwrap();
        assert!(a.metrics.advance > 10.0 && a.metrics.ascent > 5.0 && a.metrics.ink.is_some());
        for (tex, code) in [
            (r"\frac{1}{2}{", "invalid_syntax"),
            (r"\nosuchcommand", "unsupported_syntax"),
            (r"\text{日本}", "missing_glyph"),
        ] {
            assert_eq!(r.render(tex, false, 10.0).unwrap_err().code, code, "{tex}");
        }
        let big = "x".repeat(MAX_SOURCE + 1);
        assert_eq!(
            r.render(&big, false, 10.0).unwrap_err().code,
            "source_too_large"
        );
        assert_eq!(r.render("x", false, 0.5).unwrap_err().code, "bad_request");
    }

    #[test]
    fn svg_converts_to_path_and_fill_operators_only() {
        let mut r = Renderer::new();
        for tex in [
            r"\frac{a}{b}+\sqrt{x^{2}}",
            r"\begin{pmatrix}1&2\\3&4\end{pmatrix}",
            r"\sum_{i=1}^{n}\text{ğ}",
        ] {
            let a = r.render(tex, true, 12.0).unwrap();
            let f = svg_to_pdf_content(&a.svg, &a.metrics).unwrap();
            let ops: std::collections::BTreeSet<&str> = f
                .content
                .lines()
                .filter_map(|l| l.split(' ').next_back())
                .collect();
            assert!(
                ops.iter()
                    .all(|o| ["rg", "m", "l", "c", "h", "f", "re"].contains(o)),
                "{tex}: {ops:?}"
            );
            assert!(f.content.starts_with("0 0 0 rg\n"));
            assert!(
                f.bbox[0] <= 0.0
                    && f.bbox[2] >= a.metrics.advance
                    && f.bbox[3] >= a.metrics.ascent
                    && f.bbox[1] <= -a.metrics.descent
            );
        }
        let m = Metrics {
            advance: 5.0,
            ascent: 4.0,
            descent: 1.0,
            ink: None,
        };
        let stroked = "<svg><g fill=\"#000000\"><path d=\"M1 2L3 4Z\" stroke=\"black\"/></g></svg>";
        assert_eq!(
            svg_to_pdf_content(stroked, &m).unwrap_err().code,
            "unsupported_syntax"
        );
        for bad in [
            "<svg><g fill=\"#000000\"><text>x</text></g></svg>",
            "<svg><g fill=\"#000000\"><path d=\"M1 2A3 4 5 6\"/></g></svg>",
            "<svg><g fill=\"#00000\"><path d=\"M1 2Z\"/></g></svg>",
            "<svg><g fill=\"#000000\"><path d=\"M1 2Z\"/></g></svg><script/>",
        ] {
            assert!(svg_to_pdf_content(bad, &m).is_err(), "{bad}");
        }
    }
}
