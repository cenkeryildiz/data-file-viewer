use dfv_table_xlsx::validation::for_cell;

#[test]
fn review_matches_disjoint_absolute_ranges_and_preserves_rule_text_without_calculation() {
    let xml = br#"<worksheet><dataValidations count="2">
        <dataValidation type="whole" operator="between" sqref="$A$2:$A$4 C2" error="Use 1 &amp; 5">
          <formula1>1</formula1><formula2><![CDATA[5]]></formula2>
        </dataValidation><dataValidation type="custom" sqref="B2"><formula1>A2&gt;0</formula1></dataValidation>
        </dataValidations></worksheet>"#;
    let a = for_cell(xml, "A2").unwrap();
    assert_eq!(a.len(), 1);
    assert!(a[0].description.contains("Use 1 & 5"));
    assert!(a[0].description.contains("formula2: 5"));
    assert_eq!(a, for_cell(xml, "C2").unwrap());
    assert!(for_cell(xml, "A1").unwrap().is_empty());
    let b = for_cell(xml, "B2").unwrap();
    assert!(b[0].description.contains("A2>0"));
    assert_ne!(a[0].id, b[0].id);
}

#[test]
fn unknown_coverage_malformed_rules_and_excessive_reviews_are_refused() {
    for rule in [
        "<dataValidation type='list'/>",
        "<dataValidation sqref='A0'/>",
        "<dataValidation sqref='A3:A2'/>",
        "<dataValidation sqref='XFE1'/>",
        "<dataValidation sqref='A1048577'/>",
        "<dataValidation sqref='A2' sqref='B2'/>",
        "<x:dataValidation xmlns:x='urn:extension'><x:sqref>A2</x:sqref></x:dataValidation>",
        "<dataValidation sqref='A2'><formula1><nested/></formula1></dataValidation>",
        "<dataValidation sqref='A2'>unknown content</dataValidation>",
        "<dataValidation sqref='A2'><formula1>1</dataValidation>",
    ] {
        let xml = format!("<worksheet>{rule}</worksheet>");
        assert_eq!(
            for_cell(xml.as_bytes(), "A2").unwrap_err().code,
            "validation_unsupported"
        );
    }
    let xml = format!(
        "<worksheet>{}</worksheet>",
        "<dataValidation sqref='A2'/>".repeat(129)
    );
    assert!(for_cell(xml.as_bytes(), "A2").is_err());
}
