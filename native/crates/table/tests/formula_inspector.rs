//! B2: `inspectXlsxFormula` through the production lane on a synthetic workbook; openpyxl (myproject
//! Python) is the independent reader of every stored or translated formula text.
use dfv_table_engine::Tables;
use dfv_table_protocol::{Control, Lane};
use serde_json::{Value, json};
use std::io::Write;
use std::process::Command;
use zip::{ZipWriter, write::SimpleFileOptions};

const MAIN: &str = r#"xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main""#;
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PKG: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

fn workbook() -> Vec<u8> {
    let f = |cell: &str, attrs: &str, text: &str| {
        format!(r#"<c r="{cell}"><f{attrs}>{text}</f><v>1</v></c>"#)
    };
    let data = format!(
        r#"<worksheet {MAIN}><sheetData>
<row r="1"><c r="A1"><v>1</v></c>{}{}</row>
<row r="2"><c r="A2"><v>2</v></c>{}</row>
<row r="3"><c r="A3"><v>3</v></c>{}</row>
<row r="4"><c r="A4"><v>4</v></c>{}</row>
<row r="5">{}<c r="C5" t="e"><f>1/0</f><v>#DIV/0!</v></c></row>
</sheetData></worksheet>"#,
        f("B1", r#" t="shared" ref="B1:B3" si="0""#, "A1*$A$1"),
        f("C1", "", "SUM($A1:A$3)+'Çıktı İşlem'!$B$2"),
        f("B2", r#" t="shared" si="0""#, ""),
        f("B3", r#" t="shared" si="0""#, ""),
        f("B4", r#" t="array" ref="B4:B4""#, "SUM(A1:A3*2)"),
        f("B5", "", "Rates+SUM(Sales[Qty])+INDIRECT(&quot;A1&quot;)+[1]Other!A1"),
    );
    let other = format!(
        r#"<worksheet {MAIN} xmlns:r="{REL}"><sheetData>
<row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Qty</t></is></c></row>
<row r="2"><c r="A2" t="inlineStr"><is><t>x</t></is></c><c r="B2"><v>5</v></c></row>
</sheetData><tableParts count="1"><tablePart r:id="rId1"/></tableParts></worksheet>"#
    );
    let parts = [
        ("[Content_Types].xml", r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/tables/table1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"/></Types>"#.to_owned()),
        ("_rels/.rels", format!(r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#)),
        ("xl/workbook.xml", format!(r#"<workbook {MAIN} xmlns:r="{REL}"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/><sheet name="Çıktı İşlem" sheetId="2" r:id="rId2"/></sheets><definedNames><definedName name="Rates">'Çıktı İşlem'!$B$2:$B$2</definedName></definedNames></workbook>"#)),
        ("xl/_rels/workbook.xml.rels", format!(r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="{REL}/worksheet" Target="worksheets/sheet2.xml"/></Relationships>"#)),
        ("xl/worksheets/sheet1.xml", data),
        ("xl/worksheets/sheet2.xml", other),
        ("xl/worksheets/_rels/sheet2.xml.rels", format!(r#"<Relationships xmlns="{PKG}"><Relationship Id="rId1" Type="{REL}/table" Target="../tables/table1.xml"/></Relationships>"#)),
        ("xl/tables/table1.xml", format!(r#"<table {MAIN} id="1" name="Sales" displayName="Sales" ref="A1:B2"><tableColumns count="2"><tableColumn id="1" name="Item"/><tableColumn id="2" name="Qty"/></tableColumns></table>"#)),
    ];
    let mut zip = ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, text) in parts {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn every_formula_text_matches_openpyxl_and_the_source_is_never_changed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("formulas.xlsx");
    let bytes = workbook();
    std::fs::write(&path, &bytes).unwrap();
    let python = std::env::var("DFV_REF_PYTHON").expect("use myproject Python for independent readback");
    let out = Command::new(python).args(["-I", "-B", "-c", ORACLE]).arg(&path).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let oracle: Value = serde_json::from_slice(&out.stdout).unwrap();
    let oracle = oracle.as_object().unwrap();
    assert_eq!(oracle.len(), 7, "{oracle:?}");

    let mut t = Tables::default();
    let mut call = |method: &str, args: Value| {
        t.call(method, args.as_object().unwrap(), &Control::unbounded()).unwrap_or_else(|e| panic!("{method}: {}", e.message))
    };
    let s = call("open", json!({"path":path}))["session"].clone();
    let mut inspect = |cell: &str| call("inspectXlsxFormula", json!({"session":s,"sheet":"Data","cell":cell}))["formula"].clone();
    for (cell, text) in oracle {
        assert_eq!(inspect(cell)["text"], *text, "{cell}");
    }
    assert_eq!(inspect("A1"), Value::Null, "a value cell");
    let refs = |formula: &Value| {
        formula["precedents"].as_array().unwrap().iter()
            .map(|p| (p["sheet"].as_str().unwrap().to_owned(), p["text"].as_str().unwrap().to_owned()))
            .collect::<Vec<_>>()
    };
    assert_eq!(inspect("B3")["master"], "B1");
    assert_eq!(refs(&inspect("B3")), [("Data".into(), "A3".into()), ("Data".into(), "$A$1".into())]);
    let cross = refs(&inspect("C1"));
    assert!(cross.contains(&("Çıktı İşlem".into(), "$B$2".into())), "{cross:?}");
    let mixed = inspect("B5");
    assert_eq!(mixed["names"][0]["resolved"]["sheet"], "Çıktı İşlem", "{mixed}");
    assert_eq!(mixed["structured"][0]["resolved"]["text"], "B2", "{mixed}");
    assert_eq!(mixed["untraced"].as_array().unwrap().len(), 2, "INDIRECT and the external reference: {mixed}");
    assert_eq!(inspect("C5")["cached"]["text"], "#DIV/0!");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

const ORACLE: &str = r#"
import json, sys, openpyxl
ws = openpyxl.load_workbook(sys.argv[1])["Data"]
text = lambda v: v.text if hasattr(v, "text") else v
print(json.dumps({c.coordinate: text(c.value) for row in ws.iter_rows() for c in row if c.data_type == "f"}))
"#;
