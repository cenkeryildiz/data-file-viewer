//! Literal source metadata omitted/truncated by the pinned Type1 parser. This
//! reads only the clear header, skips comments/strings/procedures, and never
//! evaluates PostScript. Computed or conflicting values explicitly refuse.
use super::{SourceMetadata, unsupported};
use dfv_pdf_protocol::errors::ErrorBody;

fn token<'a>(data: &'a [u8], at: &mut usize) -> Result<Option<&'a [u8]>, ErrorBody> {
    loop {
        while *at < data.len() && data[*at].is_ascii_whitespace() {
            *at += 1;
        }
        if *at >= data.len() {
            return Ok(None);
        }
        if data[*at] == b'%' {
            while *at < data.len() && !matches!(data[*at], b'\n' | b'\r') {
                *at += 1;
            }
            continue;
        }
        if data[*at] == b'(' {
            *at += 1;
            let mut depth = 1usize;
            while *at < data.len() && depth > 0 {
                match data[*at] {
                    b'\\' => {
                        *at = (*at + 2).min(data.len());
                        continue;
                    }
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                *at += 1;
            }
            if depth != 0 {
                return Err(unsupported());
            }
            return Ok(Some(b"(string)"));
        }
        if data[*at] == b'<' && data.get(*at + 1) != Some(&b'<') {
            *at += 1;
            while *at < data.len() && data[*at] != b'>' {
                *at += 1;
            }
            if *at >= data.len() {
                return Err(unsupported());
            }
            *at += 1;
            return Ok(Some(b"<hex>"));
        }
        let start = *at;
        *at += 1;
        if matches!(data[start], b'{' | b'}' | b'[' | b']' | b'<' | b'>') {
            return Ok(Some(&data[start..*at]));
        }
        while *at < data.len()
            && !data[*at].is_ascii_whitespace()
            && !matches!(
                data[*at],
                b'/' | b'(' | b')' | b'<' | b'>' | b'{' | b'}' | b'[' | b']' | b'%'
            )
        {
            *at += 1;
        }
        return Ok(Some(&data[start..*at]));
    }
}
pub(super) fn apply(data: &[u8], metadata: &mut SourceMetadata) -> Result<(), ErrorBody> {
    let header = if data.get(..2) == Some(&[0x80, 1]) {
        let size = u32::from_le_bytes(
            data.get(2..6)
                .ok_or_else(unsupported)?
                .try_into()
                .map_err(|_| unsupported())?,
        ) as usize;
        data.get(6..6usize.checked_add(size).ok_or_else(unsupported)?)
            .ok_or_else(unsupported)?
    } else {
        data
    };
    let mut at = 0;
    let mut braces = 0usize;
    let mut seen = std::collections::HashMap::new();
    while let Some(key) = token(header, &mut at)? {
        if key == b"eexec" {
            break;
        }
        if key == b"{" {
            braces += 1;
            continue;
        }
        if key == b"}" {
            braces = braces.checked_sub(1).ok_or_else(unsupported)?;
            continue;
        }
        if braces > 0 {
            continue;
        }
        if !matches!(
            key,
            b"/isFixedPitch"
                | b"/IsFixedPitch"
                | b"/ItalicAngle"
                | b"/UnderlinePosition"
                | b"/UnderlineThickness"
        ) {
            continue;
        }
        let value = token(header, &mut at)?.ok_or_else(unsupported)?;
        let normalized = if key == b"/IsFixedPitch" {
            b"/isFixedPitch".as_slice()
        } else {
            key
        };
        if let Some(previous) = seen.insert(normalized, value)
            && previous != value
        {
            return Err(unsupported());
        }
        if normalized == b"/isFixedPitch" {
            metadata.fixed = match value {
                b"true" => true,
                b"false" => false,
                _ => return Err(unsupported()),
            };
            continue;
        }
        let number = std::str::from_utf8(value)
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .filter(|v| v.is_finite())
            .ok_or_else(unsupported)?;
        match normalized {
            b"/ItalicAngle" => {
                let fixed = (number * 65536.0).round();
                if fixed < f64::from(i32::MIN) || fixed > f64::from(i32::MAX) {
                    return Err(unsupported());
                }
                metadata.italic = fixed as i32;
            }
            b"/UnderlinePosition" | b"/UnderlineThickness" => {
                let n = number.round();
                if n < f64::from(i16::MIN) || n > f64::from(i16::MAX) {
                    return Err(unsupported());
                }
                if normalized == b"/UnderlinePosition" {
                    metadata.underline_position = n as i16
                } else {
                    metadata.underline_thickness = n as i16
                }
            }
            _ => {}
        }
    }
    Ok(())
}
