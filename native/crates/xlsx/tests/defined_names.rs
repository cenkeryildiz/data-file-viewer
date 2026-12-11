use dfv_table_xlsx::budget::WORKBOOK_LIMITS;
use dfv_table_xlsx::xlsx_read::{Package, SheetRef};

mod common;

#[test]
fn defined_names_preserve_absolute_bounds_scope_and_quoted_sheet_names() {
    let workbook = r#"<workbook><definedNames>
      <definedName name="Revenue">'İş ! O''Brien'!$B$2:$C$4</definedName>
      <definedName name="Local" localSheetId="0">$A$1</definedName>
      <definedName name="Entity">'İş ! O&apos;&apos;Brien'!$D$5</definedName>
      <definedName name="Escaped">'İş ! O&apos;Brien'!$D$5</definedName>
      <definedName name="Dynamic">OFFSET(S!$A$1,0,0,2,2)</definedName>
      <definedName name="Relative">S!A1:B2</definedName>
      <definedName name="External">'[other.xlsx]S'!$A$1</definedName>
      <definedName name="Union">S!$A$1,S!$C$1</definedName>
      <definedName name="Reversed">S!$B$2:$A$1</definedName>
      <definedName name="Overflow">S!$A$1:$XFE$1048577</definedName>
      <definedName name="BadScope" localSheetId="9">$A$1</definedName>
      <definedName name="Empty"/>
    </definedNames></workbook>"#;
    let sheets = vec![
        SheetRef {
            name: "S".into(),
            path: "xl/worksheets/sheet1.xml".into(),
        },
        SheetRef {
            name: "İş ! O'Brien".into(),
            path: "xl/worksheets/sheet2.xml".into(),
        },
    ];
    let bytes = common::deflate(&[("xl/workbook.xml", workbook.as_bytes())]);
    let mut package = Package::from_bytes(bytes, WORKBOOK_LIMITS).unwrap();
    let ranges = package.defined_ranges(&sheets).unwrap();
    let first = &ranges[0];
    assert_eq!(first.sheet.as_deref(), Some("İş ! O'Brien"));
    let bounds = first.range.unwrap();
    assert_eq!(
        (bounds.top, bounds.left, bounds.bottom, bounds.right),
        (1, 1, 3, 2)
    );
    assert_eq!(ranges[1].name, "S · Local");
    assert_eq!(ranges[1].range.unwrap().top, 0);
    // A quoted apostrophe must be doubled even when represented by an XML entity.
    assert_eq!(ranges[2].range.unwrap().left, 3);
    assert!(
        ranges[3..]
            .iter()
            .all(|r| r.range.is_none() && r.unavailable.is_some())
    );
}

#[test]
fn malformed_or_nested_defined_names_cannot_become_sql_targets() {
    for body in [
        "<definedName name=\"N\">S!$A$1",
        "<definedName name=\"N\"><unexpected/>S!$A$1</definedName>",
        "<definedName name=\"N\"><definedName name=\"Other\">S!$A$1</definedName></definedName>",
        "<definedName name=\"N\" name=\"Other\">S!$A$1</definedName>",
        "<definedName name=\"N\" localSheetId=\"0\" localSheetId=\"1\">S!$A$1</definedName>",
    ] {
        let workbook = format!("<workbook><definedNames>{body}</definedNames></workbook>");
        let bytes = common::deflate(&[("xl/workbook.xml", workbook.as_bytes())]);
        let mut package = Package::from_bytes(bytes, WORKBOOK_LIMITS).unwrap();
        assert!(package.defined_ranges(&[]).is_err());
    }
}
