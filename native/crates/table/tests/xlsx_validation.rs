use dfv_table_engine::Tables;
use dfv_table_protocol::{Control, ErrorBody, Lane};
use dfv_table_xlsx_patch::zip::{index_zip, read_member};
use serde_json::{Value, json};

#[path = "../../xlsx/tests/common/mod.rs"]
mod common;

fn call(tables: &mut Tables, method: &str, args: Value) -> Result<Value, ErrorBody> {
    tables.call(method, args.as_object().unwrap(), &Control::unbounded())
}

#[test]
fn consent_is_bound_to_source_cell_value_and_rules_and_survives_receipt_lookup() {
    assert!(std::env::var_os("DFV_TABLE_STATE_DIR").is_some());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("validation.xlsx");
    let sheet = format!(
        r#"{}<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>quantity</t></is></c></row>
      <row r="2"><c r="A2"><v>3</v></c></row><row r="3"><c r="A3"><v>4</v></c></row></sheetData>
      <dataValidations count="1"><dataValidation type="whole" operator="between" sqref="A2:A3"><formula1>1</formula1><formula2>5</formula2></dataValidation></dataValidations></worksheet>"#,
        common::SHEET_OPEN
    );
    let original = common::one_sheet(&sheet, &[("xl/keep.xml", "<keep/>")]);
    std::fs::write(&path, &original).unwrap();
    let mut tables = Tables::default();
    let opened = call(&mut tables, "open", json!({"path":path})).unwrap();
    let session = opened["session"].as_str().unwrap();
    call(
        &mut tables,
        "runQuery",
        json!({"session":session,"sql":"select * from S","prepare_sheet":"S"}),
    )
    .unwrap();
    let args =
        json!({"session":session,"table":"S","column":"A","row_values":{"A":"3"},"new_value":"9"});
    let review = call(&mut tables, "locateXlsxEdit", args.clone()).unwrap();
    assert_eq!(review["validation_checked"], true);
    assert_eq!(review["validation"]["cell"], "A2");
    let mut edit = args.clone();
    edit["expected_revision"] = json!("1");
    call(
        &mut tables,
        "setSafeMode",
        json!({"session":session,"enabled":false,"expected_revision":"1"}),
    )
    .unwrap();
    for (suffix, value, row, confirmation) in [
        ("missing", "9", "3", Value::Null),
        ("forged", "9", "3", json!("0".repeat(64))),
        ("value", "10", "3", review["validation"]["token"].clone()),
        ("cell", "9", "4", review["validation"]["token"].clone()),
    ] {
        edit["mutation_id"] = json!(format!("validation-{}-{suffix}", std::process::id()));
        edit["new_value"] = json!(value);
        edit["row_values"]["A"] = json!(row);
        edit["validation_confirmation"] = confirmation;
        let error = call(&mut tables, "updateCell", edit.clone()).unwrap_err();
        assert_eq!(error.code, "policy_refused");
        assert_eq!(error.mutation_outcome, Some("not-published"));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
    edit["mutation_id"] = json!(format!("validation-{}-confirmed", std::process::id()));
    edit["new_value"] = json!("9");
    edit["row_values"]["A"] = json!("3");
    edit["validation_confirmation"] = review["validation"]["token"].clone();
    let receipt = call(&mut tables, "updateCell", edit.clone()).unwrap();
    assert_eq!(receipt["validation_override"]["confirmed"], true);
    assert_eq!(
        receipt["validation_override"]["review_digest"],
        review["validation"]["token"]
    );
    assert!(!receipt.to_string().contains("formula1"));
    let lookup = call(
        &mut tables,
        "queryMutationOutcome",
        json!({"mutation_id":edit["mutation_id"]}),
    )
    .unwrap();
    assert_eq!(
        lookup["receipt"]["validation_override"],
        receipt["validation_override"]
    );
    let saved = std::fs::read(&path).unwrap();
    let index = index_zip(&saved).unwrap();
    assert_eq!(
        read_member(&index, "xl/keep.xml").unwrap().unwrap(),
        b"<keep/>"
    );
    let xml = String::from_utf8(
        read_member(&index, "xl/worksheets/sheet1.xml")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(xml.contains("<v>9</v>"));
    assert!(xml.contains("<formula2>5</formula2>"));
    edit["mutation_id"] = json!(format!("validation-{}-stale", std::process::id()));
    edit["expected_revision"] = json!("2");
    edit["row_values"]["A"] = json!("9");
    assert_eq!(
        call(&mut tables, "updateCell", edit).unwrap_err().code,
        "policy_refused"
    );
    assert_eq!(std::fs::read(&path).unwrap(), saved);
}
