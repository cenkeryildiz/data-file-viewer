//! B3: synthetic cached values, source fencing, encrypted-open privacy and refusal boundaries.
//! BIFF/BIFF12 record builders follow Gridcraft c30fa3f's original test fixtures (MIT OR Apache-2.0).
use dfv_table_engine::{Tables, formats};
use dfv_table_duckdb::{Error, ReadOptions};
use dfv_table_protocol::{Control, ErrorBody, Lane};
use dfv_table_protocol::errors::*;
use gridcraft_core::{CellRef, Value as CellValue};
use gridcraft_model::{Cell, Workbook};
use serde_json::{Value, json};
use std::io::{Cursor, Write};
use std::path::Path;
use zip::{ZipWriter, write::SimpleFileOptions};

fn call(tables: &mut Tables, method: &str, args: Value) -> Result<Value, ErrorBody> {
    tables.call(method, args.as_object().unwrap(), &Control::unbounded())
}
fn package(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in parts {
        zip.start_file(*name, SimpleFileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap().into_inner()
}
fn ods(cells: &str) -> Vec<u8> {
    let content = format!(r#"<office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="Data"><table:table-row>{cells}</table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#);
    package(&[
        ("mimetype", b"application/vnd.oasis.opendocument.spreadsheet"),
        ("content.xml", content.as_bytes()),
        // Required by calamine (and by ODF itself); the viewer's reader does not need it.
        ("META-INF/manifest.xml", br#"<manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/></manifest:manifest>"#),
    ])
}
fn rec(id: u16, payload: &[u8]) -> Vec<u8> {
    [id.to_le_bytes().to_vec(), (payload.len() as u16).to_le_bytes().to_vec(), payload.to_vec()].concat()
}
fn bof(kind: u16) -> Vec<u8> {
    rec(0x0809, &[0x0600u16.to_le_bytes().as_slice(), kind.to_le_bytes().as_slice(), &[0; 12]].concat())
}
fn xls() -> Vec<u8> {
    let bound = |offset: u32| rec(0x0085, &[offset.to_le_bytes().as_slice(), &[0, 0, 4, 0], b"Data"].concat());
    let globals = |offset| [bof(5), bound(offset), rec(0x000a, &[])].concat();
    let number = rec(0x0203, &[&[0; 6], 42.0f64.to_le_bytes().as_slice()].concat());
    let stream = [globals(globals(0).len() as u32), bof(0x0010), number, rec(0x000a, &[])].concat();
    gridcraft_xlsx::testing::compound_file(&[("Workbook", &stream)])
}
fn binary_record(id: u16, payload: &[u8]) -> Vec<u8> {
    let mut result = if id < 128 { vec![id as u8] } else { vec![(id as u8 & 0x7f) | 0x80, (id >> 7) as u8] };
    let mut length = payload.len();
    loop {
        let byte = (length & 0x7f) as u8;
        length >>= 7;
        result.push(if length == 0 { byte } else { byte | 0x80 });
        if length == 0 { break; }
    }
    result.extend(payload);
    result
}
fn wide(text: &str) -> Vec<u8> {
    let units: Vec<_> = text.encode_utf16().collect();
    [((units.len()) as u32).to_le_bytes().to_vec(), units.iter().flat_map(|unit| unit.to_le_bytes()).collect()].concat()
}
fn xlsb(row: u32, column: u32) -> Vec<u8> {
    let mut sheet_info = vec![0; 4];
    sheet_info.extend(1u32.to_le_bytes());
    sheet_info.extend(wide("one"));
    sheet_info.extend(wide("Data"));
    let book = [binary_record(131, &[]), binary_record(143, &[]), binary_record(156, &sheet_info), binary_record(144, &[]), binary_record(132, &[])].concat();
    let row_data = [row.to_le_bytes().to_vec(), vec![0; 13]].concat();
    let cell = [column.to_le_bytes().to_vec(), vec![0; 4], 42.0f64.to_le_bytes().to_vec()].concat();
    let sheet = [binary_record(129, &[]), binary_record(148, &[row, row, column, column].map(u32::to_le_bytes).concat()), binary_record(145, &[]), binary_record(0, &row_data), binary_record(5, &cell), binary_record(146, &[]), binary_record(130, &[])].concat();
    package(&[
        ("[Content_Types].xml", br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/xl/workbook.bin" ContentType="application/vnd.ms-excel.sheet.binary.macroEnabled.main"/><Override PartName="/xl/worksheets/sheet1.bin" ContentType="application/vnd.ms-excel.worksheet"/></Types>"#),
        ("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="root" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.bin"/></Relationships>"#),
        ("xl/workbook.bin", &book),
        ("xl/_rels/workbook.bin.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="one" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.bin"/></Relationships>"#),
        ("xl/worksheets/sheet1.bin", &sheet),
    ])
}
fn saved_xlsx() -> Vec<u8> {
    let mut book = Workbook::new();
    book.sheet_mut(0).unwrap().cells.set(CellRef::new(0, 0), Cell::value(CellValue::Number(42.0)));
    gridcraft_xlsx::write_xlsx(&book).unwrap()
}
fn assert_values_only(path: &Path, bytes: &[u8], kind: &str, table: &str) {
    std::fs::write(path, bytes).unwrap();
    let mut tables = Tables::default();
    let opened = call(&mut tables, "open", json!({"path":path})).unwrap();
    assert_eq!(opened["file_kind"], kind);
    assert_eq!(opened["read_only"], true);
    assert_eq!(opened["worksheets"], json!([]));
    let query = format!("select A from \"{table}\"");
    let rows = call(&mut tables, "runQuery", json!({"session":opened["session"],"sql":query})).unwrap();
    assert_eq!(rows["rows"], json!([["42"]]));
    let eligibility = call(&mut tables, "checkEditableSelect", json!({"session":opened["session"],"sql":query})).unwrap();
    assert_eq!(eligibility["editable"], false);
    for method in ["updateCell", "createBackup", "setSafeMode"] {
        assert_eq!(call(&mut tables, method, json!({"session":opened["session"],"expected_revision":"1","enabled":false})).unwrap_err().code, READ_ONLY);
    }
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    std::fs::write(path, b"changed source").unwrap();
    assert_eq!(call(&mut tables, "runQuery", json!({"session":opened["session"],"sql":query})).unwrap_err().code, STALE_SOURCE);
}
#[test]
fn new_formats_expose_saved_values_and_refuse_edits_without_changing_sources() {
    let dir = tempfile::tempdir().unwrap();
    for (kind, bytes) in [
        ("xls", xls()),
        ("xlsb", xlsb(0, 0)),
        ("ods", ods(r#"<table:table-cell office:value-type="float" office:value="42"><text:p>42</text:p></table:table-cell>"#)),
    ] {
        assert_values_only(&dir.path().join(format!("data.{kind}")), &bytes, kind, "Data");
    }
}
#[test]
fn encrypted_open_prompts_rejects_wrong_password_and_never_persists_a_credential_or_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("locked.xlsx");
    let bytes = gridcraft_xlsx::testing::encrypt_workbook(&saved_xlsx(), "synthetic-test-password");
    std::fs::write(&path, &bytes).unwrap();
    let mut tables = Tables::default();
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, PASSWORD_REQUIRED);
    let error = call(&mut tables, "open", json!({"path":path,"password":"incorrect-synthetic-password"})).unwrap_err();
    assert_eq!(error.code, WRONG_PASSWORD);
    assert!(!error.message.contains("incorrect-synthetic-password"));
    let opened = call(&mut tables, "open", json!({"path":path,"password":"synthetic-test-password"})).unwrap();
    assert_eq!(opened["read_only"], true);
    assert!(opened["open_warnings"].as_array().unwrap().iter().any(|warning| warning.as_str().unwrap().contains("integrity is not checked")));
    let rows = call(&mut tables, "runQuery", json!({"session":opened["session"],"sql":"select A from Sheet1"})).unwrap();
    assert_eq!(rows["rows"], json!([["42"]]));
    for method in ["updateCell", "createBackup", "setSafeMode"] {
        assert_eq!(call(&mut tables, method, json!({"session":opened["session"],"expected_revision":"1","enabled":false})).unwrap_err().code, READ_ONLY);
    }
    call(&mut tables, "close", json!({"session":opened["session"]})).unwrap();
    assert_eq!(call(&mut tables, "open", json!({
        "path":path,
        "password":"synthetic-test-password",
        "backup_path":dir.path().join("untrusted-backup.xlsx"),
    })).unwrap_err().code, READ_ONLY);
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, PASSWORD_REQUIRED);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
#[test]
fn standard_xlsx_and_agile_xlsb_open_as_read_only_saved_values() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = [
        ("xlsx", "Sheet1", gridcraft_xlsx::testing::encrypt_workbook_standard(&saved_xlsx(), "synthetic-test-password")),
        ("xlsb", "Data", gridcraft_xlsx::testing::encrypt_workbook(&xlsb(0, 0), "synthetic-test-password")),
    ];
    for (kind, table, bytes) in fixtures {
        let path = dir.path().join(format!("locked.{kind}"));
        std::fs::write(&path, &bytes).unwrap();
        let mut tables = Tables::default();
        let opened = call(&mut tables, "open", json!({"path":path,"password":"synthetic-test-password"})).unwrap();
        assert_eq!(opened["file_kind"], kind);
        assert_eq!(opened["read_only"], true);
        assert_eq!(opened["read_only_by_format"], true);
        let rows = call(&mut tables, "runQuery", json!({"session":opened["session"],"sql":format!("select A from \"{table}\"")})).unwrap();
        assert_eq!(rows["rows"], json!([["42"]]));
        call(&mut tables, "close", json!({"session":opened["session"]})).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}
#[test]
fn unsupported_encryption_is_refused_before_requesting_a_password() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsupported.xlsx");
    let bytes = gridcraft_xlsx::testing::compound_file(&[
        ("EncryptionInfo", &[4, 0, 3, 0]),
        ("EncryptedPackage", &[0; 8]),
    ]);
    std::fs::write(&path, &bytes).unwrap();
    let mut tables = Tables::default();
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, UNSUPPORTED);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}
#[test]
fn malformed_oversized_sparse_and_cancelled_inputs_refuse_without_reading_or_writing_values() {
    let dir = tempfile::tempdir().unwrap();
    let mut tables = Tables::default();
    for kind in ["xls", "xlsb", "ods"] {
        let path = dir.path().join(format!("bad.{kind}"));
        std::fs::write(&path, b"not a workbook").unwrap();
        assert!(call(&mut tables, "open", json!({"path":path})).is_err());
    }
    let path = dir.path().join("huge.xlsb");
    std::fs::File::create(&path).unwrap().set_len(257 << 20).unwrap();
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, RESOURCE_LIMIT);
    std::fs::write(&path, xlsb(1_048_575, 16_383)).unwrap();
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, RESOURCE_LIMIT);
    let request = formats::OpenRequest {
        path,
        force_kind: None,
        force_read_only: false,
        options: ReadOptions::default(),
        sibling_path: None,
        sheets: Default::default(),
    };
    assert!(matches!(formats::open(&request, &|| Err(Error::Interrupted)), Err(Error::Interrupted)));
    for password in [json!(12), json!("x".repeat(1025))] {
        assert_eq!(call(&mut tables, "open", json!({"path":request.path,"password":password})).unwrap_err().code, MALFORMED_VALUE);
    }
}
#[test]
fn unsupported_ods_formula_fallback_refuses_instead_of_serving_coerced_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unsupported.ods");
    let bytes = ods(r#"<table:table-cell table:formula="of:=UNKNOWN()"><text:p>fallback</text:p></table:table-cell>"#);
    std::fs::write(&path, &bytes).unwrap();
    let mut tables = Tables::default();
    assert_eq!(call(&mut tables, "open", json!({"path":path})).unwrap_err().code, UNSUPPORTED);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}
/// The same files read by calamine (fastexcel, myproject Python), which shares no code with this worker.
#[test]
fn new_format_values_match_an_independent_reader() {
    let python = std::env::var("DFV_REF_PYTHON").expect("use myproject Python for independent readback");
    let dir = tempfile::tempdir().unwrap();
    for (kind, bytes) in [
        ("xls", xls()),
        ("xlsb", xlsb(2, 3)),
        ("ods", ods(r#"<table:table-cell office:value-type="string"><text:p>İstanbul &amp; Çeşme</text:p></table:table-cell><table:table-cell/><table:table-cell office:value-type="float" office:value="-1234.5"><text:p>-1.234,5</text:p></table:table-cell>"#)),
    ] {
        let path = dir.path().join(format!("data.{kind}"));
        std::fs::write(&path, &bytes).unwrap();
        let out = std::process::Command::new(&python).args(["-I", "-B", "-c", CALAMINE]).arg(&path).output().unwrap();
        assert!(out.status.success(), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        let oracle: Value = serde_json::from_slice(&out.stdout).unwrap();
        let mut tables = Tables::default();
        let opened = call(&mut tables, "open", json!({"path":path})).unwrap();
        let got = call(&mut tables, "runQuery", json!({"session":opened["session"],"sql":"select * from \"Data\""})).unwrap();
        // calamine starts at the first used cell; the viewer keeps the sheet's own rows and columns.
        let used: Vec<Value> = got["rows"].as_array().unwrap().iter().flat_map(|r| r.as_array().unwrap().clone()).filter(|v| !v.is_null()).collect();
        assert_eq!(json!(used), oracle, "{kind}: {}", got["rows"]);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}
const CALAMINE: &str = r#"
import json, sys, fastexcel
table = fastexcel.read_excel(sys.argv[1]).load_sheet("Data", header_row=None).to_arrow()
cell = lambda v: str(int(v)) if isinstance(v, float) and v.is_integer() else str(v)
print(json.dumps([cell(v) for row in table.to_pylist() for v in row.values() if v is not None]))
"#;
/// The readers drop the cached results next to an array formula: refused, never shown as empty cells.
#[test]
fn array_results_the_readers_drop_refuse_the_import() {
    let dir = tempfile::tempdir().unwrap();
    let cell = |row: u16| {
        let expression = [&[0x01][..], &[0; 4]].concat();
        let head = [row.to_le_bytes().as_slice(), &[0; 4], 5.0f64.to_le_bytes().as_slice(), &[0; 6], 5u16.to_le_bytes().as_slice()].concat();
        rec(0x0006, &[head, expression].concat())
    };
    let array = rec(0x0221, &[&[0, 0, 1, 0, 0, 0][..], &[0; 6], &[3, 0], &[0x1e, 5, 0]].concat());
    let bound = |offset: u32| rec(0x0085, &[offset.to_le_bytes().as_slice(), &[0, 0, 4, 0], b"Data"].concat());
    let globals = |offset| [bof(5), bound(offset), rec(0x000a, &[])].concat();
    let stream = [globals(globals(0).len() as u32), bof(0x0010), cell(0), array, cell(1), rec(0x000a, &[])].concat();
    let legacy = gridcraft_xlsx::testing::compound_file(&[("Workbook", &stream)]);
    let sheet = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1"><f t="array" ref="A1:A2">B1:B2*2</f><v>2</v></c></row><row r="2"><c r="A2"><v>4</v></c></row></sheetData></worksheet>"#;
    let plain = package(&[
        ("[Content_Types].xml", br#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#),
        ("_rels/.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
        ("xl/workbook.xml", br#"<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="r1"/></sheets></workbook>"#),
        ("xl/_rels/workbook.xml.rels", br#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
        ("xl/worksheets/sheet1.xml", sheet),
    ]);
    for (kind, bytes) in [
        ("xls", legacy),
        ("xlsx", gridcraft_xlsx::testing::encrypt_workbook(&plain, "synthetic-test-password")),
    ] {
        let path = dir.path().join(format!("array.{kind}"));
        std::fs::write(&path, &bytes).unwrap();
        let mut tables = Tables::default();
        let answer = call(&mut tables, "open", json!({"path":path,"password":"synthetic-test-password"}));
        assert_eq!(answer.unwrap_err().code, UNSUPPORTED, "{kind}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}
