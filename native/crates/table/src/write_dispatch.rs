//! Source-identity checked mutations. Writers stage/read back their own formats; publication owns replacement.
use crate::safe_mode::error;
use crate::write_support::{self as support, Fail, Ledger, Published, ReceiptJson, Scalar};
use crate::{Tables, counter, text};
use dfv_table_duckdb::Kind;
use dfv_table_protocol::errors::*;
use dfv_table_protocol::{Control, ErrorBody};
use dfv_table_publication::{Protection, Publisher, SourceState};
use serde_json::{Map, Value, json};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_EDIT_BYTES: u64 = 256 << 20;

pub(crate) fn writable(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::Duckdb
            | Kind::Sqlite
            | Kind::Csv
            | Kind::Parquet
            | Kind::Arrow
            | Kind::Feather
            | Kind::Xlsx
    )
}
fn storage() -> Result<(Publisher, Ledger), ErrorBody> {
    let root = std::env::var_os("DFV_TABLE_STATE_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| error(READ_ONLY, "Persistent save storage is unavailable."))?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .map_err(|_| {
            error(
                QUERY_FAILED,
                "Persistent save storage could not be created.",
            )
        })?;
    let meta = fs::symlink_metadata(&root)
        .map_err(|_| error(QUERY_FAILED, "Save storage is unavailable."))?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(error(
            POLICY_REFUSED,
            "Save storage must be a private directory.",
        ));
    }
    let root =
        fs::canonicalize(root).map_err(|_| error(QUERY_FAILED, "Save storage is unavailable."))?;
    let publisher = Publisher::new(
        &root.join("publication"),
        Protection {
            paths: vec![root.clone()],
            ..Protection::default()
        },
    )
    .map_err(|_| error(QUERY_FAILED, "Publication storage is unavailable."))?;
    Ok((publisher, Ledger(root.join("mutations"))))
}

/// Restore a comparison grant only from the original private ledger and verified publication.
pub(crate) fn restore_backup(
    source: &Path,
    kind: Kind,
    path: &str,
    control: &Control,
) -> Result<dfv_table_backup_diff::Backup, ErrorBody> {
    let invalid = || {
        error(
            STALE_SOURCE,
            "The remembered backup is missing, changed or unverified.",
        )
    };
    let path = Path::new(path);
    let meta = fs::symlink_metadata(path).map_err(|_| invalid())?;
    if !meta.is_file() || meta.len() > MAX_EDIT_BYTES {
        return Err(invalid());
    }
    let path = fs::canonicalize(path).map_err(|_| invalid())?;
    if !support::is_backup_target(source, &path) {
        return Err(error(
            POLICY_REFUSED,
            "The backup does not belong to this source.",
        ));
    }
    let (publisher, ledger) = storage()?;
    let records = fs::read_dir(&ledger.0).map_err(|_| invalid())?;
    let mut restored = None;
    for (index, entry) in records.enumerate() {
        control.check()?;
        if index >= 10_000 {
            return Err(error(
                RESOURCE_LIMIT,
                "The backup history exceeds the restore limit.",
            ));
        }
        let entry = entry.map_err(|_| invalid())?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix("mutation-"))
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|id| support::valid_id(id))
        else {
            continue;
        };
        let Some(record) = ledger.read(id) else {
            continue;
        };
        let receipt = &record["receipt"];
        if record["format"] != "dfv-table-mutation"
            || record["version"] != 1
            || record["state"] != "published"
            || receipt["operation"] != "createBackup"
            || receipt["outcome"] != "published"
            || receipt["source_before"]["path"].as_str() != source.to_str()
            || receipt["source_before"]["file_kind"] != kind.as_str()
            || receipt["backup_path"].as_str() != path.to_str()
        {
            continue;
        }
        if restored.is_some() {
            return Err(invalid());
        }
        let publication_id = record["receipt_id"].as_str().ok_or_else(invalid)?;
        let published = publisher
            .inspect_matching(publication_id, |target, original| {
                target == path && original.is_none()
            })
            .map_err(|_| invalid())?;
        control.check()?;
        if !published.finalized || !published.receipt.durable {
            return Err(invalid());
        }
        restored = Some(dfv_table_backup_diff::Backup {
            path: path.clone(),
            length: published.length,
            sha256: published.sha256,
            source: SourceState::capture(source).map_err(|_| invalid())?,
            receipt: published.receipt,
        });
    }
    restored.ok_or_else(invalid)
}
fn row(args: &Map<String, Value>) -> Result<Vec<(String, Scalar)>, ErrorBody> {
    let r = args
        .get("row_values")
        .and_then(Value::as_object)
        .filter(|r| !r.is_empty() && r.len() <= 2048)
        .ok_or_else(|| {
            error(
                MALFORMED_VALUE,
                "An edit needs the pre-edit values of its row.",
            )
        })?;
    r.iter()
        .map(|(k, v)| Ok((k.clone(), support::scalar(v)?)))
        .collect()
}
fn backup_error(e: dfv_table_backup_diff::BackupError) -> ErrorBody {
    use dfv_table_backup_diff::BackupError::*;
    let code = match e {
        NotApplicable => READ_ONLY,
        SourceChanged | Unverified => STALE_SOURCE,
        TooLarge { .. } => RESOURCE_LIMIT,
        _ => QUERY_FAILED,
    };
    error(
        code,
        "A verified backup could not be created; editing stays locked.",
    )
}
fn make_backup(
    tables: &mut Tables,
    id: &str,
    publisher: &Publisher,
    lock: &dfv_table_publication::WriterLock,
) -> Result<(), ErrorBody> {
    let engine = tables.engine(id)?;
    engine
        .check_source()
        .map_err(|_| error(STALE_SOURCE, "The source changed before its backup."))?;
    let sqlite = engine.kind == Kind::Sqlite;
    let snapshot_directory = if sqlite {
        Some(
            tempfile::tempdir()
                .map_err(|_| error(QUERY_FAILED, "Private backup storage is unavailable."))?,
        )
    } else {
        None
    };
    let backup = if let Some(directory) = &snapshot_directory {
        let snapshot = directory.path().join("snapshot.sqlite");
        dfv_table_sqlite::backup_snapshot(lock.target(), &snapshot).map_err(|_| {
            error(
                RUNTIME_BUSY,
                "A consistent SQLite backup could not be created; editing stays locked.",
            )
        })?;
        engine
            .check_source()
            .map_err(|_| error(STALE_SOURCE, "The source changed during its backup."))?;
        dfv_table_backup_diff::create_backup_from(
            publisher,
            lock,
            &snapshot,
            || Ok(()),
            &Default::default(),
        )
    } else {
        dfv_table_backup_diff::create_backup(publisher, lock, || Ok(()), &Default::default())
    }
    .map_err(backup_error)?;
    engine
        .check_source()
        .map_err(|_| error(STALE_SOURCE, "The source changed during its backup."))?;
    let expected = &tables.sessions.get(id)?.current.identity;
    dfv_table_publication::verify_file(&expected.path, expected.size, &expected.fingerprint)
        .map_err(|_| error(STALE_SOURCE, "The source changed during its backup."))?;
    if !sqlite && (backup.length != expected.size || backup.sha256 != expected.fingerprint) {
        return Err(error(
            STALE_SOURCE,
            "The source changed before its backup completed; reopen it.",
        ));
    }
    let state = tables.writes.get_mut(id).expect("open creates state");
    state.backup = Some(backup);
    state.backup_reader = None;
    state.backup_directory = None;
    Ok(())
}
fn sqlite_value(value: &Scalar) -> Result<dfv_table_sqlite::Cell, Fail> {
    use dfv_table_sqlite::Cell as S;
    Ok(match value {
        Scalar::Null => S::Null,
        Scalar::Bool(v) => S::Integer(i64::from(*v)),
        Scalar::Int(v) => S::Integer(i64::try_from(*v).map_err(|_| {
            support::refuse(
                MALFORMED_VALUE,
                "This integer exceeds SQLite's exact range.",
            )
        })?),
        Scalar::Float(v) => S::Real(*v),
        Scalar::Text(v) => S::Text(v.clone()),
    })
}
fn duck_value(value: &Scalar) -> Result<duckdb::types::Value, Fail> {
    use duckdb::types::Value as D;
    Ok(match value {
        Scalar::Null => D::Null,
        Scalar::Bool(v) => D::Boolean(*v),
        Scalar::Int(v) => D::HugeInt(*v),
        Scalar::Float(v) => D::Double(*v),
        Scalar::Text(v) => D::Text(v.clone()),
    })
}
fn arrow_error(e: dfv_table_arrow_write::Error) -> Result<Published, Fail> {
    use dfv_table_arrow_write::Error::*;
    let code = match e {
        NoMatch => return Ok(Published::NoMatch),
        Ambiguous(_) => AMBIGUOUS_ROW,
        UnsupportedType(_) | Unsupported(_) => UNSUPPORTED,
        Source(_) | Write(_) => QUERY_FAILED,
        _ => MALFORMED_VALUE,
    };
    Err(support::refuse(
        code,
        "The edit could not be represented exactly in this file.",
    ))
}
fn sqlite_write(
    path: &Path,
    table: &str,
    column: &str,
    value: &Scalar,
    row: &[(String, Scalar)],
) -> Result<Published, Fail> {
    use dfv_table_db_write::{Outcome, WriteError};
    let stamp = dfv_table_db_write::FileStamp::of(path)
        .map_err(|_| support::refuse(STALE_SOURCE, "The source changed."))?;
    let reader = dfv_table_sqlite::open_read_only(
        path,
        dfv_table_sqlite::OpenMode::ReadOnly,
        Duration::ZERO,
    )
    .map_err(|_| support::refuse(QUERY_FAILED, "The SQLite source could not be read."))?;
    let plan = dfv_table_sqlite::plan_tables(&reader, None)
        .map_err(|_| support::refuse(QUERY_FAILED, "The SQLite source could not be planned."))?;
    drop(reader);
    let edit = dfv_table_db_write::CellEdit {
        table: table.into(),
        column: column.into(),
        new_value: sqlite_value(value)?,
        row: row
            .iter()
            .map(|(k, v)| Ok((k.clone(), sqlite_value(v)?)))
            .collect::<Result<_, Fail>>()?,
    };
    match dfv_table_db_write::update_cell(path, &plan, &stamp, &edit, Duration::ZERO) {
        Ok(Outcome::NoMatch) => Ok(Published::NoMatch),
        Ok(Outcome::Updated { .. }) => Ok(Published::Yes {
            receipt: None,
            reconciled: false,
        }),
        Err(e) => {
            let code = match e {
                WriteError::Ambiguous => AMBIGUOUS_ROW,
                WriteError::Locked => RUNTIME_BUSY,
                WriteError::ReadOnly => READ_ONLY,
                WriteError::SourceReplaced { committed: true } | WriteError::CommitFailed(_) => {
                    MUTATION_UNKNOWN
                }
                WriteError::SourceReplaced { committed: false } => STALE_SOURCE,
                WriteError::SchemaChanged => TABLE_CHANGED,
                _ => MALFORMED_VALUE,
            };
            Err(ErrorBody::new(code, "The SQLite edit did not complete.")
                .outcome(if code == MUTATION_UNKNOWN {
                    "unknown"
                } else {
                    "not-published"
                })
                .into())
        }
    }
}

/// Whether the engine reads this CSV's numbers the European way, and the reader options that say so.
fn csv_locale(engine: &dfv_table_duckdb::Engine) -> (bool, &'static str) {
    let eu = engine
        .number_locale
        .as_ref()
        .is_some_and(|r| r.locale == Some(dfv_table_duckdb::locale::NumberLocale::Eu));
    (eu, if eu { ", decimal_separator=',', thousands='.'" } else { "" })
}

type Sniffed = (String, String, String, bool, i64, Option<String>, Option<String>);
/// The dialect the engine reads the CSV with: delimiter, quote and escape (`""` = none), header, skipped
/// lines, date and timestamp formats.
fn sniff(engine: &dfv_table_duckdb::Engine, locale: &str) -> Result<Sniffed, dfv_table_duckdb::Error> {
    let (delimiter,quote,escape,header,skip,date_format,timestamp_format):Sniffed=
        engine.conn().query_row(&format!("select Delimiter,Quote,Escape,HasHeader,SkipRows,DateFormat,TimestampFormat from sniff_csv({}{locale})",dfv_table_duckdb::duckdb::quote_literal(&engine.path.to_string_lossy())),[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))?;
    let none = |v: String| if v == "(empty)" { String::new() } else { v };
    Ok((delimiter, none(quote), none(escape), header, skip, date_format, timestamp_format))
}

struct CsvTarget {
    dialect: dfv_table_csv_write::Dialect,
    row: Vec<(String, Option<String>)>,
    value: Option<String>,
    numeric: bool,
    decimal_comma: bool,
    skip_lines: usize,
    sha256: String,
}

/// Recover the original text of a uniquely matched displayed row; the byte writer still locates the record itself.
fn csv_target(
    engine: &dfv_table_duckdb::Engine,
    table: &str,
    column: &str,
    value: &Scalar,
    row: &[(String, Scalar)],
    sha256: &str,
    control: &Control,
) -> Result<Option<CsvTarget>, ErrorBody> {
    use dfv_table_duckdb::duckdb::{quote_ident as qi, quote_literal as ql};
    let (decimal_comma, locale) = csv_locale(engine);
    let result = crate::controlled(engine, control, || {
        let c = engine.conn();
        let (delimiter, quote, escape, header, skip, date_format, timestamp_format) =
            sniff(engine, locale)?;
        if delimiter.len() != 1 || quote.len() > 1 || skip < 0 {
            return Err(dfv_table_duckdb::Error::Unsupported("CSV dialect".into()));
        }
        let columns = engine.query_columns(&engine.catalog, "main", table)?;
        let source_type = columns
            .iter()
            .find(|c| c.name == column)
            .ok_or_else(|| dfv_table_duckdb::Error::Invalid("Column".into()))?
            .data_type
            .as_str();
        let mut ordinal = "__dfv_csv_record".to_owned();
        while columns.iter().any(|c| c.name == ordinal) {
            ordinal.push('_');
        }
        let ordinal = qi(&ordinal);
        let names = columns
            .iter()
            .map(|c| format!("_raw.{}", qi(&c.name)))
            .collect::<Vec<_>>()
            .join(",");
        let predicates = row
            .iter()
            .map(|(name, _)| format!("{} is not distinct from ?", qi(name)))
            .collect::<Vec<_>>()
            .join(" and ");
        let parameters = row
            .iter()
            .map(|(_, v)| {
                duck_value(v).map_err(|_| dfv_table_duckdb::Error::Invalid("Row value".into()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let raw = format!(
            "read_csv({},all_varchar=true,header={header},skip={skip},delim={},quote={},escape={}{locale})",
            ql(&engine.path.to_string_lossy()),
            ql(&delimiter),
            ql(&quote),
            ql(&escape)
        );
        let sql = format!(
            "with _typed as (select row_number() over () as {ordinal},* from {}), _raw as (select row_number() over () as {ordinal},* from {raw}) select {names},(select count(*) from _typed),(select count(*) from _raw) from _raw join (select {ordinal} from _typed where {predicates} limit 2) as _match using({ordinal})",
            qi(table)
        );
        let mut statement = c.prepare(&sql)?;
        let rows = statement
            .query_map(duckdb::params_from_iter(parameters), |r| {
                let values = (0..columns.len())
                    .map(|i| r.get::<_, Option<String>>(i))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((
                    values,
                    r.get::<_, i64>(columns.len())?,
                    r.get::<_, i64>(columns.len() + 1)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let numeric = matches!(
            source_type,
            "TINYINT"
                | "SMALLINT"
                | "INTEGER"
                | "BIGINT"
                | "HUGEINT"
                | "UTINYINT"
                | "USMALLINT"
                | "UINTEGER"
                | "UBIGINT"
                | "UHUGEINT"
                | "FLOAT"
                | "DOUBLE"
        ) || source_type.starts_with("DECIMAL(");
        let value = match value {
            Scalar::Null => None,
            _ if numeric || source_type == "BOOLEAN" => c.query_row(
                &format!("select cast(cast(? as {source_type}) as varchar)"),
                [duck_value(value)
                    .map_err(|_| dfv_table_duckdb::Error::Invalid("Value".into()))?],
                |r| r.get(0),
            )?,
            _ if source_type == "DATE" && date_format.is_some() => c.query_row(
                "select strftime(cast(? as date),?)",
                [value.text(), date_format],
                |r| r.get(0),
            )?,
            _ if source_type == "TIMESTAMP" && timestamp_format.is_some() => c.query_row(
                "select strftime(cast(? as timestamp),?)",
                [value.text(), timestamp_format],
                |r| r.get(0),
            )?,
            _ => value.text(),
        };
        Ok((rows, columns, delimiter, quote, skip, value, numeric))
    })?;
    let (mut rows, columns, delimiter, quote, skip, value, numeric) = result;
    if rows.len() > 1 {
        return Err(error(
            AMBIGUOUS_ROW,
            "More than one source row matches the edit.",
        ));
    }
    let Some((values, typed_count, raw_count)) = rows.pop() else {
        return Ok(None);
    };
    if typed_count != raw_count {
        return Err(error(
            UNSUPPORTED,
            "The CSV read and raw record counts differ; editing is unavailable.",
        ));
    }
    Ok(Some(CsvTarget {
        dialect: dfv_table_csv_write::Dialect {
            delimiter: delimiter.as_bytes()[0],
            quote: quote.as_bytes().first().copied().unwrap_or(b'"'),
        },
        row: columns
            .into_iter()
            .zip(values)
            .map(|(c, v)| (c.name, v))
            .collect(),
        value,
        numeric,
        decimal_comma,
        skip_lines: skip as usize,
        sha256: sha256.into(),
    }))
}

struct CellEdit<'a> {
    table: &'a str,
    column: &'a str,
    value: &'a Scalar,
    row: &'a [(String, Scalar)],
}

fn save(
    publisher: &Publisher,
    lock: &dfv_table_publication::WriterLock,
    kind: Kind,
    edit: CellEdit<'_>,
    xlsx_target: Option<&Value>,
    xlsx_validation: Option<&Value>,
    csv_target: Option<&CsvTarget>,
) -> Result<Published, Fail> {
    let CellEdit {
        table,
        column,
        value,
        row,
    } = edit;
    let path = lock.target();
    if kind == Kind::Sqlite {
        return sqlite_write(path, table, column, value, row);
    }
    if kind == Kind::Duckdb {
        use dfv_table_db_write::duckdb_write as d;
        let plan = d::plan(path)
            .map_err(|_| support::refuse(QUERY_FAILED, "The database could not be planned."))?;
        let edit = d::CellEdit {
            schema: "main".into(),
            table: table.into(),
            column: column.into(),
            value: duck_value(value)?,
            row: row
                .iter()
                .map(|(k, v)| Ok((k.clone(), duck_value(v)?)))
                .collect::<Result<_, Fail>>()?,
        };
        let work = tempfile::tempdir().map_err(|_| {
            support::refuse(QUERY_FAILED, "The save workspace could not be created.")
        })?;
        let saved = d::from_display(&plan, edit)
            .and_then(|edit| d::update_cell(publisher, lock, &plan, &edit, work.path()));
        return match saved {
            Ok(d::Outcome::NoMatch) => Ok(Published::NoMatch),
            Ok(d::Outcome::Updated { receipt, .. }) => Ok(Published::Yes {
                receipt: Some(receipt),
                reconciled: false,
            }),
            Err(d::Error::Publish(e)) => support::reconcile(publisher, e),
            Err(e) => Err(support::refuse(
                match e {
                    d::Error::Locked(_) => RUNTIME_BUSY,
                    d::Error::Unsupported(_) => UNSUPPORTED,
                    d::Error::SourceChanged => STALE_SOURCE,
                    d::Error::SchemaChanged => TABLE_CHANGED,
                    d::Error::Ambiguous => AMBIGUOUS_ROW,
                    _ => MALFORMED_VALUE,
                },
                "The database edit could not be saved exactly.",
            )),
        };
    }
    let expected = SourceState::capture(path).map_err(|e| {
        support::reconcile(publisher, e)
            .err()
            .unwrap_or_else(|| support::refuse(STALE_SOURCE, "The source changed."))
    })?;
    let new_text = value.text();
    let row_text: Vec<_> = row.iter().map(|(k, v)| (k.clone(), v.text())).collect();
    let refs: Vec<_> = row_text
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_deref()))
        .collect();
    let edit = dfv_table_arrow_write::CellEdit {
        column,
        value: new_text.as_deref(),
        row: &refs,
    };
    if kind == Kind::Parquet {
        return match dfv_table_parquet_write::save_cell(publisher, lock, &Default::default(), &edit)
        {
            Ok(receipt) => Ok(Published::Yes {
                receipt: Some(receipt),
                reconciled: false,
            }),
            Err(dfv_table_parquet_write::Error::Edit(e)) => arrow_error(e),
            Err(dfv_table_parquet_write::Error::Publication(e)) => support::reconcile(publisher, e),
            Err(e) => Err(support::refuse(
                match e {
                    dfv_table_parquet_write::Error::TooLarge(_) => RESOURCE_LIMIT,
                    dfv_table_parquet_write::Error::Changed => STALE_SOURCE,
                    dfv_table_parquet_write::Error::Unsupported(_) => UNSUPPORTED,
                    _ => QUERY_FAILED,
                },
                "The Parquet edit could not be saved exactly.",
            )),
        };
    }
    let bytes = match kind {
        Kind::Arrow | Kind::Feather => {
            match dfv_table_arrow_write::edit_cell(path, &Default::default(), &edit) {
                Ok(v) => v,
                Err(e) => return arrow_error(e),
            }
        }
        Kind::Csv => {
            let src = fs::read(path)
                .map_err(|_| support::refuse(QUERY_FAILED, "The CSV source could not be read."))?;
            let target = csv_target
                .ok_or_else(|| support::refuse(NO_MATCHING_ROW, "No source row matched."))?;
            if dfv_table_publication::digest(&src) != target.sha256 {
                return Err(support::refuse(
                    STALE_SOURCE,
                    "The CSV source changed before saving.",
                ));
            }
            let refs = target
                .row
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_deref()))
                .collect::<Vec<_>>();
            let new = target
                .value
                .as_deref()
                .map_or(dfv_table_csv_write::NewValue::Null, |text| {
                    if target.numeric {
                        dfv_table_csv_write::NewValue::Number {
                            text,
                            decimal_comma: target.decimal_comma,
                        }
                    } else {
                        dfv_table_csv_write::NewValue::Text(text)
                    }
                });
            let split = if src.contains(&b'\n') { b'\n' } else { b'\r' };
            let prefix = src
                .split_inclusive(|b| *b == split)
                .take(target.skip_lines)
                .map(|line| line.len())
                .sum::<usize>();
            match dfv_table_csv_write::update_cell(
                &src[prefix..],
                target.dialect,
                column,
                dfv_table_csv_write::Target::Match(&refs),
                new,
            ) {
                Ok(v) => {
                    let mut out = src[..prefix].to_vec();
                    out.extend(v);
                    out
                }
                Err(dfv_table_csv_write::WriteError::RowNotFound) => return Ok(Published::NoMatch),
                Err(dfv_table_csv_write::WriteError::Ambiguous { .. }) => {
                    return Err(support::refuse(
                        AMBIGUOUS_ROW,
                        "More than one CSV row matches.",
                    ));
                }
                Err(_) => {
                    return Err(support::refuse(
                        MALFORMED_VALUE,
                        "The CSV edit cannot be saved exactly.",
                    ));
                }
            }
        }
        Kind::Xlsx => {
            let target = xlsx_target.ok_or_else(|| {
                support::refuse(UNSUPPORTED, "This workbook cell could not be located.")
            })?;
            let names = target["column_names"]
                .as_array()
                .and_then(|v| {
                    v.iter()
                        .map(|v| v.as_str().map(str::to_owned))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| support::refuse(MALFORMED_VALUE, "Invalid worksheet target."))?;
            let cv = |s: &Scalar| match s {
                Scalar::Null => dfv_table_xlsx_patch::CellValue::Null,
                Scalar::Bool(v) => dfv_table_xlsx_patch::CellValue::Bool(*v),
                Scalar::Int(v) => dfv_table_xlsx_patch::CellValue::BigInt(v.to_string()),
                Scalar::Float(v) => dfv_table_xlsx_patch::CellValue::Number(*v),
                Scalar::Text(v) => dfv_table_xlsx_patch::CellValue::Text(v.clone()),
            };
            let previous = row
                .iter()
                .find(|(k, _)| k == column)
                .ok_or_else(|| support::refuse(MALFORMED_VALUE, "The pre-edit cell is missing."))?;
            let src = fs::read(path)
                .map_err(|_| support::refuse(QUERY_FAILED, "The workbook could not be read."))?;
            let request = dfv_table_xlsx_patch::PatchRequest {
                sheet_path: target["sheet_path"].as_str().unwrap_or_default().into(),
                column_name: target["column_name"].as_str().unwrap_or_default().into(),
                column_names: names,
                row_ordinal: target["row_ordinal"]
                    .as_i64()
                    .ok_or_else(|| support::refuse(MALFORMED_VALUE, "Invalid worksheet row."))?,
                verbatim: true,
                expected_sha256: Some(dfv_table_publication::digest(&src)),
                expected_current: cv(&previous.1),
                new_value: cv(value),
                validation_override: xlsx_validation
                    .and_then(|review| review["rules"].as_array())
                    .map(|rules| {
                        rules
                            .iter()
                            .filter_map(|r| r["id"].as_str().map(str::to_owned))
                            .collect()
                    }),
            };
            dfv_table_xlsx_patch::patch_cell(&src, &request)
                .map_err(|e| {
                    if e.0 == dfv_table_xlsx_patch::xlsx_patch::PROTECTED_SHEET {
                        return support::refuse(
                            READ_ONLY,
                            dfv_table_xlsx_patch::xlsx_patch::PROTECTED_SHEET,
                        );
                    }
                    support::refuse(
                        MALFORMED_VALUE,
                        "The workbook edit cannot be saved exactly.",
                    )
                })?
                .bytes
        }
        _ => return Err(support::refuse(READ_ONLY, "This format is read-only.")),
    };
    match publisher.publish(lock, &bytes, Some(&expected)) {
        Ok(receipt) => Ok(Published::Yes {
            receipt: Some(receipt),
            reconciled: false,
        }),
        Err(e) => support::reconcile(publisher, e),
    }
}

/// B6: the new columns' values, as the target format writes them.
enum Values {
    /// CSV: per new column, whether it is numeric, and its text per row (`None` = null).
    Text(Vec<(bool, Vec<Option<String>>)>),
    Arrow(duckdb::arrow::record_batch::RecordBatch),
}
/// B6: a derived whole-table query's output layout and the calculated columns it adds.
struct Calculated {
    names: Vec<String>,
    source: Vec<String>,
    extra: Vec<String>,
    rows: u64,
    values: Values,
}

/// Read a calculated-column query through the normal read policy. It may read only `table`, must keep
/// every column of the table unchanged and row for row, and must add at least one column.
fn calculated(
    engine: &dfv_table_duckdb::Engine,
    kind: Kind,
    table: &str,
    sql: &str,
    control: &Control,
) -> Result<Calculated, ErrorBody> {
    use dfv_table_duckdb::duckdb::quote_ident as qi;
    use dfv_table_duckdb::query::{strip_trailing_semicolon, wrap_as_subquery};
    let refuse = |m: String| -> Result<Result<Calculated, ErrorBody>, dfv_table_duckdb::Error> {
        Ok(Err(error(POLICY_REFUSED, &m)))
    };
    crate::controlled(engine, control, || {
        let tables = engine.referenced_query_tables(sql)?;
        engine.assert_read_sql(sql)?;
        if tables.len() != 1 || !tables.iter().all(|t| t.eq_ignore_ascii_case(table)) {
            return refuse("Calculated columns can be saved only from a query of this one table.".into());
        }
        let c = engine.conn();
        let body = wrap_as_subquery(&strip_trailing_semicolon(sql));
        let schema = c
            .prepare(&format!("select * from {body} as _b6 limit 0"))?
            .query_arrow([])?
            .get_schema();
        let names: Vec<String> = schema.fields().iter().map(|f| f.name().clone()).collect();
        let source: Vec<String> = engine
            .query_columns(&engine.catalog, "main", table)?
            .into_iter()
            .map(|c| c.name)
            .collect();
        let mut folded: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
        folded.sort_unstable();
        folded.dedup();
        if folded.len() != names.len() || !source.iter().all(|n| names.contains(n)) {
            return refuse("Every column of the table must appear once, unchanged, beside the calculated columns.".into());
        }
        let extra: Vec<String> = names.iter().filter(|n| !source.contains(n)).cloned().collect();
        if extra.is_empty() {
            return refuse("The query adds no calculated column.".into());
        }
        let mut ordinal = "__dfv_row".to_owned();
        while names.iter().any(|n| n.eq_ignore_ascii_case(&ordinal)) {
            ordinal.push('_');
        }
        let r = qi(&ordinal);
        let kept = source.iter().map(|n| qi(n)).collect::<Vec<_>>().join(",");
        let differs = source
            .iter()
            .map(|n| format!("a.{0} is distinct from b.{0}", qi(n)))
            .collect::<Vec<_>>()
            .join(" or ");
        let (made, rows, changed): (i64, i64, i64) = c.query_row(
            &format!(
                "with a as (select row_number() over () as {r},{kept} from {body} as _b6), \
                 b as (select row_number() over () as {r},{kept} from {}) \
                 select (select count(*) from a),(select count(*) from b),\
                 (select count(*) from a join b using ({r}) where {differs})",
                qi(table)
            ),
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        // A set-returning expression (unnest) would add rows that belong to no row of the file.
        if made != rows {
            return refuse(format!("The calculated columns gave {made} rows for {rows} rows in the file, so nothing was saved."));
        }
        if changed != 0 {
            return refuse("The query changes existing columns; only new calculated columns can be saved.".into());
        }
        let values = if kind == Kind::Csv {
            let list = extra
                .iter()
                .map(|n| format!("cast({} as varchar)", qi(n)))
                .collect::<Vec<_>>()
                .join(",");
            let mut statement = c.prepare(&format!("select {list} from {body} as _b6"))?;
            let mut result = statement.query([])?;
            let mut columns = vec![Vec::new(); extra.len()];
            while let Some(row) = result.next()? {
                for (i, column) in columns.iter_mut().enumerate() {
                    column.push(row.get::<_, Option<String>>(i)?);
                }
            }
            Values::Text(
                extra
                    .iter()
                    .zip(columns)
                    .map(|(n, v)| (schema.field_with_name(n).is_ok_and(|f| f.data_type().is_numeric()), v))
                    .collect(),
            )
        } else {
            let list = extra.iter().map(|n| qi(n)).collect::<Vec<_>>().join(",");
            let mut statement = c.prepare(&format!("select {list} from {body} as _b6"))?;
            let arrow = statement.query_arrow([])?;
            let schema = arrow.get_schema();
            let batches: Vec<_> = arrow.collect();
            Values::Arrow(
                duckdb::arrow::compute::concat_batches(&schema, &batches)
                    .map_err(|e| dfv_table_duckdb::Error::Engine(e.to_string()))?,
            )
        };
        engine.check_source()?;
        Ok(Ok(Calculated {
            names,
            source,
            extra,
            rows: rows as u64,
            values,
        }))
    })?
}

/// B6: write the calculated columns into a CSV, Parquet, Arrow or Feather source and publish it.
fn save_columns(
    publisher: &Publisher,
    lock: &dfv_table_publication::WriterLock,
    kind: Kind,
    calculated: &Calculated,
    csv: Option<(dfv_table_csv_write::Dialect, usize, bool, &str)>,
) -> Result<Published, Fail> {
    let path = lock.target();
    let names: Vec<&str> = calculated.names.iter().map(String::as_str).collect();
    let refused = |code| support::refuse(code, "The calculated columns cannot be saved exactly into this file.");
    if let (Kind::Parquet, Values::Arrow(extra)) = (kind, &calculated.values) {
        use dfv_table_parquet_write::Error as P;
        return match dfv_table_parquet_write::save_columns(publisher, lock, &Default::default(), &names, extra) {
            Ok(receipt) => Ok(Published::Yes {
                receipt: Some(receipt),
                reconciled: false,
            }),
            Err(P::Publication(e)) => support::reconcile(publisher, e),
            Err(e) => Err(refused(match e {
                P::TooLarge(_) => RESOURCE_LIMIT,
                P::Changed => STALE_SOURCE,
                P::Unsupported(_) | P::Edit(_) => UNSUPPORTED,
                _ => QUERY_FAILED,
            })),
        };
    }
    let expected = SourceState::capture(path).map_err(|e| {
        support::reconcile(publisher, e)
            .err()
            .unwrap_or_else(|| support::refuse(STALE_SOURCE, "The source changed."))
    })?;
    let bytes = match (kind, &calculated.values) {
        (Kind::Arrow | Kind::Feather, Values::Arrow(extra)) => {
            dfv_table_arrow_write::insert_columns(path, &Default::default(), &names, extra).map_err(|e| {
                refused(match e {
                    dfv_table_arrow_write::Error::Source(_) | dfv_table_arrow_write::Error::Write(_) => QUERY_FAILED,
                    _ => UNSUPPORTED,
                })
            })?
        }
        (Kind::Csv, Values::Text(columns)) => {
            let (dialect, skip_lines, decimal_comma, sha256) =
                csv.ok_or_else(|| refused(UNSUPPORTED))?;
            let src = fs::read(path)
                .map_err(|_| support::refuse(QUERY_FAILED, "The CSV source could not be read."))?;
            if dfv_table_publication::digest(&src) != sha256 {
                return Err(support::refuse(STALE_SOURCE, "The CSV source changed before saving."));
            }
            let layout: Vec<Result<usize, usize>> = calculated
                .names
                .iter()
                .map(|n| match calculated.source.iter().position(|s| s == n) {
                    Some(i) => Ok(Ok(i)),
                    None => calculated.extra.iter().position(|e| e == n).map(Err).ok_or(()),
                })
                .collect::<Result<_, ()>>()
                .map_err(|()| refused(MALFORMED_VALUE))?;
            let header: Vec<&str> = calculated.extra.iter().map(String::as_str).collect();
            let values: Vec<Vec<dfv_table_csv_write::NewValue>> = columns
                .iter()
                .map(|(numeric, column)| {
                    column
                        .iter()
                        .map(|v| match v.as_deref() {
                            None => dfv_table_csv_write::NewValue::Null,
                            Some(text) if *numeric => dfv_table_csv_write::NewValue::Number { text, decimal_comma },
                            Some(text) => dfv_table_csv_write::NewValue::Text(text),
                        })
                        .collect()
                })
                .collect();
            let split = if src.contains(&b'\n') { b'\n' } else { b'\r' };
            let prefix = src
                .split_inclusive(|b| *b == split)
                .take(skip_lines)
                .map(|line| line.len())
                .sum::<usize>();
            let body = dfv_table_csv_write::insert_columns(&src[prefix..], dialect, &layout, &header, &values)
                .map_err(|_| refused(UNSUPPORTED))?;
            let mut out = src[..prefix].to_vec();
            out.extend(body);
            out
        }
        _ => return Err(refused(UNSUPPORTED)),
    };
    match publisher.publish(lock, &bytes, Some(&expected)) {
        Ok(receipt) => Ok(Published::Yes {
            receipt: Some(receipt),
            reconciled: false,
        }),
        Err(e) => support::reconcile(publisher, e),
    }
}

pub(crate) fn call(
    tables: &mut Tables,
    method: &str,
    args: &Map<String, Value>,
    control: &Control,
) -> Result<Value, ErrorBody> {
    call_inner(tables, method, args, control).map_err(|e| {
        if method != "queryMutationOutcome" && e.mutation_outcome.is_none() {
            e.outcome("not-published")
        } else {
            e
        }
    })
}

fn call_inner(
    tables: &mut Tables,
    method: &str,
    args: &Map<String, Value>,
    control: &Control,
) -> Result<Value, ErrorBody> {
    let (publisher, ledger) = storage()?;
    let mutation_id = args.get("mutation_id").and_then(Value::as_str);
    if method == "queryMutationOutcome" {
        let id = mutation_id
            .filter(|v| support::valid_id(v))
            .ok_or_else(|| error(MALFORMED_VALUE, "Invalid mutation id."))?;
        return Ok(ledger.resolve(id, &publisher));
    }
    let (id, revision) = tables.read_session(args)?;
    if counter(args, "expected_revision")? != Some(revision) {
        return Err(error(
            STALE_SOURCE,
            "Saving requires the current source revision.",
        ));
    }
    let engine = tables.engine(&id)?;
    let kind = engine.kind;
    if !writable(kind)
        || !engine.edit_blockers.is_empty()
        || tables.requests.get(&id).is_some_and(|r| r.force_read_only)
    {
        return Err(error(READ_ONLY, "This source is not editable."));
    }
    let identity = tables.sessions.get(&id)?.current.identity.clone();
    if identity.size > MAX_EDIT_BYTES {
        return Err(error(
            RESOURCE_LIMIT,
            "This source exceeds the edit size limit.",
        ));
    }
    let lock = publisher
        .lock(&identity.path)
        .map_err(|_| error(RUNTIME_BUSY, "The source is locked by another writer."))?;
    dfv_table_publication::verify_file(&identity.path, identity.size, &identity.fingerprint)
        .map_err(|_| error(STALE_SOURCE, "The source changed; reopen it before saving."))?;
    control.check().map_err(|e| e.outcome("not-published"))?;
    if method == "setSafeMode" {
        let enabled = args
            .get("enabled")
            .and_then(Value::as_bool)
            .ok_or_else(|| error(MALFORMED_VALUE, "Safe Mode needs an enabled boolean."))?;
        if enabled {
            tables
                .writes
                .get_mut(&id)
                .expect("session state")
                .mode
                .turn_on();
        } else {
            if tables.writes[&id]
                .backup
                .as_ref()
                .is_none_or(|b| !b.intact())
            {
                make_backup(tables, &id, &publisher, &lock)?;
            }
            let backup = tables.writes[&id].backup.clone().expect("created backup");
            tables
                .writes
                .get_mut(&id)
                .expect("session state")
                .mode
                .turn_off(|| Ok(backup))
                .map_err(backup_error)?;
        }
        return Ok(
            json!({"enabled":tables.writes[&id].mode.enabled(),"backup_path":tables.writes[&id].backup.as_ref().map(|b|&b.path)}),
        );
    }
    // Publishing swaps in a new file, which a read-only mode on the old one would not stop.
    if std::fs::metadata(&identity.path).is_ok_and(|m| m.permissions().readonly()) {
        return Err(error(READ_ONLY, "The file is read-only; it was not changed."));
    }
    let mid = mutation_id
        .filter(|v| support::valid_id(v))
        .ok_or_else(|| error(MALFORMED_VALUE, "A save needs a unique mutation id."))?;
    let insert = method == "insertComputedColumns";
    if insert && !matches!(kind, Kind::Csv | Kind::Parquet | Kind::Arrow | Kind::Feather) {
        return Err(error(
            UNSUPPORTED,
            "Calculated columns can be saved into CSV, Parquet, Arrow and Feather files only. The file was not changed.",
        ));
    }
    if (method == "updateCell" || insert) && tables.writes[&id].mode.enabled() {
        return Err(error(
            READ_ONLY,
            "Safe Mode is on; authorize editing first.",
        ));
    }
    let request = if method == "updateCell" {
        Some((
            text(args, "table")?.to_owned(),
            text(args, "column")?.to_owned(),
            support::scalar(
                args.get("new_value")
                    .ok_or_else(|| error(MALFORMED_VALUE, "The edit needs a new value."))?,
            )?,
            row(args)?,
        ))
    } else {
        None
    };
    if let Some((table, _, _, row)) = &request
        && kind != Kind::Xlsx
    {
        let editability = crate::controlled(tables.engine(&id)?, control, || {
            tables
                .engine(&id)
                .map_err(|_| dfv_table_duckdb::Error::SourceChanged)?
                .check_editable_select(&format!(
                    "select * from {}",
                    dfv_table_duckdb::duckdb::quote_ident(table)
                ))
        })?;
        if !editability.editable
            || row.len() != editability.columns.len()
            || editability
                .columns
                .iter()
                .any(|column| !row.iter().any(|(name, _)| name == column))
        {
            return Err(error(
                MALFORMED_VALUE,
                "An edit needs exactly one pre-edit value for every source column.",
            ));
        }
    }
    let columns = if insert {
        let table = text(args, "table")?;
        let engine = tables.engine(&id)?;
        let editability = crate::controlled(engine, control, || {
            engine.check_editable_select(&format!(
                "select * from {}",
                dfv_table_duckdb::duckdb::quote_ident(table)
            ))
        })?;
        if !editability.editable {
            return Err(error(READ_ONLY, "This table of the file cannot be edited."));
        }
        Some(calculated(engine, kind, table, text(args, "sql")?, control)?)
    } else {
        None
    };
    // The CSV dialect the engine reads with; new fields are written in it.
    let csv_dialect = if kind == Kind::Csv && insert {
        let engine = tables.engine(&id)?;
        let (decimal_comma, locale) = csv_locale(engine);
        let (delimiter, quote, _, header, skip) = crate::controlled(engine, control, || {
            sniff(engine, locale).map(|s| (s.0, s.1, s.2, s.3, s.4))
        })?;
        if delimiter.len() != 1 || quote.len() > 1 || skip < 0 || !header {
            return Err(error(
                UNSUPPORTED,
                "Calculated columns can be saved only into a CSV file with a header row and a one-character delimiter.",
            ));
        }
        Some((
            dfv_table_csv_write::Dialect {
                delimiter: delimiter.as_bytes()[0],
                quote: quote.as_bytes().first().copied().unwrap_or(b'"'),
            },
            skip as usize,
            decimal_comma,
        ))
    } else {
        None
    };
    let operation = match method {
        "createBackup" => "createBackup",
        "insertComputedColumns" => "insertComputedColumns",
        _ => "updateCell",
    };
    let xlsx_location = if kind == Kind::Xlsx && method == "updateCell" {
        let location = crate::xlsx::read(tables, "locateXlsxEdit", args, control)?;
        if location.get("target").is_none() {
            return Err(error(QUERY_FAILED, "The worksheet target was unavailable."));
        }
        if !location["target"].is_null()
            && location["sha256"].as_str() != Some(identity.fingerprint.as_str())
        {
            return Err(error(
                STALE_SOURCE,
                "The workbook changed while locating the edited cell.",
            ));
        }
        Some(location)
    } else {
        None
    };
    let csv_location = if kind == Kind::Csv && method == "updateCell" {
        let (table, column, value, row) = request.as_ref().expect("update request");
        csv_target(
            tables.engine(&id)?,
            table,
            column,
            value,
            row,
            &identity.fingerprint,
            control,
        )?
    } else {
        None
    };
    let validation = xlsx_location
        .as_ref()
        .and_then(|location| location.get("validation"));
    if let Some(review) = validation {
        if args.get("validation_confirmation").and_then(Value::as_str) != review["token"].as_str() {
            return Err(error(
                POLICY_REFUSED,
                "This cell has validation rules. Confirm this specific edit before saving.",
            ));
        }
    } else if args.contains_key("validation_confirmation") {
        return Err(error(
            POLICY_REFUSED,
            "The validation confirmation does not apply to this edit.",
        ));
    }
    let (publisher, publication_id) = if method == "createBackup" || kind != Kind::Sqlite {
        let (publisher, id) = publisher
            .reserve()
            .map_err(|_| error(QUERY_FAILED, "A publication id could not be reserved."))?;
        (publisher, Some(id))
    } else {
        (publisher, None)
    };
    let mut template = ReceiptJson {
        operation,
        rows_changed: match (method, &columns) {
            ("updateCell", _) => 1,
            (_, Some(c)) => c.rows,
            _ => 0,
        },
        kind: kind.as_str(),
        path: &identity.path,
        before: (
            identity.size,
            identity.mtime_ns,
            &identity.fingerprint,
            revision,
        ),
        after: None,
        backup_path: tables.writes[&id].backup.as_ref().map(|b| b.path.as_path()),
        receipt: None,
    }
    .value();
    if let Some(review) = validation {
        template["validation_override"] = json!({"confirmed":true,"review_digest":review["token"],
            "rule_ids":review["rules"].as_array().unwrap().iter().map(|r| &r["id"]).collect::<Vec<_>>()});
    }
    ledger.begin(mid, &template, publication_id.as_deref())?;
    let outcome = if method == "createBackup" {
        make_backup(tables, &id, &publisher, &lock)
            .map(|()| Published::Yes {
                receipt: tables.writes[&id]
                    .backup
                    .as_ref()
                    .map(|b| b.receipt.clone()),
                reconciled: false,
            })
            .map_err(Fail::from)
    } else if let Some(calculated) = &columns {
        save_columns(
            &publisher,
            &lock,
            kind,
            calculated,
            csv_dialect.map(|(d, skip, comma)| (d, skip, comma, identity.fingerprint.as_str())),
        )
    } else if (kind == Kind::Csv && csv_location.is_none())
        || xlsx_location
            .as_ref()
            .is_some_and(|v| v["target"].is_null())
    {
        Ok(Published::NoMatch)
    } else {
        let (table, column, value, row) = request.expect("update request");
        save(
            &publisher,
            &lock,
            kind,
            CellEdit {
                table: &table,
                column: &column,
                value: &value,
                row: &row,
            },
            xlsx_location.as_ref().map(|v| &v["target"]),
            validation,
            csv_location.as_ref(),
        )
    };
    let published = match outcome {
        Ok(p) => p,
        Err(f) => {
            ledger.finish(
                mid,
                if f.body.mutation_outcome == Some("not-published") {
                    "not-published"
                } else {
                    "unknown"
                },
                f.receipt_id.as_deref(),
            );
            return Err(f.body);
        }
    };
    let (receipt, reconciled, changed) = match published {
        Published::NoMatch => (None, false, false),
        Published::Yes {
            receipt,
            reconciled,
        } => (receipt, reconciled, method != "createBackup"),
    };
    let rows = match &columns {
        _ if !changed => 0,
        Some(c) => c.rows,
        None => 1,
    };
    let after = if changed {
        support::file_identity(&identity.path).ok()
    } else {
        None
    };
    let mut result = ReceiptJson {
        operation,
        rows_changed: rows,
        kind: kind.as_str(),
        path: &identity.path,
        before: (
            identity.size,
            identity.mtime_ns,
            &identity.fingerprint,
            revision,
        ),
        after,
        backup_path: tables.writes[&id].backup.as_ref().map(|b| b.path.as_path()),
        receipt: receipt.as_ref().map(|r| (r, reconciled)),
    }
    .value();
    if let Some(confirmation) = template.get("validation_override") {
        result["validation_override"] = confirmation.clone();
    }
    if !changed && method == "updateCell" {
        result["outcome"] = json!("no_match");
    }
    if changed {
        // Publication is settled before reopening; a reopen failure never disguises a successful save.
        let previous = tables.sources.remove(&id);
        tables.resources.release_session(&id);
        if let Ok(generation) = tables.sessions.publish(&id) {
            result["source_after"]["revision"] = json!(generation.revision.to_string());
        }
        if let Some(mut request) = tables.requests.get(&id).cloned() {
            // A fresh workbook knows no detected tables: carry the table settings and re-detect the
            // sheets the document had selected from the saved bytes, so their names keep answering
            // (EX-05: never stale rows, never a silent refusal).
            if let Some(previous) = &previous {
                let _ = crate::xlsx::copy_options(&**previous, &mut request.sheets);
            }
            if let Ok(opened) = crate::formats::open(&request, &|| Ok(())) {
                if let Some(previous) = &previous
                    && crate::xlsx::mirror_selected(&*opened.source, &**previous, control).is_err()
                {
                    result["notices"] =
                        json!(["Saved successfully; select the sheet again to list its tables."]);
                }
                tables.sources.insert(id.clone(), opened.source);
            } else {
                result["notices"] =
                    json!(["Saved successfully; reopen the document to continue reading."]);
            }
        }
    }
    ledger.finish_result(mid, &result, receipt.as_ref().map(|r| r.id.as_str()))?;
    Ok(result)
}
