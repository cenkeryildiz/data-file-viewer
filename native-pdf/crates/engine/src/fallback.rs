//! Source-font proof for native line edits. No substitute face is installed or
//! silently embedded. Unsupported encoding/shaping is an explicit refusal.
use dfv_pdf_protocol::errors::{ErrorBody, REFUSED};
use pdfcraft_cos::{Dict, Document, Object};
use crate::edit_metrics::Metrics;
use pdfcraft_model::Page;

pub fn refused(reason: &'static str, message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason(reason)
}
pub(crate) fn font_dict(
    document: &Document,
    page: &Page,
    resource: &str,
) -> Result<Dict, ErrorBody> {
    let resources = page.dict.get(b"Resources").and_then(|v| document.dict(v));
    resources
        .and_then(|d| d.get(b"Font").and_then(|v| document.dict(v)))
        .and_then(|d| d.get(resource.as_bytes()).and_then(|v| document.dict(v)))
        .ok_or_else(|| {
            refused(
                "source_font_unavailable",
                "The source font cannot be resolved safely.",
            )
        })
}
pub fn fonts(document: &Document, page: &Page) -> Result<Dict, ErrorBody> {
    page.dict
        .get(b"Resources")
        .and_then(|v| document.dict(v))
        .and_then(|d| d.get(b"Font").and_then(|v| document.dict(v)))
        .ok_or_else(|| {
            refused(
                "source_font_unavailable",
                "The source font resources are unavailable.",
            )
        })
}
pub fn prove(
    document: &Document,
    page: &Page,
    resource: &str,
    text: &str,
) -> Result<Metrics, ErrorBody> {
    let font = font_dict(document, page, resource)?;
    if font
        .name(b"Encoding")
        .is_some_and(|name| name.ends_with(b"-V"))
    {
        return Err(refused(
            "source_font_vertical",
            "This font writes text vertically; editing it needs a vertical-text adapter and nothing was changed.",
        ));
    }
    let type3 = font.name(b"Subtype") == Some(b"Type3");
    if type3 && !type3_readable(document, &font) {
        return Err(refused(
            "source_font_type3",
            "This font draws each character with its own drawing instructions and has no text mapping, width table or plain horizontal scale to edit through; nothing was changed.",
        ));
    }
    encoding_gate(document, &font)?;
    let metrics = Metrics::from_dict(document, &font);
    if let Some(reason) = metrics.refusal() {
        return Err(refused(reason, match reason {
            "source_font_vertical" => "This font writes text vertically; editing it needs a vertical-text adapter and nothing was changed.",
            "source_cmap_usecmap" => "The CMap of this font builds on another CMap that cannot be followed safely, so the codes of new text cannot be derived; nothing was changed.",
            "source_cmap_mixed_codespace" => "The mixed-width encoding does not identify a verified embedded glyph for writing.",
            _ => "The embedded encoding cannot be read or checked against an embedded glyph; nothing was changed.",
        }));
    }
    if metrics.visual_order {
        return Err(refused(
            "text_shaping_script_unsupported",
            "This font lays Indic text out in visual order, so its characters cannot be edited one by one; nothing was changed.",
        ));
    }
    if let Some(error) = shaping_refusal(text) {
        return Err(error);
    }
    let encoded = metrics.encode(text).ok_or_else(|| {
        let mut missing = Vec::new();
        for c in text.chars() {
            if missing.len() < 32
                && !missing.contains(&c)
                && metrics.encode(&c.to_string()).is_none()
            {
                missing.push(c);
            }
        }
        // shortcut: a drawn (Type 3) font is edited with the characters it already draws; it never takes a fallback face, upgrade when a user needs new characters in one.
        if type3 {
            return refused(
                "source_font_type3_glyph",
                "This font draws only the characters it already holds, and a replacement character is not one of them. Nothing was changed.",
            )
            .detail("missing", serde_json::json!(missing));
        }
        refused(
            "missing_glyph",
            "The source font cannot encode every replacement character. No fallback font was used.",
        )
        .detail("missing", serde_json::json!(missing))
        .detail("font", serde_json::json!(metrics.base_font))
        .detail("tier", serde_json::json!("B"))
    })?;
    if text.contains('€') && mac_currency(document, &font, &metrics) {
        return Err(refused(
            "missing_glyph",
            "The source font cannot encode every replacement character. No fallback font was used.",
        )
        .detail("missing", serde_json::json!(['€']))
        .detail("font", serde_json::json!(metrics.base_font))
        .detail("tier", serde_json::json!("B")));
    }
    if metrics.decode(&encoded) != text {
        return Err(refused(
            "source_encoding_ambiguous",
            "The source encoding does not round-trip the requested text exactly.",
        ));
    }
    builtin_gate(document, &font, &metrics, &encoded)?;
    let absent = absent_from_subset(document, &font, &encoded, &metrics);
    if !absent.is_empty() {
        return Err(refused(
            "missing_glyph",
            "The embedded font subset holds no outline for every replacement character. No fallback font was used.",
        )
        .detail("missing", serde_json::json!(absent))
        .detail("font", serde_json::json!(metrics.base_font))
        .detail("tier", serde_json::json!("B")));
    }
    Ok(metrics)
}

/// Whether this font would write the euro as code 0xDB of /MacRomanEncoding. The Mac OS table puts the euro there, while a
/// PDF draws the currency sign (ISO 32000, Annex D.2), so the euro is not in the font until /Differences or a /ToUnicode says so.
pub(crate) fn mac_currency(document: &Document, font: &Dict, metrics: &pdfcraft_fonts::pdf::Metrics) -> bool {
    let named = match font.get(b"Encoding").map(|v| document.resolve(v)).as_deref() {
        Some(Object::Name(n)) => n.as_slice() == b"MacRomanEncoding",
        Some(Object::Dict(d)) => d.name(b"BaseEncoding") == Some(b"MacRomanEncoding"),
        _ => false,
    };
    named && metrics.encode("€").is_some_and(|b| b == [0xDB])
}

/// Why `text` cannot be drawn one character after another, as a typed refusal; `None` for text that can (Latin,
/// Greek, Cyrillic, CJK and the like, with ligature-forming letters such as "fi" included: they are written as
/// the separate characters they are).
// shortcut: a single-direction right-to-left run (Hebrew, Arabic) is refused as `text_shaping_unsupported` too.
// Drawing it needs glyphs in visual order from a shaping pass (`pdfcraft_fonts::source_shaping::shape` gives the
// glyph ids and the logical text of each), an embedded face that kept its GSUB (subsets rarely do), and logical
// readback through ActualText; upgrade when a full embedded right-to-left face is a reported need.
pub(crate) fn shaping_refusal(text: &str) -> Option<ErrorBody> {
    let (mut right, mut left, mut complex, mut control) = (false, false, false, false);
    for c in text.chars() {
        let u = c as u32;
        if matches!(u, 0x0590..=0x08ff | 0xfb1d..=0xfdff | 0xfe70..=0xfeff | 0x10800..=0x10fff | 0x1e800..=0x1efff) {
            right = true;
        } else if matches!(u, 0x0900..=0x109f | 0x1780..=0x17ff | 0x19e0..=0x19ff | 0x1ab0..=0x1aff | 0x200b..=0x200d) {
            complex = true;
        } else if matches!(u, 0x200e | 0x200f | 0x202a..=0x202e | 0x2066..=0x2069) {
            control = true;
        } else if c.is_alphabetic() || c.is_ascii_digit() {
            left = true;
        }
    }
    Some(if control || (right && (left || complex)) {
        refused(
            "text_shaping_bidi_mixed",
            "This text mixes writing directions or carries direction controls, so its order would have to be rearranged; nothing was changed.",
        )
    } else if complex {
        refused(
            "text_shaping_script_unsupported",
            "This script (Indic, Thai, Lao, Tibetan, Myanmar, Khmer or stacked marks) needs contextual shaping that is not available; nothing was changed.",
        )
    } else if right {
        refused(
            "text_shaping_unsupported",
            "Right-to-left text needs source-aware shaping and visual-order writing that is not available; no substitute was used.",
        )
    } else {
        return None;
    })
}

/// A Type 0 font's code-to-CID map must be readable from the PDF itself; otherwise the bytes written would be a guess.
/// Embedded CMap streams are judged by `edit_metrics`.
/// (A simple font's code meaning is checked by `builtin_gate`, which needs the codes of the new text.)
// shortcut: predefined CMaps (UniJIS, UniGB, 90ms-RKSJ, ...) need their CMap files, which are not bundled.
fn encoding_gate(document: &Document, font: &Dict) -> Result<(), ErrorBody> {
    match font.name(b"Subtype") {
        Some(b"Type0") => match font.get(b"Encoding").map(|v| document.resolve(v)).as_deref() {
            Some(Object::Name(name)) if name.as_slice() == b"Identity-H" => Ok(()),
            Some(Object::Name(name)) => Err(refused(
                "source_cmap_predefined",
                "This font maps its codes through a predefined CMap whose file is not available here, so the codes of new text cannot be derived; nothing was changed.",
            )
            .detail("encoding", serde_json::json!(String::from_utf8_lossy(name)))),
            Some(Object::Stream(_)) => Ok(()),
            _ => Err(refused("source_encoding_ambiguous", "This composite font names no readable encoding, so the codes of new text cannot be derived; nothing was changed.")),
        },
        _ => Ok(()),
    }
}

/// What an embedded simple font's program says its codes mean when the PDF gives no /Encoding or /ToUnicode.
enum Builtin {
    /// StandardEncoding, which `Metrics` assumes too.
    Standard,
    Names(Vec<Option<String>>),
}

/// A Type 1 program's built-in encoding, from the cleartext before `eexec`: `/Encoding StandardEncoding def` or
/// the `dup <code> /<name> put` array.
fn type1_builtin(program: &[u8]) -> Option<Builtin> {
    let end = program.windows(5).position(|w| w == b"eexec").unwrap_or(program.len());
    let clear = String::from_utf8_lossy(&program[..end]);
    let rest = clear[clear.find("/Encoding")? + "/Encoding".len()..].replace('/', " /");
    let mut tokens = rest.split_whitespace();
    let mut names = vec![None; 256];
    let mut any = false;
    while let Some(token) = tokens.next() {
        match token {
            "StandardEncoding" if !any => return Some(Builtin::Standard),
            "dup" => {
                let code: usize = tokens.next()?.parse().ok().filter(|c| *c < 256)?;
                let name = tokens.next()?.strip_prefix('/')?;
                (tokens.next()? == "put").then_some(())?;
                names[code] = Some(name.to_owned());
                any = true;
            }
            "def" => break,
            _ => {}
        }
    }
    any.then_some(Builtin::Names(names))
}

/// A bare CFF program's encoding (an SID font; the same glyph names `subset_cff` reads).
fn cff_builtin(program: &[u8]) -> Option<Builtin> {
    let font = skrifa::raw::ps::cff::CffFontRef::new_cff(program, 0, None).ok()?;
    let encoding = font.encoding()?;
    if encoding.predefined() == Some(skrifa::raw::ps::encoding::PredefinedEncoding::Standard) {
        return Some(Builtin::Standard);
    }
    let charset = font.charset()?;
    let names = (0..=255u8)
        .map(|code| {
            let gid = encoding.map(code).filter(|g| g.to_u32() != 0)?;
            std::str::from_utf8(font.string(charset.string_id(gid).ok()?)?).ok().map(str::to_owned)
        })
        .collect();
    Some(Builtin::Names(names))
}

/// The built-in encoding of the Type 1 or bare CFF program `descriptor` embeds.
fn embedded_builtin(document: &Document, descriptor: &Dict) -> Option<Builtin> {
    let program = |key: &[u8]| match descriptor.get(key).map(|v| document.resolve(v)).as_deref() {
        Some(Object::Stream(s)) => s.decoded_within(16 << 20).ok().map(|bytes| (bytes, s.dict.name(b"Subtype").map(<[u8]>::to_vec))),
        _ => None,
    };
    if descriptor.contains(b"FontFile") {
        program(b"FontFile").and_then(|(bytes, _)| type1_builtin(&bytes))
    } else {
        program(b"FontFile3").filter(|(_, kind)| kind.as_deref() == Some(b"Type1C")).and_then(|(bytes, _)| cff_builtin(&bytes))
    }
}

/// A simple font with an embedded program and neither /Encoding nor /ToUnicode shows the program's own code
/// meanings, while `Metrics` reads StandardEncoding. The edit is accepted when both agree on every code the new
/// text is written with (pdfTeX's OT1 fonts agree on letters, digits and most punctuation, not on a quote or a
/// ligature code); the codes of text left as it was are not rewritten, so they are not compared.
// shortcut: a TrueType program (symbolic, code to glyph through its own cmap) and a non-CFF OpenType program are
// refused, as is a Type 1 program with a non-decimal `dup` code; their code meaning is not derivable here.
// Upgrade by reading the TrueType (3,0)/(1,0) cmap with glyph names from `post`.
fn builtin_gate(document: &Document, font: &Dict, metrics: &Metrics, encoded: &[u8]) -> Result<(), ErrorBody> {
    let subtype = font.name(b"Subtype");
    if matches!(subtype, Some(b"Type0" | b"Type3")) || font.contains(b"Encoding") || font.contains(b"ToUnicode") {
        return Ok(());
    }
    let Some(descriptor) = font.get(b"FontDescriptor").and_then(|v| document.dict(v)) else {
        return Ok(());
    };
    let symbolic = descriptor.int(b"Flags").is_some_and(|f| f & 4 != 0);
    if !(descriptor.contains(b"FontFile") || descriptor.contains(b"FontFile2") || descriptor.contains(b"FontFile3"))
        || (subtype == Some(b"TrueType") && !symbolic)
    {
        return Ok(());
    }
    let unreadable = || {
        refused(
            "source_encoding_builtin",
            "This font's characters are named only by the built-in encoding of its embedded program, which cannot be read here; nothing was changed.",
        )
    };
    let names = match embedded_builtin(document, &descriptor).ok_or_else(unreadable)? {
        Builtin::Standard => return Ok(()),
        Builtin::Names(names) => names,
    };
    let mut seen = [false; 256];
    for &code in encoded {
        if std::mem::replace(&mut seen[usize::from(code)], true) {
            continue;
        }
        let glyph = names[usize::from(code)].as_deref().filter(|n| *n != ".notdef");
        let assumed = metrics.text_of(u32::from(code));
        // A letter the program names at no code is not another letter but a missing one: `absent_from_subset` says so
        // next, and the font can then be widened. A blank is not asked there, so it stays refused here.
        if glyph.is_none() && subtype == Some(b"Type1") && assumed.as_deref().is_some_and(|t| !t.trim().is_empty()) && kept_glyphs(document, font).is_some() {
            continue;
        }
        if glyph.and_then(pdfcraft_fonts::pdf::glyph_text).as_deref() != assumed.as_deref() {
            return Err(refused(
                "source_encoding_builtin",
                "The built-in encoding of this font's embedded program gives a character code another meaning than the one assumed for it, so the edit would draw a different character; nothing was changed.",
            )
            .detail("code", serde_json::json!(code))
            .detail("program_glyph", serde_json::json!(glyph))
            .detail("assumed", serde_json::json!(assumed.as_deref())));
        }
    }
    Ok(())
}

/// Whether a Type 3 font can be edited as text: a plain horizontal scale (`[a 0 0 d 0 0]`, `a > 0`), a width per
/// code and the font's own code-to-text map, which also decides what it can show.
fn type3_readable(document: &Document, font: &Dict) -> bool {
    let numbers = |key: &[u8]| -> Option<Vec<f64>> {
        document.resolve(font.get(key)?).as_array()?.iter().map(|v| document.resolve(v).as_f64()).collect()
    };
    numbers(b"FontMatrix").is_some_and(|m| m.len() == 6 && m[0] > 0. && m[1] == 0. && m[2] == 0. && m[4] == 0. && m[5] == 0.)
        && numbers(b"Widths").is_some_and(|w| !w.is_empty())
        && font.get(b"ToUnicode").is_some()
}

/// The glyph names an embedded Type1 subset says it holds; without a /CharSet (dvipdfm), the ones its program has.
fn kept_glyphs(document: &Document, font: &Dict) -> Option<std::collections::HashSet<Vec<u8>>> {
    let descriptor = font.get(b"FontDescriptor").and_then(|v| document.dict(v))?;
    match descriptor.get(b"CharSet").map(|v| document.resolve(v)).as_deref() {
        Some(Object::String(s)) => Some(
            s.bytes
                .split(|b| *b == b'/' || b.is_ascii_whitespace())
                .filter(|n| !n.is_empty())
                .map(<[u8]>::to_vec)
                .collect(),
        ),
        _ => crate::subset_extend::held_names(document, &descriptor),
    }
}
/// Whether the font can draw a space. TeX leaves gaps instead, so its subsets hold no space glyph
/// and a space typed in them shows as an empty box.
pub fn draws_space(document: &Document, page: &Page, resource: &str) -> Result<bool, ErrorBody> {
    let font = font_dict(document, page, resource)?;
    Ok(font.name(b"Subtype") != Some(b"Type1")
        || kept_glyphs(document, &font).is_none_or(|set| set.contains(b"space".as_slice())))
}

/// Characters whose code the encoding knows but whose glyph the embedded Type1 subset does not hold:
/// pdfTeX shares one /Differences encoding between faces, but each face's /CharSet lists only the
/// glyphs it kept, so drawing the code would show nothing (or .notdef).
// shortcut: only simple Type1 fonts whose glyph names can be read; others are trusted. Upgrade when
// another producer's subsets need it.
fn absent_from_subset(
    document: &Document,
    font: &Dict,
    encoded: &[u8],
    metrics: &Metrics,
) -> Vec<char> {
    if font.name(b"Subtype") != Some(b"Type1") {
        return crate::subset_extend::emptied(document, font, &metrics.decode(encoded));
    }
    let Some(set) = kept_glyphs(document, font) else {
        return vec![];
    };
    let mut names = std::collections::HashMap::new();
    // With a base encoding, a code /Differences does not name keeps the base glyph (Ghostscript output).
    let based = font
        .get(b"Encoding")
        .is_some_and(|v| match &*document.resolve(v) {
            Object::Name(_) => true,
            Object::Dict(e) => e.contains(b"BaseEncoding"),
            _ => false,
        });
    if let Some(Object::Array(diff)) = font
        .get(b"Encoding")
        .and_then(|v| document.dict(v))
        .and_then(|e| {
            e.get(b"Differences")
                .map(|v| (*document.resolve(v)).clone())
        })
    {
        let mut code = 0i64;
        for item in diff {
            match item {
                Object::Int(n) => code = n,
                Object::Name(n) => {
                    names.insert(code, n);
                    code += 1;
                }
                _ => {}
            }
        }
    }
    let builtin = (names.is_empty() && !based)
        .then(|| embedded_builtin(document, &font.get(b"FontDescriptor").and_then(|v| document.dict(v))?))
        .flatten();
    let mut absent = vec![];
    for byte in encoded {
        let text = metrics.decode(&[*byte]);
        let held = match names.get(&i64::from(*byte)) {
            Some(name) => name.as_slice() == b"space" || set.contains(name),
            // A code /Differences never names is one the document never drew, so the subset kept no outline for it.
            None if !names.is_empty() && !based => false,
            None if based => text.chars().all(|c| {
                let mut buf = [0u8; 32];
                read_fonts::ps::agl::char_to_name(c, &mut buf).is_none_or(|n| set.contains(n.as_bytes()))
            }),
            // The program's own encoding: a code it leaves unnamed draws `.notdef`, a digit as much as a letter.
            None => match &builtin {
                Some(Builtin::Names(names)) => names[usize::from(*byte)].as_ref().is_some_and(|n| n != ".notdef" && set.contains(n.as_bytes())),
                // Unreadable or Standard: a letter or digit has a known name; anything else is trusted.
                _ => text.chars().all(|c| {
                    let mut buf = [0u8; 32];
                    !c.is_ascii_alphanumeric()
                        || read_fonts::ps::agl::char_to_name(c, &mut buf).is_none_or(|n| set.contains(n.as_bytes()))
                }),
            },
        };
        if !held && !text.trim().is_empty() {
            for c in text.chars() {
                if !absent.contains(&c) {
                    absent.push(c);
                }
            }
        }
    }
    absent.truncate(32);
    absent
}

pub(crate) fn family(name: &str) -> String {
    let name = name
        .split_once('+')
        .filter(|(prefix, _)| prefix.len() == 6 && prefix.bytes().all(|c| c.is_ascii_uppercase()))
        .map_or(name, |(_, name)| name);
    let mut result = name.to_ascii_lowercase();
    for suffix in [
        "bolditalic",
        "boldoblique",
        "italic",
        "oblique",
        "regular",
        "roman",
        "bold",
    ] {
        if result.ends_with(suffix) {
            result.truncate(result.len() - suffix.len());
            break;
        }
    }
    result.trim_end_matches(['-', ',', '_', ' ']).to_owned()
}
pub fn sibling(
    document: &Document,
    page: &Page,
    current: &str,
    text: &str,
    bold: bool,
    italic: bool,
) -> Result<String, ErrorBody> {
    let source = Metrics::from_dict(document, &font_dict(document, page, current)?);
    if source.bold == bold && source.italic == italic {
        prove(document, page, current, text)?;
        return Ok(current.to_owned());
    }
    let target_family = family(&source.base_font);
    let all = fonts(document, page)?;
    let mut subset = false;
    if all.len() > 512 {
        return Err(refused(
            "source_font_limit",
            "The page has too many source font resources to select a face safely.",
        ));
    }
    for (name, value) in all.iter() {
        let Some(dict) = document.dict(value) else {
            continue;
        };
        let metrics = Metrics::from_dict(document, &dict);
        if family(&metrics.base_font) == target_family
            && metrics.bold == bold
            && metrics.italic == italic
        {
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            if prove(document, page, name, text).is_ok() {
                return Ok(name.to_owned());
            }
            subset = true;
        }
    }
    Err(refused(
        "source_style_face_unavailable",
        "The document does not provide a matching face that can encode this text.",
    )
    .detail("family", serde_json::json!(target_family))
    .detail("subset", serde_json::json!(subset)))
}

/// Font objects and all non-font resource entries must be preserved. The public
/// editor may inline an existing resource dictionary; compare resolved containers.
pub fn resource_snapshot(document: &Document, page: &Page) -> Option<Dict> {
    let mut resources = page.dict.get(b"Resources").and_then(|v| document.dict(v))?;
    if let Some(fonts) = resources.get(b"Font").and_then(|v| document.dict(v)) {
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
    }
    Some(resources)
}

#[derive(Debug, Clone)]
struct Face {
    file: String,
    label: String,
    name: String,
    bytes: std::borrow::Cow<'static, [u8]>,
}
fn inter() -> Face {
    Face {
        file: "Inter-Regular.ttf".into(),
        label: "Inter Regular".into(),
        name: "Inter-Regular".into(),
        bytes: std::borrow::Cow::Borrowed(include_bytes!("../../../assets/fonts/Inter-Regular.ttf")),
    }
}

/// The face class of a source font: serif/sans/mono (fixed pitch outranks serif) and style.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Want {
    pub(crate) mono: bool,
    pub(crate) serif: bool,
    pub(crate) bold: bool,
    pub(crate) italic: bool,
}
pub(crate) fn want(document: &Document, font: &Dict, metrics: &pdfcraft_fonts::pdf::Metrics, name: &str) -> Want {
    let flags = font
        .get(b"FontDescriptor")
        .and_then(|v| document.dict(v))
        .and_then(|d| d.int(b"Flags"))
        .unwrap_or(0);
    let has = |words: &[&str]| words.iter().any(|w| name.contains(w));
    Want {
        mono: flags & 1 != 0 || has(&["courier", "mono", "consol", "menlo", "typewriter", "lmtt", "cmtt"]),
        serif: flags & 2 != 0
            || (!has(&["sans", "gothic"])
                && has(&[
                    "times", "georgia", "garamond", "palatino", "minion", "serif", "roman", "cmr", "lmr", "bookman", "century", "cambria",
                    "caladea", "constantia", "baskerville", "bodoni", "didot", "caslon", "goudy", "sabon", "charter", "utopia", "antiqua",
                    "libertin", "merriweather", "playfair", "tinos", "nimbusrom", "termes", "pagella", "schola", "bonum", "stix",
                ])),
        bold: metrics.bold,
        italic: metrics.italic,
    }
}

/// A complete face of the wanted class that draws `text`, nearest in mean advance to the source's
/// own widths for the same characters (`Ok(.., true)`); else the bundled Inter Regular for upright
/// regular text of another class (`Ok(.., false)`); else a refusal. Never a simulated style.
fn choose(
    want: Want,
    text: &str,
    source_mean: Option<f64>,
    entries: &[crate::local_fonts::Entry],
    missing: &[char],
    shaped: bool,
) -> Result<(Face, bool), ErrorBody> {
    let plain = !(want.mono || want.serif || want.bold || want.italic);
    if plain && pdfcraft_fonts::embedding::covers(inter().bytes.as_ref(), text) {
        return Ok((inter(), true));
    }
    let mut chars: Vec<char> = text.chars().filter(|c| !matches!(c, '\n' | '\r')).collect();
    chars.sort_unstable();
    chars.dedup();
    let mut best: Option<(f64, Face)> = None;
    let mut read = 0;
    for entry in entries.iter().filter(|e| {
        !e.restricted
            && e.bold == want.bold
            && e.italic == want.italic
            && e.mono == want.mono
            && (want.mono || e.serif == Some(want.serif))
    }) {
        if read >= 8 {
            break;
        }
        let Some(bytes) = crate::local_fonts::read(entry) else {
            continue;
        };
        // Few installed faces hold a shaped script, so only those that do count toward the limit.
        read += usize::from(!shaped);
        if pdfcraft_fonts::embedding::validate(&bytes).is_err() || !pdfcraft_fonts::embedding::covers(&bytes, text) {
            continue;
        }
        if shaped {
            // The first face that shapes every contextual glyph is taken.
            if crate::text_edit::shaped::shape(&bytes, text).is_err() {
                continue;
            }
            read = 8;
        }
        let delta = source_mean
            .zip(crate::local_fonts::mean_advance(&bytes, &chars))
            .map_or(0., |(a, b)| (a - b).abs());
        if best.as_ref().is_none_or(|(d, _)| delta < *d) {
            let style = match (want.bold, want.italic) {
                (false, false) => "Regular",
                (true, false) => "Bold",
                (false, true) => "Italic",
                (true, true) => "Bold Italic",
            };
            best = Some((
                delta,
                Face {
                    file: entry.path.file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned()),
                    label: format!("{} {style}", entry.family),
                    name: entry.postscript.clone(),
                    bytes: std::borrow::Cow::Owned(bytes),
                },
            ));
        }
    }
    if let Some((_, face)) = best {
        return Ok((face, true));
    }
    if want.bold || want.italic {
        return Err(refused(
            "fallback_style_unavailable",
            "No local face of this class offers the requested style; no simulated style was applied.",
        ));
    }
    if !plain && pdfcraft_fonts::embedding::covers(inter().bytes.as_ref(), text) {
        return Ok((inter(), false));
    }
    Err(refused("fallback_unavailable", "No local or bundled face of this class can draw every requested character; no text was changed.")
        .detail("missing", serde_json::json!(missing)))
}

/// The lowercase font name without a subset tag (`ABCDEF+`).
pub(crate) fn plain_name(base_font: &str) -> String {
    base_font
        .split_once('+')
        .filter(|(prefix, _)| prefix.len() == 6 && prefix.bytes().all(|c| c.is_ascii_uppercase()))
        .map_or(base_font, |(_, name)| name)
        .to_ascii_lowercase()
}
/// Math and symbol faces, which prose never uses (formulas are edited through their own path).
pub(crate) fn math_name(name: &str) -> bool {
    [
        "cmmi", "cmsy", "cmex", "msam", "msbm", "lmmath", "eufm", "rsfs", "stmary", "wasy", "mathematicalpi", "symbol",
        "cmbsy", "lmsy", "lmmi", "lmex",
    ]
    .iter()
    .any(|stem| name.contains(stem))
}

/// A preparation-only offer. Its chosen program and text are immutable until commit.
#[derive(Debug, Clone)]
pub struct Plan {
    face: Face,
    class_matched: bool,
    class: &'static str,
    missing: Vec<char>,
    id: String,
}
impl Plan {
    pub fn for_text(
        document: &Document,
        page: &Page,
        resource: &str,
        text: &str,
        _size: f64,
    ) -> Result<Option<Self>, ErrorBody> {
        match prove(document, page, resource, text) {
            Ok(_) => return Ok(None),
            Err(e) if e.reason == "missing_glyph" => {}
            Err(e) => return Err(e),
        }
        let dictionary = font_dict(document, page, resource)?;
        let metrics = Metrics::from_dict(document, &dictionary);
        let name = plain_name(&metrics.base_font);
        if math_name(&name)
        {
            return Err(refused(
                "fallback_unavailable",
                "Math fonts need formula editing; no prose fallback was offered.",
            ));
        }
        let class = want(document, &dictionary, &metrics, &name);
        let mut missing = Vec::new();
        for c in text.chars().filter(|c| !matches!(c, '\n' | '\r')) {
            if metrics.encode(&c.to_string()).is_none() && !missing.contains(&c) {
                missing.push(c);
            }
        }
        let mut seen: Vec<char> = text.chars().filter(|c| !matches!(c, '\n' | '\r')).collect();
        seen.sort_unstable();
        seen.dedup();
        let widths: Vec<f64> = seen
            .iter()
            .filter_map(|c| metrics.encode(&c.to_string()))
            .filter_map(|b| metrics.codes(&b).first().map(|(code, _)| metrics.width(*code)))
            .filter(|w| *w > 0.)
            .collect();
        let source_mean = (!widths.is_empty()).then(|| widths.iter().sum::<f64>() / widths.len() as f64);
        let (face, class_matched) = choose(class, text, source_mean, crate::local_fonts::system(), &missing, false)?;
        let identity=serde_json::to_vec(&serde_json::json!({"source_resource":resource,"text":text,"program_sha256":crate::verify::digest(&face.bytes),"scope":"whole_paragraph"})).map_err(|_|refused("fallback_unavailable","The fallback identity could not be bound safely."))?;
        Ok(Some(Self {
            face,
            class_matched,
            class: match (class.mono, class.serif) {
                (true, _) => "mono",
                (false, true) => "serif",
                _ => "sans",
            },
            missing,
            id: crate::verify::digest(&identity),
        }))
    }
    /// The offer for new text with no source font on the page: a complete face of `class` (`sans`, `serif`
    /// or `mono`) that draws every character, from the local fonts or the bundled one.
    pub fn for_new_text(text: &str, class: &str) -> Result<Self, ErrorBody> {
        // No face is offered for text that no face here could draw as plain characters.
        if let Some(error) = shaping_refusal(text) {
            return Err(error);
        }
        let missing: Vec<char> = {
            let mut m: Vec<char> = text
                .chars()
                .filter(|c| !c.is_control() && !pdfcraft_fonts::embedding::covers(inter().bytes.as_ref(), &c.to_string()))
                .collect();
            m.sort_unstable();
            m.dedup();
            m
        };
        let class_want = Want { mono: class == "mono", serif: class == "serif", bold: false, italic: false };
        let (face, class_matched) = choose(class_want, text, None, crate::local_fonts::system(), &missing, false)?;
        let identity = serde_json::to_vec(&serde_json::json!({"source_resource":null,"text":text,"program_sha256":crate::verify::digest(&face.bytes),"scope":"new_text"}))
            .map_err(|_| refused("fallback_unavailable", "The fallback identity could not be bound safely."))?;
        Ok(Self { face, class_matched, class: match class { "mono" => "mono", "serif" => "serif", _ => "sans" }, missing, id: crate::verify::digest(&identity) })
    }
    /// The offer for text that must be shaped: a complete face that draws every character, in the class of
    /// the page font `like`, or else of `class`.
    pub fn for_shaped(document: &Document, page: &Page, like: Option<&str>, text: &str, class: &str) -> Result<Self, ErrorBody> {
        let want_class = match like {
            Some(resource) => {
                let dictionary = font_dict(document, page, resource)?;
                let metrics = Metrics::from_dict(document, &dictionary);
                want(document, &dictionary, &metrics, &plain_name(&metrics.base_font))
            }
            None => Want { mono: class == "mono", serif: class == "serif", bold: false, italic: false },
        };
        let (face, class_matched) = choose(want_class, text, None, crate::local_fonts::system(), &[], true)?;
        let identity = serde_json::to_vec(&serde_json::json!({"source_resource":like,"text":text,"program_sha256":crate::verify::digest(&face.bytes),"scope":"shaped_line"}))
            .map_err(|_| refused("fallback_unavailable", "The fallback identity could not be bound safely."))?;
        let class = match (want_class.mono, want_class.serif) { (true, _) => "mono", (false, true) => "serif", _ => "sans" };
        Ok(Self { face, class_matched, class, missing: Vec::new(), id: crate::verify::digest(&identity) })
    }
    pub fn program(&self) -> &[u8] {
        &self.face.bytes
    }
    pub fn name(&self) -> &str {
        &self.face.name
    }
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn label(&self) -> &str {
        &self.face.label
    }
    pub fn offer(&self) -> serde_json::Value {
        serde_json::json!({"id":self.id,"needs_accept":true,"scope":"whole_paragraph","missing":self.missing,"fonts":[{"file":self.face.file,"name":self.face.label,"face":{"file":self.face.file,"name":self.face.label},"basefont":self.face.name,"program_sha256":crate::verify::digest(&self.face.bytes),"recipe":if self.face.file=="Inter-Regular.ttf"{"inter-complete-program-1"}else{"local-complete-program-1"}}],"class":self.class,"class_matched":self.class_matched,"notes":[format!("This preview draws the whole paragraph in {}; its font family and metrics may change. Original PDF fonts are preserved.",self.face.label)]})
    }
    pub fn install(&self, document: &mut Document, page: &Page) -> Result<String, ErrorBody> {
        // A page with no fonts (a blank page receiving inserted text) starts its font set here.
        // Only an absent entry starts empty: one that exists but cannot be read is refused, never replaced.
        let unreadable = || refused("source_font_unavailable", "The page resources are unavailable.");
        let mut resources = match page.dict.get(b"Resources") {
            None => Default::default(),
            Some(v) => document.dict(v).ok_or_else(unreadable)?,
        };
        let mut fonts = match resources.get(b"Font") {
            None => Default::default(),
            Some(v) => document.dict(v).ok_or_else(unreadable)?,
        };
        let resource =
            pdfcraft_fonts::embedding::embed(document, &mut fonts, &self.face.bytes, &self.face.name)
                .map_err(|error| {
                    refused(
                        "fallback_unavailable",
                        "The approved fallback face could not be embedded safely.",
                    )
                    .detail("font_error", serde_json::json!(error))
                })?;
        resources.set(b"Font".to_vec(), Object::Dict(fonts));
        document
            .update_dict(page.obj, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources))
            })
            .map_err(|_| {
                refused(
                    "fallback_unavailable",
                    "The fallback resources could not be staged.",
                )
            })?;
        Ok(resource)
    }
    /// Only one exact new approved font entry may differ; every original entry stays exact.
    pub fn resources_preserved(
        &self,
        before: &Document,
        a: &Page,
        after: &Document,
        b: &Page,
    ) -> bool {
        let Some(mut left) = resource_snapshot(before, a) else {
            return false;
        };
        let Some(mut right) = resource_snapshot(after, b) else {
            return false;
        };
        // A page without fonts gets its Font entry from the install.
        let old = match left.remove(b"Font") {
            Some(Object::Dict(old)) => old,
            None => Dict::new(),
            Some(_) => return false,
        };
        let Some(Object::Dict(new)) = right.remove(b"Font") else {
            return false;
        };
        if left != right || old.iter().any(|(name, value)| new.get(name) != Some(value)) {
            return false;
        }
        let extra = new
            .iter()
            .filter(|(name, _)| old.get(name).is_none())
            .collect::<Vec<_>>();
        extra.len() <= 1
            && extra.iter().all(|(_, value)| {
                after
                    .dict(value)
                    .and_then(|font| pdfcraft_fonts::pdf::embedded_sfnt(after, &font))
                    .is_some_and(|bytes| bytes.as_slice() == self.face.bytes.as_ref())
            })
    }
    pub fn matches_font(&self, document: &Document, page: &Page, resource: &str) -> bool {
        font_dict(document, page, resource)
            .ok()
            .and_then(|font| pdfcraft_fonts::pdf::embedded_sfnt(document, &font))
            .is_some_and(|bytes| bytes.as_slice() == self.face.bytes.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    fn document() -> Document {
        Document::open(Arc::new(
            include_bytes!("../../dfv-pdf/tests/fixtures/own_font_paragraph.pdf")
                .to_vec(),
        ))
        .unwrap()
    }
    fn source(doc: &mut Document, base: &str) -> Page {
        let p = pdfcraft_model::pages(doc).remove(0);
        let mut resources = p.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        let mut all = fonts(doc, &p).unwrap();
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("Type1"));
        face.set(b"BaseFont".to_vec(), Object::name(base));
        face.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        all.set(b"TestFace".to_vec(), Object::Dict(face));
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(p.obj, |d| {
            d.set(b"Resources".to_vec(), Object::Dict(resources))
        })
        .unwrap();
        pdfcraft_model::pages(doc).remove(0)
    }
    #[test]
    fn a_base_encoding_keeps_the_glyphs_that_differences_does_not_name() {
        let mut doc = document();
        let p = pdfcraft_model::pages(&doc).remove(0);
        let mut resources = p.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        let mut all = fonts(&doc, &p).unwrap();
        for (name, based) in [("Based", true), ("Plain", false)] {
            let mut encoding = Dict::new();
            if based {
                encoding.set(b"BaseEncoding".to_vec(), Object::name("WinAnsiEncoding"));
            }
            encoding.set(b"Differences".to_vec(), Object::Array(vec![Object::Int(11), Object::name("fi")]));
            let mut descriptor = Dict::new();
            descriptor.set(
                b"CharSet".to_vec(),
                Object::String(pdfcraft_cos::PdfString { bytes: b"/a/b/fi".to_vec(), hex: false }),
            );
            let mut face = Dict::new();
            face.set(b"Type".to_vec(), Object::name("Font"));
            face.set(b"Subtype".to_vec(), Object::name("Type1"));
            face.set(b"BaseFont".to_vec(), Object::name("AAAAAA+Test"));
            face.set(b"Encoding".to_vec(), Object::Dict(encoding));
            face.set(b"FirstChar".to_vec(), Object::Int(0));
            face.set(b"LastChar".to_vec(), Object::Int(255));
            face.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
            face.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
            all.set(name.as_bytes().to_vec(), Object::Dict(face));
        }
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        let p = pdfcraft_model::pages(&doc).remove(0);
        // Ghostscript: /Differences names a few codes, the rest keep the base encoding's glyphs.
        prove(&doc, &p, "Based", "ab").unwrap();
        assert_eq!(prove(&doc, &p, "Based", "abc").unwrap_err().details["missing"], serde_json::json!(["c"]));
        // pdfTeX: /Differences without a base lists every code the document drew.
        assert_eq!(prove(&doc, &p, "Plain", "ab").unwrap_err().reason, "missing_glyph");
    }

    #[test]
    fn a_digit_the_programs_own_encoding_leaves_out_is_missing() {
        let mut doc = document();
        let p = pdfcraft_model::pages(&doc).remove(0);
        let mut resources = p.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        let mut all = fonts(&doc, &p).unwrap();
        let program = b"%!PS-AdobeFont-1.0\n/Encoding 256 array\n0 1 255 {1 index exch /.notdef put} for\ndup 97 /a put\ndup 55 /seven put\nreadonly def\ncurrentfile eexec".to_vec();
        let map = b"1 begincodespacerange <00> <FF> endcodespacerange 1 beginbfrange <20> <7A> <0020> endbfrange".to_vec();
        let program = doc.add(Object::Stream(pdfcraft_cos::Stream::flate(Dict::new(), &program)));
        let map = doc.add(Object::Stream(pdfcraft_cos::Stream::flate(Dict::new(), &map)));
        let mut descriptor = Dict::new();
        descriptor.set(b"CharSet".to_vec(), Object::String(pdfcraft_cos::PdfString { bytes: b"/a/seven".to_vec(), hex: false }));
        descriptor.set(b"FontFile".to_vec(), Object::Ref(program));
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("Type1"));
        face.set(b"BaseFont".to_vec(), Object::name("AAAAAA+Test"));
        face.set(b"FirstChar".to_vec(), Object::Int(0));
        face.set(b"LastChar".to_vec(), Object::Int(255));
        face.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(500); 256]));
        face.set(b"ToUnicode".to_vec(), Object::Ref(map));
        face.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        all.set(b"Own".to_vec(), Object::Dict(face.clone()));
        let mut bare = face.clone();
        bare.remove(b"ToUnicode");
        all.set(b"Bare".to_vec(), Object::Dict(bare));
        face.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
        all.set(b"Named".to_vec(), Object::Dict(face));
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        let p = pdfcraft_model::pages(&doc).remove(0);
        prove(&doc, &p, "Own", "a7").unwrap();
        assert_eq!(prove(&doc, &p, "Own", "a79").unwrap_err().details["missing"], serde_json::json!(["9"]));
        assert!(!draws_space(&doc, &p, "Own").unwrap());
        // With no text map either, a letter the program names nowhere is missing, not of unknown meaning.
        assert_eq!(prove(&doc, &p, "Bare", "a79").unwrap_err().details["missing"], serde_json::json!(["9"]));
        // A named encoding, not the program's own, says what the codes draw.
        prove(&doc, &p, "Named", "a7").unwrap();
        assert_eq!(prove(&doc, &p, "Named", "a79").unwrap_err().details["missing"], serde_json::json!(["9"]));
    }

    #[test]
    fn fallback_is_offered_only_for_missing_supported_glyphs() {
        let mut doc = document();
        let p = source(&mut doc, "Helvetica");
        assert!(
            Plan::for_text(&doc, &p, "TestFace", "Original ASCII", 10.)
                .unwrap()
                .is_none()
        );
        let plan = Plan::for_text(&doc, &p, "TestFace", "İstanbul ıİ Şş Ğğ çÇ öÖ üÜ €", 10.)
            .unwrap()
            .unwrap();
        assert_eq!(plan.face.file, "Inter-Regular.ttf");
        assert_eq!(plan.offer()["scope"], "whole_paragraph");
        assert_eq!(plan.offer()["needs_accept"], true);
        assert_eq!(plan.offer()["fonts"][0]["face"]["file"], plan.face.file);
        assert_eq!(plan.offer()["fonts"][0]["face"]["name"], plan.face.label);
        assert!(plan.offer()["id"].as_str().unwrap().len() == 64);
        assert_eq!(
            Plan::for_text(&doc, &p, "TestFace", "😀", 10.)
                .unwrap_err()
                .reason,
            "fallback_unavailable"
        );
        assert!(
            Plan::for_text(&doc, &p, "TestFace", "λ", 10.)
                .unwrap()
                .is_some()
        );
        assert_eq!(
            Plan::for_text(&doc, &p, "TestFace", "漢字", 10.)
                .unwrap_err()
                .reason,
            "fallback_unavailable"
        );
        assert_eq!(
            Plan::for_text(&doc, &p, "TestFace", "مرحبا", 10.)
                .unwrap_err()
                .reason,
            "text_shaping_unsupported"
        );
    }
    /// Font `TestFace` of the first page replaced by `face`.
    fn with_face(doc: &mut Document, face: Dict) -> Page {
        let p = source(doc, "Helvetica");
        let mut all = fonts(doc, &p).unwrap();
        all.set(b"TestFace".to_vec(), Object::Dict(face));
        let mut resources = p.dict.get(b"Resources").and_then(|v| doc.dict(v)).unwrap();
        resources.set(b"Font".to_vec(), Object::Dict(all));
        doc.update_dict(p.obj, |d| d.set(b"Resources".to_vec(), Object::Dict(resources))).unwrap();
        pdfcraft_model::pages(doc).remove(0)
    }
    #[test]
    fn type3_without_a_text_map_and_vertical_fonts_refuse_by_name() {
        for (subtype, encoding, reason) in [
            ("Type3", "WinAnsiEncoding", "source_font_type3"),
            ("Type1", "Identity-V", "source_font_vertical"),
        ] {
            let mut doc = document();
            let p = source(&mut doc, "Helvetica");
            let mut face = fonts(&doc, &p).unwrap().get(b"TestFace").and_then(|v| doc.dict(v)).unwrap();
            face.set(b"Subtype".to_vec(), Object::name(subtype));
            face.set(b"Encoding".to_vec(), Object::name(encoding));
            let p = with_face(&mut doc, face);
            assert_eq!(prove(&doc, &p, "TestFace", "abc").unwrap_err().reason, reason);
        }
    }
    #[test]
    fn shaping_needs_are_named_and_plain_ligature_letters_pass() {
        for plain in ["office fi ffl fl", "Ελληνικά", "Привет", "漢字 かな", "İstanbul", "ﬁ"] {
            assert!(shaping_refusal(plain).is_none(), "{plain}");
        }
        for (text, reason) in [
            ("שלום", "text_shaping_unsupported"),
            ("مرحبا بكم", "text_shaping_unsupported"),
            ("שלום world", "text_shaping_bidi_mixed"),
            ("مرحبا 2026", "text_shaping_bidi_mixed"),
            ("abc\u{200f}", "text_shaping_bidi_mixed"),
            ("שלום नमस्ते", "text_shaping_bidi_mixed"),
            ("नमस्ते", "text_shaping_script_unsupported"),
            ("สวัสดี", "text_shaping_script_unsupported"),
            ("a\u{200d}b", "text_shaping_script_unsupported"),
        ] {
            assert_eq!(shaping_refusal(text).unwrap().reason, reason, "{text}");
        }
        assert_eq!(Plan::for_new_text("שלום", "sans").unwrap_err().reason, "text_shaping_unsupported");
    }
    #[test]
    fn code_maps_that_the_pdf_does_not_hold_are_refused_by_name() {
        let cmap = |doc: &mut Document, body: &str, dict: Dict| {
            let data = format!("/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n{body}\nendcmap end end");
            Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(dict, data.into_bytes()))))
        };
        let reason = |encoding: &dyn Fn(&mut Document) -> Object| {
            let mut doc = document();
            let p = source(&mut doc, "Helvetica");
            let mut face = fonts(&doc, &p).unwrap().get(b"TestFace").and_then(|v| doc.dict(v)).unwrap();
            face.set(b"Subtype".to_vec(), Object::name("Type0"));
            face.set(b"Encoding".to_vec(), encoding(&mut doc));
            let p = with_face(&mut doc, face);
            prove(&doc, &p, "TestFace", "abc").unwrap_err().reason
        };
        assert_eq!(reason(&|_| Object::name("UniJIS-UCS2-H")), "source_cmap_predefined");
        assert_eq!(reason(&|_| Object::name("90ms-RKSJ-H")), "source_cmap_predefined");
        // Identity-H is the one name that needs no file; without a text map the characters are simply not there.
        assert_eq!(reason(&|_| Object::name("Identity-H")), "missing_glyph");
        assert_eq!(reason(&|d| cmap(d, "1 begincodespacerange <0000> <FFFF> endcodespacerange\n/Other usecmap", Dict::new())), "source_cmap_usecmap");
        assert_eq!(reason(&|d| cmap(d, "2 begincodespacerange <00> <80> <8140> <9FFC> endcodespacerange", Dict::new())), "source_cmap_mixed_codespace");
        let mut vertical = Dict::new();
        vertical.set(b"WMode".to_vec(), Object::Int(1));
        assert_eq!(reason(&|d| cmap(d, "1 begincodespacerange <0000> <FFFF> endcodespacerange", vertical.clone())), "source_font_vertical");
        assert_eq!(reason(&|d| cmap(d, "1 begincodespacerange <0000> <FFFF> endcodespacerange\n1 begincidrange <0000> <00ff> 0 endcidrange", Dict::new())), "missing_glyph");
        assert_eq!(reason(&|_| Object::Int(0)), "source_encoding_ambiguous");
    }
    #[test]
    fn composite_fonts_with_codes_the_pdf_itself_maps_are_encoded_exactly() {
        let unicode = b"1 begincodespacerange <0000> <FFFF> endcodespacerange\n2 beginbfchar\n<0003> <0061>\n<0004> <0062>\nendbfchar".to_vec();
        let embedded = b"1 begincodespacerange <0000> <FFFF> endcodespacerange\n1 begincidrange <0000> <FFFF> 0 endcidrange".to_vec();
        for cmap in [None, Some(embedded)] {
            let mut doc = document();
            let p = source(&mut doc, "Helvetica");
            let mut face = fonts(&doc, &p).unwrap().get(b"TestFace").and_then(|v| doc.dict(v)).unwrap();
            let mut descendant = Dict::new();
            descendant.set(b"Subtype".to_vec(), Object::name("CIDFontType2"));
            descendant.set(b"DW".to_vec(), Object::Int(500));
            face.set(b"Subtype".to_vec(), Object::name("Type0"));
            face.set(b"DescendantFonts".to_vec(), Object::Array(vec![Object::Dict(descendant)]));
            face.set(b"ToUnicode".to_vec(), Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), unicode.clone())))));
            face.set(
                b"Encoding".to_vec(),
                match cmap {
                    Some(data) => Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), data)))),
                    None => Object::name("Identity-H"),
                },
            );
            let p = with_face(&mut doc, face);
            assert_eq!(prove(&doc, &p, "TestFace", "abba").unwrap().encode("abba").unwrap(), [0, 3, 0, 4, 0, 4, 0, 3]);
            // A character the PDF gives no code for is never invented.
            assert_eq!(prove(&doc, &p, "TestFace", "abc").unwrap_err().reason, "missing_glyph");
        }
    }
    #[test]
    fn mixed_cid_codes_keep_their_literal_width_after_reopen() {
        use skrifa::{FontRef, MetadataProvider};
        let mut doc = document();
        let data = inter().bytes;
        let charmap = FontRef::new(&data).unwrap().charmap();
        let gid = |ch| charmap.map(ch).unwrap().to_u32();
        let spaces = "2 begincodespacerange <20> <7f> <8100> <81ff> endcodespacerange";
        let encoding = format!("{spaces} 3 begincidchar <41> {} <8142> {} <8143> {} endcidchar", gid('a'), gid('b'), gid('c'));
        // Extraction alone says 'z'. The actual glyph for the last CID is 'c'.
        let unicode = format!("{spaces} 3 beginbfchar <41> <0061> <8142> <0062> <8143> <007a> endbfchar");
        let mut stream = |bytes| Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), bytes))));
        let mut descriptor = Dict::new();
        descriptor.set(b"FontFile2".to_vec(), stream(data.to_vec()));
        let mut descendant = Dict::new();
        descendant.set(b"Subtype".to_vec(), Object::name("CIDFontType2"));
        descendant.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("Type0"));
        face.set(b"Encoding".to_vec(), stream(encoding.into_bytes()));
        face.set(b"ToUnicode".to_vec(), stream(unicode.into_bytes()));
        face.set(b"DescendantFonts".to_vec(), Object::Array(vec![Object::Dict(descendant)]));
        let page = with_face(&mut doc, face);
        let encode = |doc: &Document, page: &Page, text: &str| prove(doc, page, "TestFace", text).unwrap().encode(text).unwrap();
        assert_eq!(encode(&doc, &page, "aba"), [0x41, 0x81, 0x42, 0x41]);
        let metrics = prove(&doc, &page, "TestFace", "ab").unwrap();
        let show = pdfcraft_content::Op::new("Tj", vec![crate::partial::string(vec![0x81, 0x43, 0x41, 0x81, 0x42])]);
        let parts = crate::partial::Parts::read(&metrics, 10., (0., 0., 1.), &show, false).unwrap();
        let [before, _, after] = parts.split_replace(1, 2);
        // Keep the literal code for the unverified neighbouring 'z' and the following two-byte 'b'.
        assert_eq!(before, [crate::partial::string(vec![0x81, 0x43])]);
        assert_eq!(after, [crate::partial::string(vec![0x81, 0x42])]);
        let reopened = Document::open(Arc::new(pdfcraft_cos::write_full(&doc, &Default::default()).unwrap())).unwrap();
        let page = pdfcraft_model::pages(&reopened).remove(0);
        assert_eq!(encode(&reopened, &page, "ba"), [0x81, 0x42, 0x41]);
        assert_eq!(prove(&reopened, &page, "TestFace", "z").unwrap_err().reason, "missing_glyph");
    }
    /// /TestFace as a CIDFontType2 over Inter whose Encoding is `encoding`; `unicode` maps codes 41-43 to a-c.
    fn cid_face(doc: &mut Document, encoding: Object, program: bool) -> Page {
        let unicode = b"1 begincodespacerange <0000> <FFFF> endcodespacerange\n3 beginbfchar\n<0041> <0061>\n<0042> <0062>\n<0043> <0063>\nendbfchar".to_vec();
        let mut stream = |bytes| Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), bytes))));
        let mut descendant = Dict::new();
        descendant.set(b"Subtype".to_vec(), Object::name("CIDFontType2"));
        if program {
            let mut descriptor = Dict::new();
            descriptor.set(b"FontFile2".to_vec(), stream(inter().bytes.to_vec()));
            descendant.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
        }
        let mut face = Dict::new();
        face.set(b"Type".to_vec(), Object::name("Font"));
        face.set(b"Subtype".to_vec(), Object::name("Type0"));
        face.set(b"Encoding".to_vec(), encoding);
        face.set(b"ToUnicode".to_vec(), stream(unicode));
        face.set(b"DescendantFonts".to_vec(), Object::Array(vec![Object::Dict(descendant)]));
        with_face(doc, face)
    }
    fn cmap_stream(doc: &mut Document, body: String, base: Option<Object>) -> pdfcraft_cos::ObjRef {
        let mut dict = Dict::new();
        if let Some(base) = base {
            dict.set(b"UseCMap".to_vec(), base);
        }
        doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(dict, body.into_bytes())))
    }
    #[test]
    fn an_embedded_base_cmap_is_followed_and_its_overrides_win() {
        use skrifa::{FontRef, MetadataProvider};
        let mut doc = document();
        let charmap = FontRef::new(include_bytes!("../../../assets/fonts/Inter-Regular.ttf")).unwrap().charmap();
        let gid = |ch| charmap.map(ch).unwrap().to_u32();
        let base = format!("1 begincodespacerange <0000> <FFFF> endcodespacerange 3 begincidchar <0041> {} <0042> {} <0043> {} endcidchar", gid('a'), gid('x'), gid('c'));
        let base = cmap_stream(&mut doc, base, None);
        let child = cmap_stream(&mut doc, format!("/Base usecmap 1 begincidchar <0042> {} endcidchar", gid('b')), Some(Object::Ref(base)));
        let page = cid_face(&mut doc, Object::Ref(child), true);
        assert_eq!(prove(&doc, &page, "TestFace", "abc").unwrap().encode("abc").unwrap(), [0, 0x41, 0, 0x42, 0, 0x43]);
        let reopened = Document::open(Arc::new(pdfcraft_cos::write_full(&doc, &Default::default()).unwrap())).unwrap();
        let page = pdfcraft_model::pages(&reopened).remove(0);
        assert_eq!(prove(&reopened, &page, "TestFace", "cab").unwrap().encode("cab").unwrap(), [0, 0x43, 0, 0x41, 0, 0x42]);
    }
    #[test]
    fn cmap_cycles_and_unprovable_codes_are_refused() {
        let mut doc = document();
        let a = cmap_stream(&mut doc, String::new(), None);
        let b = cmap_stream(&mut doc, String::new(), Some(Object::Ref(a)));
        let mut dict = Dict::new();
        dict.set(b"UseCMap".to_vec(), Object::Ref(b));
        doc.set(a, Object::Stream(pdfcraft_cos::Stream::from_raw(dict, Vec::new())));
        let page = cid_face(&mut doc, Object::Ref(a), true);
        assert_eq!(prove(&doc, &page, "TestFace", "a").unwrap_err().reason, "source_cmap_usecmap");
        // Codes that are not their CIDs, and no glyph program to check them against: /ToUnicode is trusted.
        let map = cmap_stream(&mut doc, "1 begincidrange <0041> <0043> 7 endcidrange".into(), None);
        let page = cid_face(&mut doc, Object::Ref(map), false);
        assert_eq!(prove(&doc, &page, "TestFace", "a").unwrap().encode("a").unwrap(), [0, 0x41]);
        // With the program, CIDs 7-9 are not the glyphs of a-c: nothing is written.
        let page = cid_face(&mut doc, Object::Ref(map), true);
        assert_eq!(prove(&doc, &page, "TestFace", "a").unwrap_err().reason, "missing_glyph");
    }
    #[test]
    fn an_embedded_simple_font_with_only_a_built_in_encoding_is_read_not_guessed() {
        let cleartext = |encoding: &str| format!("%!PS-AdobeFont-1.0: CMR10\n/FontName /CMR10 def\n/Encoding {encoding}\ncurrentdict end\ncurrentfile eexec\n\u{1}garbage");
        let ot1 = cleartext("256 array\n0 1 255 {1 index exch /.notdef put} for\ndup 34 /quotedblright put\ndup 97 /a put\ndup 98 /b put\ndup 99 /c put\ndup 32 /space put\nreadonly def");
        let run = |program: Option<&str>, encoding: bool, unicode: bool, text: &str| {
            let mut doc = document();
            let p = source(&mut doc, "Helvetica");
            let mut face = fonts(&doc, &p).unwrap().get(b"TestFace").and_then(|v| doc.dict(v)).unwrap();
            let mut descriptor = Dict::new();
            let stream = |doc: &mut Document, bytes: &str| Object::Ref(doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), bytes.as_bytes().to_vec()))));
            match program {
                Some(bytes) => descriptor.set(b"FontFile".to_vec(), stream(&mut doc, bytes)),
                None => descriptor.set(b"FontFile3".to_vec(), Object::Int(1)),
            }
            face.set(b"FontDescriptor".to_vec(), Object::Dict(descriptor));
            face.remove(b"Encoding");
            if encoding {
                face.set(b"Encoding".to_vec(), Object::name("WinAnsiEncoding"));
            }
            if unicode {
                face.set(b"ToUnicode".to_vec(), stream(&mut doc, "1 begincodespacerange <00> <FF> endcodespacerange"));
            }
            let p = with_face(&mut doc, face);
            prove(&doc, &p, "TestFace", text).err()
        };
        // Letters agree with StandardEncoding: a plain-letter edit is accepted.
        assert!(run(Some(&ot1), false, false, "abc a").is_none());
        // The program draws code 0x22 as a closing double quote, Standard reads it as a straight one.
        let error = run(Some(&ot1), false, false, "a\"b").unwrap();
        assert_eq!(error.reason, "source_encoding_builtin");
        assert_eq!(error.details["code"], 34);
        assert_eq!(error.details["program_glyph"], "quotedblright");
        assert_eq!(error.details["assumed"], "\"");
        // `/Encoding StandardEncoding def` is exact.
        assert!(run(Some(&cleartext("StandardEncoding def")), false, false, "a\"b").is_none());
        // A code the program leaves unnamed has no meaning there.
        assert_eq!(run(Some(&ot1), false, false, "abd").unwrap().details["code"], 100);
        // No readable program, or a PDF /Encoding or /ToUnicode that states the meaning: no guess is involved.
        assert_eq!(run(None, false, false, "abc").unwrap().reason, "source_encoding_builtin");
        assert!(run(None, true, false, "abc").is_none());
        assert!(run(None, false, true, "abc").is_none());
    }
    #[test]
    fn a_type3_font_is_edited_with_the_characters_it_draws() {
        let mut doc = document();
        let map = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap\n1 begincodespacerange <00> <FF> endcodespacerange\n3 beginbfchar\n<01> <0074>\n<02> <0065>\n<03> <0020>\nendbfchar\nendcmap end end";
        let unicode = doc.add(Object::Stream(pdfcraft_cos::Stream::from_raw(Dict::new(), map.to_vec())));
        let build = |matrix: Vec<f64>, mapped: bool| {
            let mut face = Dict::new();
            face.set(b"Type".to_vec(), Object::name("Font"));
            face.set(b"Subtype".to_vec(), Object::name("Type3"));
            face.set(b"FontMatrix".to_vec(), Object::Array(matrix.into_iter().map(Object::Real).collect()));
            face.set(b"FirstChar".to_vec(), Object::Int(0));
            face.set(b"LastChar".to_vec(), Object::Int(3));
            face.set(b"Widths".to_vec(), Object::Array(vec![Object::Int(0), Object::Int(600), Object::Int(700), Object::Int(300)]));
            if mapped {
                face.set(b"ToUnicode".to_vec(), Object::Ref(unicode));
            }
            face
        };
        let p = with_face(&mut doc, build(vec![0.001, 0., 0., -0.001, 0., 0.], true));
        let metrics = prove(&doc, &p, "TestFace", "tee te").unwrap();
        assert_eq!(metrics.encode("tee te").unwrap(), [1, 2, 2, 3, 1, 2]);
        // A character the font does not draw is never invented, and nothing falls back to another face.
        let error = prove(&doc, &p, "TestFace", "tex").unwrap_err();
        assert_eq!((error.reason.as_ref(), &error.details["missing"]), ("source_font_type3_glyph", &serde_json::json!(["x"])));
        // A turned or sheared glyph space, or no text map, is refused as such.
        for (matrix, mapped) in [(vec![0., 0.001, 0.001, 0., 0., 0.], true), (vec![0.001, 0., 0.0002, -0.001, 0., 0.], true), (vec![0.001, 0., 0., -0.001, 0., 0.], false)] {
            let p = with_face(&mut doc, build(matrix, mapped));
            assert_eq!(prove(&doc, &p, "TestFace", "te").unwrap_err().reason, "source_font_type3");
        }
    }
    #[test]
    fn fallback_does_not_invent_bold_or_italic_faces() {
        for base in ["Helvetica-Bold", "Times-Italic", "Courier-BoldOblique"] {
            let mut doc = document();
            let p = source(&mut doc, base);
            assert_eq!(
                Plan::for_text(&doc, &p, "TestFace", "İstanbul", 10.)
                    .unwrap_err()
                    .reason,
                "fallback_style_unavailable"
            );
        }
    }
    #[test]
    fn staged_paragraph_fallback_preserves_source_and_outside_region() {
        use crate::transaction::Mutation;
        let before = crate::below_tests::open(&crate::below_tests::pdf(
            "BT /F1 12 Tf 14 TL 20 250 Td (exact native fallback source of) Tj T* (two rows here) Tj ET",
        ));
        let command = serde_json::json!({"page":0,"x":70.,"y":46.,"new_text":"İstanbul Iğdır exact native fallback source of two rows here","allow_growth":true});
        // As on a computer without fonts of its own, where only the bundled one is left.
        let parse = |offer| crate::reflow::ParagraphMutation::parse_inner(&before, command.as_object().unwrap(), None, offer, || &[]);
        assert!(parse(false).is_err());
        let mutation = parse(true).unwrap();
        let mut candidate = before.clone();
        let staged = mutation.apply(&mut candidate, None).unwrap().unwrap();
        let bytes =
            pdfcraft_cos::write_incremental(&candidate, &pdfcraft_cos::SaveOptions::default())
                .unwrap();
        let after = Document::open(Arc::new(bytes.clone())).unwrap();
        mutation.check(&before, &after).unwrap();
        assert_eq!(
            staged.fields["fallback"]["fonts"][0]["name"],
            "Inter Regular"
        );
        if let Ok(out) = std::env::var("FALLBACK_ARTIFACTS") {
            let out = std::path::Path::new(&out);
            std::fs::create_dir_all(out).unwrap();
            std::fs::write(out.join("fallback.pdf"), bytes).unwrap();
            std::fs::write(out.join("original.pdf"), before.bytes().as_slice()).unwrap();
            std::fs::write(
                out.join("offer.json"),
                serde_json::to_vec_pretty(&staged.fields["fallback"]).unwrap(),
            )
            .unwrap();
        }
    }
    #[test]
    fn planned_font_is_exact_new_resource_and_originals_are_immutable() {
        let mut before = document();
        let p = source(&mut before, "Helvetica");
        let plan = Plan::for_text(&before, &p, "TestFace", "İstanbul", 10.)
            .unwrap()
            .unwrap();
        let original = resource_snapshot(&before, &p);
        let mut after = before.clone();
        let name = plan.install(&mut after, &p).unwrap();
        let a = pdfcraft_model::pages(&after).remove(0);
        assert_eq!(resource_snapshot(&before, &p), original);
        assert!(plan.resources_preserved(&before, &p, &after, &a));
        assert!(plan.matches_font(&after, &a, &name));
        prove(&after, &a, &name, "İstanbul").unwrap();
        let repeat = plan.install(&mut after, &a).unwrap();
        assert_eq!(repeat, name);
        assert_eq!(
            fonts(&after, &pdfcraft_model::pages(&after)[0])
                .unwrap()
                .len(),
            fonts(&before, &p).unwrap().len() + 1
        );
        let mut changed = fonts(&after, &a).unwrap();
        changed.remove(b"TestFace");
        let mut resources = a
            .dict
            .get(b"Resources")
            .and_then(|v| after.dict(v))
            .unwrap();
        resources.set(b"Font".to_vec(), Object::Dict(changed));
        after
            .update_dict(a.obj, |d| {
                d.set(b"Resources".to_vec(), Object::Dict(resources))
            })
            .unwrap();
        assert!(!plan.resources_preserved(&before, &p, &after, &pdfcraft_model::pages(&after)[0]));
    }
    #[test]
    fn face_class_follows_the_source_font() {
        let mut doc = document();
        for (base, mono, serif, bold, italic) in [
            ("Times-Roman", false, true, false, false),
            ("Courier-Bold", true, false, true, false),
            ("Helvetica-Oblique", false, false, false, true),
            ("Times-BoldItalic", false, true, true, true),
        ] {
            let p = source(&mut doc, base);
            let font = font_dict(&doc, &p, "TestFace").unwrap();
            let metrics = Metrics::from_dict(&doc, &font);
            let name = metrics.base_font.to_ascii_lowercase();
            assert_eq!(want(&doc, &font, &metrics, &name), Want { mono, serif, bold, italic }, "{base}");
        }
    }
    #[test]
    fn local_faces_are_chosen_by_class_style_licence_and_measured_advance() {
        use crate::subset_extend::fixtures::*;
        let dir = Dir::new("classes");
        dir.put("SerifBold.ttf", &patched(|t| classed(t, 0, [2, 2], true, false, false)));
        dir.put("MonoRegular.ttf", &patched(|t| classed(t, 0, [2, 9], false, false, true)));
        dir.put("SansItalic.ttf", &patched(|t| classed(t, 8, [2, 11], false, true, false)));
        dir.put("RestrictedSerifItalic.ttf", &patched(|t| classed(t, 2, [2, 2], false, true, false)));
        let entries = crate::local_fonts::scan(std::slice::from_ref(&dir.0));
        assert_eq!(entries.len(), 4);
        let w = |mono, serif, bold, italic| Want { mono, serif, bold, italic };
        let pick = |want, text| choose(want, text, None, &entries, &[], false);
        let (face, matched) = pick(w(false, true, true, false), "İstanbul").unwrap();
        assert!(matched);
        assert_eq!((face.file.as_str(), face.label.as_str()), ("SerifBold.ttf", "Inter Bold"));
        assert_eq!(pick(w(true, true, false, false), "İstanbul").unwrap().0.file, "MonoRegular.ttf");
        assert_eq!(pick(w(false, false, false, true), "İstanbul").unwrap().0.file, "SansItalic.ttf");
        // A restricted font is never used, and a style no face offers is refused, not simulated.
        for refused in [w(false, true, false, true), w(false, false, true, false), w(true, false, true, true)] {
            assert_eq!(pick(refused, "İstanbul").unwrap_err().reason, "fallback_style_unavailable");
        }
        // Plain text keeps the bundled face; another class of regular text gets it marked unmatched.
        let (face, matched) = pick(w(false, false, false, false), "İstanbul").unwrap();
        assert_eq!((face.file.as_str(), matched), ("Inter-Regular.ttf", true));
        let (face, matched) = pick(w(false, true, false, false), "İstanbul").unwrap();
        assert_eq!((face.file.as_str(), matched), ("Inter-Regular.ttf", false));
        // A face that cannot draw the text is not offered.
        assert_eq!(pick(w(false, true, true, false), "漢字").unwrap_err().reason, "fallback_style_unavailable");
        assert_eq!(pick(w(false, false, false, false), "漢字").unwrap_err().reason, "fallback_unavailable");
        // Same class, two candidates: the one whose measured advance is nearest the source's wins.
        let dir = Dir::new("metrics");
        dir.put("A.ttf", &patched(|t| {
            classed(t, 0, [2, 2], false, false, false);
            let long = usize::from(crate::subset_extend::u16at(&t[b"hhea"], 34).unwrap());
            let hmtx = t.get_mut(b"hmtx").unwrap();
            for i in 0..long {
                let doubled = crate::subset_extend::u16at(hmtx, 4 * i).unwrap().saturating_mul(2);
                crate::subset_extend::put16(hmtx, 4 * i, doubled);
            }
        }));
        dir.put("B.ttf", &patched(|t| classed(t, 0, [2, 2], false, false, false)));
        let entries = crate::local_fonts::scan(std::slice::from_ref(&dir.0));
        let letters: Vec<char> = "esa".chars().collect();
        let normal = crate::local_fonts::mean_advance(INTER, &letters).unwrap();
        let near = |mean| choose(w(false, true, false, false), "esa", Some(mean), &entries, &[], false).unwrap().0.file;
        assert_eq!(near(normal), "B.ttf");
        assert_eq!(near(normal * 2.), "A.ttf");
    }
}
