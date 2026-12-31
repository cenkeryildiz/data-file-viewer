//! Read-only data imports. Ordinary editable XLSX keeps its existing reader and writer.
use super::OpenRequest;
use crate::source::{Info, Plain, Source};
use dfv_table_duckdb::{Engine, Error, Kind, TableLoad, Value};
use dfv_table_xlsx::budget::{WORKBOOK_LIMITS, preflight_bytes};
use dfv_table_xlsx::xlsx_read::Package;
use gridcraft_core::{CellRef, Value as CellValue};
use gridcraft_xlsx::{DecryptError, IoError};
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

const OLE: [u8; 8] = [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1];
const DATA_ONLY: &str = "Read-only worksheet values: formulas use saved results without recalculation; dates, percentages and currency show their underlying values. Formatting and other workbook features are not displayed.";
const INTEGRITY: &str = "Encrypted workbook opened read-only. Agile package integrity is not checked; only open files from a source you trust.";

pub(super) fn encrypted_ooxml(path: &Path) -> Result<bool, Error> {
    let mut file = std::fs::File::open(path)
        .map_err(|_| Error::Invalid("The workbook could not be read.".into()))?;
    let mut head = [0; 8];
    match file.read_exact(&mut head) {
        Ok(()) => Ok(head == OLE),
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(_) => Err(Error::Invalid("The workbook could not be read.".into())),
    }
}

fn decoder_error(error: IoError) -> Error {
    match error {
        IoError::TooLarge(_) => Error::TooLarge("The workbook exceeds its import limits.".into()),
        _ => Error::Unsupported("The workbook cannot be imported exactly.".into()),
    }
}

fn decrypt_error(error: DecryptError) -> Error {
    match error {
        DecryptError::WrongPassword => Error::WrongPassword,
        DecryptError::Unsupported(_) => {
            Error::Unsupported("This workbook encryption is unsupported.".into())
        }
        DecryptError::Malformed(_) => Error::Invalid("The encrypted workbook is damaged.".into()),
    }
}

fn cell_value(value: &CellValue) -> Result<Value, Error> {
    Ok(match value {
        CellValue::Empty => Value::Null,
        CellValue::Number(number) if number.is_finite() => Value::Text(number.to_string()),
        CellValue::Text(text) => Value::Text(text.to_string()),
        CellValue::Bool(value) => Value::Text(if *value { "TRUE" } else { "FALSE" }.to_owned()),
        CellValue::Error(error) => Value::Text(error.as_str().to_owned()),
        _ => {
            return Err(Error::Unsupported(
                "The workbook contains an unsupported cell value.".into(),
            ));
        }
    })
}

fn check_report(report: &gridcraft_xlsx::ReadReport) -> Result<(), Error> {
    // These reader notices describe the requested values-only scope, not dropped values.
    if report.warnings.iter().any(|warning| {
        !warning.starts_with("XLSB data-only import:")
            && !warning.starts_with("ODS data-only import:")
            && !warning.starts_with("Imported from an Excel 97-2003 (.xls) workbook:")
    }) {
        return Err(Error::Unsupported(
            "The workbook reader skipped or repaired unsupported content; an exact read was refused.".into(),
        ));
    }
    Ok(())
}

fn array_results() -> Error {
    Error::Unsupported("The workbook has an array formula whose results this reader drops; an exact read was refused.".into())
}

/// The Gridcraft OOXML reader empties the cached results an array formula spilled into neighbouring
/// cells (it recalculates them; this viewer does not), so such a workbook is refused, not shown with gaps.
fn refuse_spilled_arrays(bytes: Vec<u8>) -> Result<(), Error> {
    let refused = |_| Error::Unsupported("The workbook cannot be imported exactly.".into());
    let mut package = Package::from_bytes(bytes, WORKBOOK_LIMITS).map_err(refused)?;
    for sheet in package.list_sheets().map_err(refused)? {
        let spilled = package.read_sheet(&sheet).map_err(refused)?.cells.values().any(|cell| {
            cell.formula.as_ref().is_some_and(|f| {
                f.kind.as_deref() == Some("array")
                    && f.range.as_deref().and_then(|r| r.split_once(':')).is_some_and(|(a, b)| a != b)
            })
        });
        if spilled {
            return Err(array_results());
        }
    }
    Ok(())
}

pub(super) fn open(
    request: &OpenRequest,
    kind: Kind,
    password: Option<&str>,
    cancel: &dyn Fn() -> Result<(), Error>,
) -> Result<Box<dyn Source>, Error> {
    let mut encrypted = false;
    let mut engine = Engine::open_loaded(&request.path, kind, &[], cancel, |loader| {
        cancel()?;
        let file = std::fs::File::open(&request.path)
            .map_err(|_| Error::Invalid("The workbook could not be read.".into()))?;
        if file
            .metadata()
            .map_err(|_| Error::Invalid("The workbook could not be read.".into()))?
            .len() > WORKBOOK_LIMITS.compressed_bytes
        {
            return Err(Error::TooLarge("The workbook exceeds the source byte limit.".into()));
        }
        let mut bytes = Vec::new();
        file.take(WORKBOOK_LIMITS.compressed_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Invalid("The workbook could not be read.".into()))?;
        if bytes.len() as u64 > WORKBOOK_LIMITS.compressed_bytes {
            return Err(Error::TooLarge("The workbook exceeds the source byte limit.".into()));
        }
        encrypted = matches!(kind, Kind::Xlsx | Kind::Xlsb) && bytes.starts_with(&OLE);
        if encrypted {
            gridcraft_xlsx::check_encryption(&bytes).map_err(decrypt_error)?;
            let password = password.ok_or(Error::PasswordRequired)?;
            bytes = gridcraft_xlsx::decrypt(&bytes, password).map_err(decrypt_error)?;
            cancel()?;
        }
        if kind != Kind::Xls {
            preflight_bytes(&bytes, &WORKBOOK_LIMITS)
                .map_err(|refusal| if refusal.code == "archive_incomplete" {
                    Error::Invalid("The workbook could not be read.".into())
                } else {
                    Error::TooLarge("The workbook package failed its bounded preflight.".into())
                })?;
        }
        let (book, report) = match kind {
            Kind::Xlsb => gridcraft_xlsx::read_xlsb(&bytes),
            Kind::Ods => gridcraft_xlsx::read_ods(&bytes),
            Kind::Xls => gridcraft_xlsx::read_xls(&bytes),
            Kind::Xlsx => gridcraft_xlsx::read_xlsx(&bytes),
            _ => {
                return Err(Error::Unsupported(
                    "This is not a supported workbook import.".into(),
                ));
            }
        }
        .map_err(decoder_error)?;
        cancel()?;
        check_report(&report)?;
        if kind == Kind::Xlsx {
            refuse_spilled_arrays(bytes)?;
        }
        let cell_limit = if kind == Kind::Xls { 4_000_000 } else { 1_000_000 };
        let mut total_cells = 0u64;
        let mut names = HashSet::new();
        for sheet in book.sheets {
            cancel()?;
            if sheet.name.is_empty() || !names.insert(sheet.name.to_lowercase()) {
                return Err(Error::Unsupported(
                    "The workbook has ambiguous worksheet names.".into(),
                ));
            }
            // A legacy .xls array formula empties its other cells in the same way.
            if sheet.cells.iter().any(|(_, cell)| {
                cell.formula.as_ref().and_then(|f| f.array).is_some_and(|range| !range.is_single())
            }) {
                return Err(array_results());
            }
            let range = sheet.cells.used_range();
            let (height, width) = range.map_or((0, 1), |range| {
                (u64::from(range.end.row) + 1, u64::from(range.end.col) + 1)
            });
            let cells = height.checked_mul(width)
                .ok_or_else(|| Error::TooLarge("The worksheet dimensions overflow.".into()))?;
            total_cells = total_cells.checked_add(cells)
                .ok_or_else(|| Error::TooLarge("The workbook dimensions overflow.".into()))?;
            if total_cells > cell_limit {
                return Err(Error::TooLarge("The worksheet rectangles exceed the import cell limit.".into()));
            }
            let columns = (0..width)
                .map(|column| {
                    (
                        dfv_table_xlsx::xlsx_read::column_letters(column as u32),
                        "VARCHAR".to_owned(),
                    )
                })
                .collect();
            let name = sheet.name.clone();
            loader.table(
                TableLoad {
                    name,
                    columns,
                    rows: Box::new((0..height).map(move |row| {
                        (0..width)
                            .map(|column| {
                                sheet.cells.get(CellRef::new(row as u32, column as u32))
                                    .map_or(Ok(Value::Null), |cell| cell_value(&cell.value))
                            })
                            .collect()
                    })),
                },
                false,
            )?;
        }
        loader.warnings.push(DATA_ONLY.to_owned());
        if encrypted {
            loader.warnings.push(INTEGRITY.to_owned());
        }
        Ok(())
    })?;
    engine.edit_blockers.push(
        "This workbook is available as read-only saved values.".to_owned(),
    );
    Ok(Box::new(Plain {
        engine,
        info: Info::default(),
    }))
}
