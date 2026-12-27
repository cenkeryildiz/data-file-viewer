//! Paragraph format of the row writer (`flow.rs`): alignment, indents, leading, spacing and list markers.
//! The wire shape is the optional `format` object of `text.reflow` / `prepare_edit`; the state a written
//! paragraph keeps (so repeated edits do not drift) lives in the page's `DFVFlowColumns` entry.
use crate::fallback::refused;
use crate::text_edit::Anchor;
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT};
use serde_json::{Map, Value, json};

/// Distance between list levels, in points.
pub(crate) const LEVEL_STEP: f64 = 18.;
const MAX_LEVEL: u32 = 8;
const MAX_OFFSET: f64 = 400.;

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Align {
    Left,
    Centre,
    Right,
    Justify,
}
impl Align {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Centre => "center",
            Self::Right => "right",
            Self::Justify => "justify",
        }
    }
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "left" => Self::Left,
            "center" | "centre" => Self::Centre,
            "right" => Self::Right,
            "justify" | "justified" => Self::Justify,
            _ => return None,
        })
    }
    pub(crate) fn anchor(self) -> Anchor {
        match self {
            Self::Centre => Anchor::Centre,
            Self::Right => Anchor::Right,
            Self::Left | Self::Justify => Anchor::Left,
        }
    }
    fn code(self) -> &'static str {
        match self {
            Self::Left => "l",
            Self::Centre => "c",
            Self::Right => "r",
            Self::Justify => "j",
        }
    }
    fn from_code(code: &str) -> Option<Self> {
        Some(match code {
            "l" => Self::Left,
            "c" => Self::Centre,
            "r" => Self::Right,
            "j" => Self::Justify,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum ListKind {
    None,
    Bullet,
    Number,
}
/// A list change: `marker` overrides the default marker text, `level` sets the marker's indent, `start` the number.
#[derive(Clone, PartialEq, Debug)]
pub(crate) struct ListSpec {
    pub kind: ListKind,
    pub marker: Option<String>,
    pub level: Option<u32>,
    pub start: Option<u32>,
}

/// What a paragraph format edit asks for; every part is optional and a missing part stays as it is.
#[derive(Clone, PartialEq, Debug, Default)]
pub(crate) struct Format {
    pub align: Option<Align>,
    /// Where the text of every row begins, from the paragraph's base edge.
    pub left: Option<f64>,
    /// Where the first row begins relative to the others; negative hangs (for a list, the marker's offset).
    pub first: Option<f64>,
    pub leading: Option<f64>,
    pub before: Option<f64>,
    pub after: Option<f64>,
    pub list: Option<ListSpec>,
}

fn invalid(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message).reason("paragraph_format_invalid")
}
fn number(map: &Map<String, Value>, key: &str, range: std::ops::RangeInclusive<f64>) -> Result<Option<f64>, ErrorBody> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| range.contains(n))
            .map(Some)
            .ok_or_else(|| invalid(&format!("`{key}` must be a number from {} to {}.", range.start(), range.end()))),
    }
}

impl Format {
    /// `None` when the command carries no format (or an empty one).
    pub(crate) fn parse(command: &Map<String, Value>) -> Result<Option<Self>, ErrorBody> {
        let map = match command.get("format") {
            None | Some(Value::Null) => return Ok(None),
            Some(Value::Object(map)) => map,
            Some(_) => return Err(invalid("`format` must be an object.")),
        };
        const KEYS: [&str; 7] = ["align", "left_indent", "first_indent", "leading", "space_before", "space_after", "list"];
        if let Some(key) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
            return Err(invalid(&format!("Unknown paragraph format `{key}`.")));
        }
        let align = match map.get("align") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .and_then(Align::parse)
                    .ok_or_else(|| invalid("`align` is left, center, right or justify."))?,
            ),
        };
        let list = match map.get("list") {
            None | Some(Value::Null) => None,
            Some(Value::Object(list)) => Some(parse_list(list)?),
            Some(_) => return Err(invalid("`list` must be an object.")),
        };
        let format = Self {
            align,
            left: number(map, "left_indent", 0.0..=MAX_OFFSET)?,
            first: number(map, "first_indent", -MAX_OFFSET..=MAX_OFFSET)?,
            leading: number(map, "leading", 1.0..=MAX_OFFSET)?,
            before: number(map, "space_before", 0.0..=MAX_OFFSET)?,
            after: number(map, "space_after", 0.0..=MAX_OFFSET)?,
            list,
        };
        Ok((format != Self::default()).then_some(format))
    }
}
fn parse_list(list: &Map<String, Value>) -> Result<ListSpec, ErrorBody> {
    let kind = match list.get("kind").and_then(Value::as_str) {
        Some("none") => ListKind::None,
        Some("bullet") => ListKind::Bullet,
        Some("number") => ListKind::Number,
        _ => return Err(invalid("`list.kind` is none, bullet or number.")),
    };
    let marker = match list.get("marker") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .filter(|m| (1..=8).contains(&m.chars().count()) && !m.chars().any(|c| c.is_whitespace() || c.is_control()))
                .ok_or_else(|| invalid("`list.marker` is one to eight visible characters."))?
                .to_owned(),
        ),
    };
    let count = |key: &str, max: u32| match list.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().filter(|n| *n <= u64::from(max)).map(|n| Some(n as u32)).ok_or_else(|| invalid(&format!("`list.{key}` must be a whole number up to {max}."))),
    };
    Ok(ListSpec { kind, marker, level: count("level", MAX_LEVEL)?, start: count("start", 99_999)? })
}

/// What a paragraph's rows currently show (or what the last format edit set), in points from the base edge.
/// Spacing before and after is kept only here: the page shows no paragraph's own spacing.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct State {
    pub align: Align,
    /// The left edge the offsets count from: the leftmost of the rows and a list marker, as first read.
    pub base: f64,
    pub left: f64,
    pub first: f64,
    pub before: f64,
    pub after: f64,
}
impl State {
    pub(crate) fn json(&self) -> Value {
        json!({"a": self.align.code(), "b": self.base, "l": self.left, "f": self.first, "s": self.before, "e": self.after})
    }
    pub(crate) fn parse(v: &Value) -> Option<Self> {
        let n = |k: &str| v[k].as_f64().filter(|x| x.is_finite());
        Some(Self {
            align: Align::from_code(v["a"].as_str()?)?,
            base: n("b")?,
            left: n("l")?,
            first: n("f")?,
            before: n("s")?.max(0.),
            after: n("e")?.max(0.),
        })
    }
    /// Where the text of row `j` begins.
    pub(crate) fn text_left(&self, j: usize, marked: bool) -> f64 {
        self.base + self.left + if j == 0 && !marked { self.first } else { 0. }
    }
    /// Where a list marker stands.
    pub(crate) fn marker_left(&self) -> f64 {
        self.base + self.left + self.first
    }
    /// The state after `format`, with the list handled by the caller (it needs the marker's width).
    pub(crate) fn with(&self, f: &Format) -> Self {
        Self {
            align: f.align.unwrap_or(self.align),
            left: f.left.unwrap_or(self.left),
            first: f.first.unwrap_or(self.first),
            before: f.before.unwrap_or(self.before),
            after: f.after.unwrap_or(self.after),
            ..*self
        }
    }
}

/// The kind of a marker's text, as the line editor reads it.
pub(crate) fn marker_kind(text: &str) -> ListKind {
    match crate::text_edit::marker_prefix(&format!("{text} body")) {
        Some((_, _, "number")) => ListKind::Number,
        _ => ListKind::Bullet,
    }
}
/// The marker for item `n`: the old marker's punctuation around the new number ("(3)", "3)"), else "n.".
pub(crate) fn number_marker(old: Option<&str>, n: u32) -> String {
    let Some(old) = old else { return format!("{n}.") };
    let start = old.find(|c: char| c.is_ascii_digit());
    let Some(start) = start else { return format!("{n}.") };
    let end = old[start..].find(|c: char| !c.is_ascii_digit()).map_or(old.len(), |e| start + e);
    format!("{}{n}{}", &old[..start], &old[end..])
}
/// The number a numbered marker shows.
pub(crate) fn marker_number(text: &str) -> Option<u32> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let digits = text[start..].chars().take_while(char::is_ascii_digit).collect::<String>();
    digits.parse().ok()
}
/// The marker text a list change asks for, given the marker now on the page.
pub(crate) fn marker_text(now: Option<&str>, spec: &ListSpec) -> Option<String> {
    match spec.kind {
        ListKind::None => None,
        ListKind::Bullet => Some(spec.marker.clone().unwrap_or_else(|| {
            now.filter(|m| marker_kind(m) == ListKind::Bullet).unwrap_or("\u{2022}").to_owned()
        })),
        ListKind::Number => Some(match (&spec.marker, spec.start) {
            (Some(m), None) => m.clone(),
            (m, start) => {
                let old = m.as_deref().or(now.filter(|m| marker_kind(m) == ListKind::Number));
                number_marker(old, start.or_else(|| old.and_then(marker_number)).unwrap_or(1))
            }
        }),
    }
}

/// Spacing after a paragraph can only grow: nothing below it is pulled up.
pub(crate) fn after_shrinks() -> ErrorBody {
    refused(
        "paragraph_spacing_unsupported",
        "Space after a paragraph can be added but not taken back, since the text below would have to move up; nothing was changed.",
    )
}
pub(crate) fn no_room() -> ErrorBody {
    refused(
        "paragraph_indent_unsupported",
        "That indent leaves too little room in the column for the text; nothing was changed.",
    )
}
pub(crate) fn list_alignment() -> ErrorBody {
    refused(
        "list_alignment_unsupported",
        "A list entry is aligned left or justified; nothing was changed.",
    )
}
pub(crate) fn marker_overlap() -> ErrorBody {
    refused(
        "paragraph_indent_unsupported",
        "The list marker would run into the text; widen the hanging indent. Nothing was changed.",
    )
}
pub(crate) fn marker_object() -> ErrorBody {
    refused(
        "list_marker_unsupported",
        "The bullet here is a picture or shape, which does not move with the text; nothing was changed.",
    )
}
pub(crate) fn marker_turned() -> ErrorBody {
    refused(
        "list_marker_turned",
        "The bullet or number here is turned text, which stays where it is; its text can be edited, but the item cannot be moved or renumbered. Nothing was changed.",
    )
}
pub(crate) fn marker_symbol_font(now: &str, wanted: &str) -> ErrorBody {
    refused(
        "list_marker_symbol_font",
        "This list marker is drawn in a symbol font, and renumbering it would replace it with typed text in the paragraph's font; nothing was changed.",
    )
    .detail("marker", json!(now))
    .detail("wanted", json!(wanted))
}
pub(crate) fn marker_missing(text: &str) -> ErrorBody {
    refused(
        "list_marker_missing",
        "The paragraph's font has no glyph for that list marker; give another marker. Nothing was changed.",
    )
    .detail("marker", json!(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(format: Value) -> Map<String, Value> {
        json!({"format": format}).as_object().unwrap().clone()
    }

    #[test]
    fn a_format_names_what_changes_and_nothing_else() {
        assert!(Format::parse(&command(json!({}))).unwrap().is_none());
        assert!(Format::parse(&Map::new()).unwrap().is_none());
        let f = Format::parse(&command(json!({"align": "centre", "left_indent": 12, "first_indent": -9, "space_after": 6})))
            .unwrap()
            .unwrap();
        assert_eq!((f.align, f.left, f.first, f.after, f.leading), (Some(Align::Centre), Some(12.), Some(-9.), Some(6.), None));
        let l = Format::parse(&command(json!({"list": {"kind": "number", "level": 2, "start": 4}}))).unwrap().unwrap().list.unwrap();
        assert_eq!((l.kind, l.level, l.start), (ListKind::Number, Some(2), Some(4)));
    }

    #[test]
    fn bad_formats_are_refused_by_name() {
        for bad in [
            json!({"align": "diagonal"}),
            json!({"left_indent": -1}),
            json!({"leading": 0}),
            json!({"space_before": "6"}),
            json!({"colour": "red"}),
            json!({"list": {"kind": "roman"}}),
            json!({"list": {"kind": "bullet", "marker": "a b"}}),
            json!({"list": {"kind": "bullet", "level": 99}}),
        ] {
            let error = Format::parse(&command(bad.clone())).unwrap_err();
            assert_eq!(error.reason, "paragraph_format_invalid", "{bad}");
        }
        assert!(Format::parse(&json!({"format": 3}).as_object().unwrap().clone()).is_err());
    }

    #[test]
    fn the_state_survives_the_page_entry() {
        let state = State { align: Align::Justify, base: 72.5, left: 18., first: -18., before: 3., after: 6. };
        assert_eq!(State::parse(&state.json()), Some(state));
        assert!(State::parse(&json!({"a": "x", "b": 0, "l": 0, "f": 0, "s": 0, "e": 0})).is_none());
        // Repeating the same format changes nothing: the offsets are absolute from the base.
        let f = Format { left: Some(18.), first: Some(-18.), ..Default::default() };
        assert_eq!(state.with(&f), state);
        assert_eq!(state.with(&f).with(&f), state);
    }

    #[test]
    fn rows_begin_where_the_state_puts_them() {
        let s = State { align: Align::Left, base: 100., left: 20., first: 10., before: 0., after: 0. };
        assert_eq!(s.text_left(0, false), 130.);
        assert_eq!(s.text_left(1, false), 120.);
        // With a marker every row's text begins at the left indent and the marker hangs at `first`.
        let hung = State { first: -15., ..s };
        assert_eq!((hung.text_left(0, true), hung.text_left(1, true), hung.marker_left()), (120., 120., 105.));
    }

    #[test]
    fn numbers_keep_their_punctuation() {
        assert_eq!(number_marker(Some("(3)"), 7), "(7)");
        assert_eq!(number_marker(Some("12."), 3), "3.");
        assert_eq!(number_marker(Some("a)"), 2), "2.");
        assert_eq!(number_marker(None, 1), "1.");
        assert_eq!(marker_number("(12)"), Some(12));
        assert_eq!(marker_number("\u{2022}"), None);
    }

    #[test]
    fn a_list_change_picks_the_marker_text() {
        let spec = |kind, marker: Option<&str>, start| ListSpec { kind, marker: marker.map(str::to_owned), level: None, start };
        assert_eq!(marker_text(Some("\u{2022}"), &spec(ListKind::None, None, None)), None);
        assert_eq!(marker_text(None, &spec(ListKind::Bullet, None, None)).as_deref(), Some("\u{2022}"));
        assert_eq!(marker_text(Some("\u{2013}"), &spec(ListKind::Bullet, None, None)).as_deref(), Some("\u{2013}"));
        assert_eq!(marker_text(Some("\u{2013}"), &spec(ListKind::Bullet, Some("*"), None)).as_deref(), Some("*"));
        assert_eq!(marker_text(Some("1."), &spec(ListKind::Number, None, None)).as_deref(), Some("1."));
        assert_eq!(marker_text(Some("1."), &spec(ListKind::Number, None, Some(5))).as_deref(), Some("5."));
        assert_eq!(marker_text(Some("(2)"), &spec(ListKind::Number, None, Some(5))).as_deref(), Some("(5)"));
        // A bullet turning into a numbered entry starts at 1 unless told otherwise.
        assert_eq!(marker_text(Some("\u{2022}"), &spec(ListKind::Number, None, None)).as_deref(), Some("1."));
    }
}
