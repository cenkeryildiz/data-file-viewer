//! Stored validation rules for one cell. No formula evaluation or recalculation.
use crate::budget::Refusal;
use crate::xlsx_read::{parse_cell_ref, ref_text, text_of};
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub id: String,
    pub description: String,
}

fn refused() -> Refusal {
    Refusal::new(
        "validation_unsupported",
        "This worksheet's validation rules cannot be reviewed safely. The workbook was not changed.",
    )
}

fn covers(sqref: &str, cell: (u32, u32)) -> Result<bool, Refusal> {
    let mut found = false;
    if sqref.trim().is_empty() {
        return Err(refused());
    }
    for range in sqref.split_whitespace() {
        let range = range.replace('$', "");
        let (a, b) = range.split_once(':').unwrap_or((&range, &range));
        let (top, left) = parse_cell_ref(a).ok_or_else(refused)?;
        let (bottom, right) = parse_cell_ref(b).ok_or_else(refused)?;
        if top > bottom || left > right {
            return Err(refused());
        }
        found |= (top..=bottom).contains(&cell.0) && (left..=right).contains(&cell.1);
    }
    Ok(found)
}

struct Pending {
    start: usize,
    applies: bool,
    description: String,
    formula: bool,
}

fn begin(e: &BytesStart<'_>, start: usize, cell: (u32, u32)) -> Result<Pending, Refusal> {
    let mut attrs = BTreeMap::new();
    for attribute in e.attributes() {
        let attribute = attribute.map_err(|_| refused())?;
        let key = std::str::from_utf8(attribute.key.as_ref())
            .map_err(|_| refused())?
            .to_owned();
        let value = attribute
            .unescape_value()
            .map_err(|_| refused())?
            .into_owned();
        if value.len() > 4096 || attrs.insert(key, value).is_some() {
            return Err(refused());
        }
    }
    // Extension rules with child sqref/formula objects are refused rather than assigned guessed coverage.
    let applies = covers(attrs.get("sqref").ok_or_else(refused)?, cell)?;
    let description = [
        "type",
        "operator",
        "allowBlank",
        "sqref",
        "errorTitle",
        "error",
    ]
    .iter()
    .filter_map(|key| attrs.get(*key).map(|value| format!("{key}: {value}")))
    .collect::<Vec<_>>()
    .join("; ");
    Ok(Pending {
        start,
        applies,
        description,
        formula: false,
    })
}

fn finish(rule: Pending, xml: &[u8], end: usize, out: &mut Vec<Rule>) -> Result<(), Refusal> {
    if rule.applies {
        if out.len() >= 128
            || out.iter().map(|r| r.description.len()).sum::<usize>() + rule.description.len()
                > 65536
        {
            return Err(refused());
        }
        out.push(Rule {
            id: Sha256::digest(&xml[rule.start..end])
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            description: rule.description,
        });
    }
    Ok(())
}

/// Confirm every applicable rule, including values which may satisfy it; never claim a calculation.
pub fn for_cell(xml: &[u8], cell: &str) -> Result<Vec<Rule>, Refusal> {
    let cell = parse_cell_ref(cell).ok_or_else(refused)?;
    let text = std::str::from_utf8(xml).map_err(|_| refused())?;
    if text.contains("<!DOCTYPE") {
        return Err(refused());
    }
    if !text.contains("dataValidation") {
        return Ok(Vec::new());
    }
    let mut reader = Reader::from_reader(xml);
    let (mut pending, mut out, mut count) = (None::<Pending>, Vec::new(), 0);
    loop {
        let start = reader.buffer_position() as usize;
        match reader.read_event() {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"dataValidation" => {
                count += 1;
                if pending.is_some() || count > 10000 {
                    return Err(refused());
                }
                pending = Some(begin(&e, start, cell)?);
            }
            Ok(Event::Empty(e)) if e.local_name().as_ref() == b"dataValidation" => {
                count += 1;
                if pending.is_some() || count > 10000 {
                    return Err(refused());
                }
                finish(
                    begin(&e, start, cell)?,
                    xml,
                    reader.buffer_position() as usize,
                    &mut out,
                )?;
            }
            Ok(Event::Start(e) | Event::Empty(e)) if pending.is_some() => {
                let name = e.local_name();
                if !matches!(name.as_ref(), b"formula1" | b"formula2")
                    || pending.as_ref().unwrap().formula
                {
                    return Err(refused());
                }
                let rule = pending.as_mut().unwrap();
                rule.description
                    .push_str(&format!("; {}: ", String::from_utf8_lossy(name.as_ref())));
                // Empty formula elements carry no formula text.
                rule.formula = !xml[start..reader.buffer_position() as usize].ends_with(b"/>");
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"dataValidation" => {
                let rule = pending.take().ok_or_else(refused)?;
                if rule.formula {
                    return Err(refused());
                }
                finish(rule, xml, reader.buffer_position() as usize, &mut out)?;
            }
            Ok(Event::End(e)) if pending.is_some() => {
                if !matches!(e.local_name().as_ref(), b"formula1" | b"formula2") {
                    return Err(refused());
                }
                pending.as_mut().unwrap().formula = false;
            }
            Ok(Event::Text(t)) => {
                if let Some(rule) = &mut pending {
                    let text = text_of(&t);
                    if !rule.formula && !text.trim().is_empty() {
                        return Err(refused());
                    }
                    if rule.formula {
                        rule.description.push_str(&text);
                    }
                }
            }
            Ok(Event::GeneralRef(r)) => {
                if let Some(rule) = &mut pending {
                    if !rule.formula {
                        return Err(refused());
                    }
                    rule.description.push_str(&ref_text(&r));
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(rule) = &mut pending {
                    if !rule.formula {
                        return Err(refused());
                    }
                    rule.description
                        .push_str(&t.decode().map_err(|_| refused())?);
                }
            }
            Ok(Event::DocType(_)) | Err(_) => return Err(refused()),
            Ok(Event::Eof) if pending.is_none() => break,
            Ok(Event::Eof) => return Err(refused()),
            _ => {}
        }
        if pending
            .as_ref()
            .is_some_and(|r| r.description.len() > 16384)
        {
            return Err(refused());
        }
    }
    Ok(out)
}
