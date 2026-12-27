//! Drawing-comment input boundary; the pinned annotation crate owns PDF appearances.
use crate::annotations::{bounds, native_point};
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT, REFUSED};
use pdfcraft_annot::{LineEnding, Shape, StampKind, Style};
use pdfcraft_cos::Document;
use pdfcraft_model::Page;
use serde_json::{Map, Value};

fn bad(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn unsupported(message: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, message).reason("unsupported_drawing")
}
pub fn number(value: Option<&Value>, default: f64, min: f64, max: f64) -> Result<f64, ErrorBody> {
    match value {
        None => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|v| v.is_finite() && *v >= min && *v <= max)
            .ok_or_else(|| bad("A drawing number is outside its allowed range.")),
    }
}
pub fn values<const N: usize>(value: &Value) -> Result<[f64; N], ErrorBody> {
    let values = value
        .as_array()
        .filter(|a| a.len() == N)
        .ok_or_else(|| bad("The drawing coordinate count is wrong."))?;
    let mut out = [0.0; N];
    for (out, v) in out.iter_mut().zip(values) {
        *out = number(Some(v), 0.0, -1e7, 1e7)?;
    }
    Ok(out)
}
pub fn color(value: &Value) -> Result<[f64; 3], ErrorBody> {
    let out = values(value)?;
    if out.iter().any(|v| !(0.0..=1.0).contains(v)) {
        return Err(bad("Drawing colours must be between zero and one."));
    }
    Ok(out)
}
pub fn point(doc: &Document, page: &Page, value: &Value) -> Result<[f64; 2], ErrorBody> {
    let [x, y] = values(value)?;
    let (w, h) = page.display_size(doc);
    if x < 0.0 || y < 0.0 || x > w || y > h {
        return Err(bad("Drawing coordinates must stay inside the page."));
    }
    Ok(native_point(doc, page, x, y))
}
pub fn rect(doc: &Document, page: &Page, value: &Value) -> Result<[f64; 4], ErrorBody> {
    let [x0, y0, x1, y1] = values(value)?;
    if x1 <= x0 || y1 <= y0 {
        return Err(bad("A drawing rectangle needs positive width and height."));
    }
    let a = point(doc, page, &serde_json::json!([x0, y0]))?;
    let b = point(doc, page, &serde_json::json!([x1, y1]))?;
    Ok(bounds(&[a[0], a[1], b[0], b[1]]))
}
pub fn parse(
    doc: &Document,
    page: &Page,
    command: &Map<String, Value>,
) -> Result<(Shape, Style, String), ErrorBody> {
    let contents = command
        .get("contents")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if contents.len() > 64 << 10 {
        return Err(bad("Drawing comment text is too long."));
    }
    let size = number(command.get("font_size"), 12.0, 1.0, 400.0)?;
    let kind = command.get("shape").and_then(Value::as_str).unwrap_or("");
    if (kind == "callout" && page.rotation(doc).rem_euclid(360) != 0)
        || (matches!(kind, "text" | "callout") && (page.user_unit(doc) - 1.0).abs() > 1e-9)
    {
        return Err(unsupported(
            "Callouts require an unrotated page; text boxes and callouts currently require ordinary PDF units.",
        ));
    }
    let shape = match kind {
        "box" => Shape::Rectangle {
            rect: rect(doc, page, command.get("rect").unwrap_or(&Value::Null))?,
        },
        "ellipse" => Shape::Oval {
            rect: rect(doc, page, command.get("rect").unwrap_or(&Value::Null))?,
        },
        name @ ("line" | "arrow") => Shape::Line {
            from: point(doc, page, command.get("from").unwrap_or(&Value::Null))?,
            to: point(doc, page, command.get("to").unwrap_or(&Value::Null))?,
            start: LineEnding::None,
            end: if name == "arrow" {
                LineEnding::OpenArrow
            } else {
                LineEnding::None
            },
        },
        "ink" => {
            let strokes = command
                .get("strokes")
                .and_then(Value::as_array)
                .filter(|v| !v.is_empty() && v.len() <= 128)
                .ok_or_else(|| bad("Draw between one and 128 strokes."))?;
            let mut total = 0;
            let mut out = Vec::new();
            for stroke in strokes {
                let points = stroke
                    .as_array()
                    .filter(|v| v.len() >= 2)
                    .ok_or_else(|| bad("Each drawing stroke needs at least two points."))?;
                total += points.len();
                if total > 10_000 {
                    return Err(bad("The drawing has too many points."));
                }
                out.push(
                    points
                        .iter()
                        .map(|v| point(doc, page, v))
                        .collect::<Result<_, _>>()?,
                );
            }
            Shape::Ink { strokes: out }
        }
        name @ ("text" | "callout") => {
            // The pinned standard-font appearance path cannot faithfully draw arbitrary Unicode.
            if contents.is_empty()
                || !contents
                    .bytes()
                    .all(|b| b.is_ascii_graphic() || matches!(b, b' ' | b'\n' | b'\r' | b'\t'))
            {
                return Err(unsupported(
                    "Text boxes and callouts currently require nonempty ASCII text.",
                ));
            }
            let rect = rect(doc, page, command.get("rect").unwrap_or(&Value::Null))?;
            if name == "callout" {
                Shape::Callout {
                    rect,
                    knee: point(doc, page, command.get("knee").unwrap_or(&Value::Null))?,
                    point: point(doc, page, command.get("point").unwrap_or(&Value::Null))?,
                    font_size: size,
                    ending: LineEnding::OpenArrow,
                }
            } else {
                Shape::TextBox {
                    rect,
                    font_size: size,
                }
            }
        }
        "stamp" => Shape::Stamp {
            rect: rect(doc, page, command.get("rect").unwrap_or(&Value::Null))?,
            stamp: StampKind::from_name(
                command
                    .get("stamp")
                    .and_then(Value::as_str)
                    .unwrap_or("Draft")
                    .as_bytes(),
            )
            .ok_or_else(|| unsupported("This stamp is not supported by the PDF engine."))?,
            by: None,
        },
        _ => {
            return Err(unsupported(
                "Choose box, ellipse, line, arrow, ink, text box, callout or stamp.",
            ));
        }
    };
    let mut style = Style::default_for(&shape);
    if let Some(v) = command.get("color") {
        style.color = color(v)?;
    }
    style.opacity = number(command.get("opacity"), style.opacity, 0.0, 1.0)?;
    style.width = number(command.get("width"), style.width, 0.0, 100.0)? / page.user_unit(doc);
    if let Some(v) = command.get("fill").filter(|v| !v.is_null()) {
        style.fill = Some(color(v)?);
    }
    Ok((shape, style, contents))
}
