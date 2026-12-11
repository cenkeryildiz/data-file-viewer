//! B2 formula inspector: what one formula cell stores and which cells it reads. Read-only: nothing is
//! recalculated, written or marked dirty. Parsing reuses the vendored, unmodified Gridcraft formula crate
//! (`native/vendor/gridcraft/PROVENANCE.md`); this module only maps its references onto the workbook.

use dfv_table_xlsx::xlsx_read::{
    CellRange, DeclaredTable, DefinedRange, Formula, Value as XValue, XlCell, column_letters,
    parse_cell_ref,
};
use gridcraft_formula::adjust::shift_relative;
use gridcraft_formula::{Expr, RefKind, Reference, SheetSel, StructItem, StructRef, parse, print};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Most precedents (and untraceable parts) reported for one formula; the rest are counted.
pub const MAX_PARTS: usize = 1_000;
const LAST_ROW: u32 = 1_048_576;
const LAST_COL: u32 = 16_384;

/// Functions whose target is computed at run time, so no static precedent exists.
const DYNAMIC: [&str; 2] = ["INDIRECT", "OFFSET"];

/// The workbook facts an inspection needs, all already read and bounded by the caller.
pub struct Context<'a> {
    /// The inspected sheet's name, exactly as the workbook declares it.
    pub sheet: &'a str,
    /// Every worksheet name in workbook order.
    pub sheets: &'a [String],
    /// Formula cells of the inspected sheet by (row0, col0).
    pub formulas: &'a BTreeMap<(u32, u32), XlCell>,
    /// Defined names keyed by lowercase SQL name (`name` or `Sheet · name` for sheet scope).
    pub names: &'a std::collections::HashMap<String, DefinedRange>,
    /// Declared tables with the sheet that owns each.
    pub tables: &'a [(String, DeclaredTable)],
}

/// `formula: null` for a value cell (so the grid keeps double-click = edit).
pub fn inspect(ctx: &Context<'_>, cell: &str) -> Result<Value, String> {
    let (row, col) =
        parse_cell_ref(cell).ok_or_else(|| format!("\"{cell}\" is not a cell address."))?;
    let Some((text, kind, master, cached)) = stored(ctx, row, col) else {
        return Ok(json!({"sheet": ctx.sheet, "cell": cell, "formula": Value::Null}));
    };
    let mut out = Parts::default();
    let parse_error = match &text {
        Err(reason) => Some(reason.clone()),
        Ok(t) => match parse(&quote_external(t)) {
            Ok(expr) => {
                collect(ctx, &expr, &mut out);
                None
            }
            Err(e) => Some(format!(
                "The formula could not be read for tracing ({}).",
                e.msg
            )),
        },
    };
    let display = match &text {
        Ok(t) => format!("={}", t.strip_prefix('=').unwrap_or(t)),
        Err(_) => String::new(),
    };
    Ok(json!({
        "sheet": ctx.sheet,
        "cell": cell,
        "formula": {
            "text": display,
            "kind": kind,
            "master": master,
            "cached": cached,
            "parse_error": parse_error,
            "precedents": out.precedents,
            "names": out.names,
            "structured": out.structured,
            "untraced": out.untraced,
            "omitted": out.omitted,
        }
    }))
}

type Stored = (Result<String, String>, &'static str, Option<String>, Value);

/// The formula text shown for a cell: its own, a shared master translated to it, or an array master.
fn stored(ctx: &Context<'_>, row: u32, col: u32) -> Option<Stored> {
    let here = ctx.formulas.get(&(row, col));
    let cached = here.map_or(Value::Null, |c| cached(&c.value));
    if let Some(cell) = here
        && let Some(f) = &cell.formula
    {
        if !f.text.is_empty() {
            let kind = match f.kind.as_deref() {
                Some("shared") => "shared",
                Some("array") => "array",
                Some("dataTable") => "data_table",
                _ => "normal",
            };
            return Some((Ok(f.text.clone()), kind, None, cached));
        }
        if let Some(si) = f.shared_index {
            // A shared child stores only its index; the master is the cell with that index and the text.
            let master = ctx.formulas.iter().find(|(_, c)| {
                c.formula
                    .as_ref()
                    .is_some_and(|m| m.shared_index == Some(si) && !m.text.is_empty())
            });
            return Some(match master {
                Some((&(mr, mc), m)) => {
                    let text = translate(
                        &m.formula.as_ref().unwrap().text,
                        row as i64 - mr as i64,
                        col as i64 - mc as i64,
                    );
                    (text, "shared", Some(a1(mr, mc)), cached)
                }
                None => (
                    Err(
                        "This cell shares a formula whose master cell is not in the worksheet."
                            .into(),
                    ),
                    "shared",
                    None,
                    cached,
                ),
            });
        }
    }
    // A cell inside an array formula's range carries no `<f>`; its formula is the master's, unshifted.
    let (&(mr, mc), m) = ctx.formulas.iter().find(|(at, c)| {
        **at != (row, col)
            && c.formula
                .as_ref()
                .is_some_and(|f| f.kind.as_deref() == Some("array") && covers(f, row, col))
    })?;
    let f = m.formula.as_ref()?;
    Some((Ok(f.text.clone()), "array", Some(a1(mr, mc)), cached))
}

fn covers(f: &Formula, row: u32, col: u32) -> bool {
    let Some(range) = &f.range else { return false };
    let (first, last) = range.split_once(':').unwrap_or((range, range));
    match (parse_cell_ref(first), parse_cell_ref(last)) {
        (Some((t, l)), Some((b, r))) => (t..=b).contains(&row) && (l..=r).contains(&col),
        _ => false,
    }
}

/// Files store another workbook's sheet unquoted (`[1]Rates!A1`); the parser only reads it quoted.
fn quote_external(text: &str) -> String {
    let (mut out, mut quote, mut before) = (String::with_capacity(text.len()), None, ' ');
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let inside = quote.is_some() || before.is_alphanumeric() || matches!(before, '_' | '.' | ']' | '[');
        if c == '['
            && !inside
            && let Some((name, after)) = rest.split_once('!')
            && let Some((book, sheet)) = name[1..].split_once(']')
            && !book.is_empty()
            && book.bytes().all(|b| b.is_ascii_digit())
            && !sheet.is_empty()
            && sheet.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
        {
            out.push_str(&format!("'{name}'!"));
            (rest, before) = (after, '!');
            continue;
        }
        match quote {
            Some(q) if q == c => quote = None,
            None if matches!(c, '"' | '\'') => quote = Some(c),
            _ => {}
        }
        out.push(c);
        (rest, before) = (&rest[c.len_utf8()..], c);
    }
    out
}

fn translate(master: &str, dr: i64, dc: i64) -> Result<String, String> {
    let expr = parse(&quote_external(master)).map_err(|e| {
        format!(
            "The shared formula could not be translated to this cell ({}).",
            e.msg
        )
    })?;
    Ok(print(&shift_relative(expr, dr, dc)))
}

fn cached(v: &XValue) -> Value {
    match v {
        XValue::Text(t) => json!({"type": "text", "text": t}),
        XValue::Number(n) => json!({"type": "number", "text": n}),
        XValue::Bool(b) => json!({"type": "boolean", "text": if *b { "TRUE" } else { "FALSE" }}),
        XValue::Error(e) => json!({"type": "error", "text": e}),
    }
}

#[derive(Default)]
struct Parts {
    precedents: Vec<Value>,
    names: Vec<Value>,
    structured: Vec<Value>,
    untraced: Vec<Value>,
    omitted: usize,
}

impl Parts {
    fn push(&mut self, list: fn(&mut Parts) -> &mut Vec<Value>, v: Value) {
        let total =
            self.precedents.len() + self.names.len() + self.structured.len() + self.untraced.len();
        if total >= MAX_PARTS {
            self.omitted += 1;
        } else if !list(self).contains(&v) {
            list(self).push(v);
        }
    }
}

fn collect(ctx: &Context<'_>, expr: &Expr, out: &mut Parts) {
    expr.walk(&mut |e| match e {
        Expr::Ref(r) => reference(ctx, r, out),
        Expr::Name(n) => name(ctx, n, out),
        Expr::Struct(s) => structured(ctx, s, out),
        Expr::Call(f, _) if DYNAMIC.contains(&f.as_str()) => out.push(
            |p| &mut p.untraced,
            json!({"text": print(e), "reason": format!("{f} computes its target when Excel recalculates, so it has no fixed precedent.")}),
        ),
        _ => {}
    });
}

fn reference(ctx: &Context<'_>, r: &Reference, out: &mut Parts) {
    let sheet = match &r.sheet {
        SheetSel::Current => ctx.sheet.to_owned(),
        SheetSel::Named(name) => {
            match ctx.sheets.iter().find(|s| s.eq_ignore_ascii_case(name)) {
                Some(s) => s.clone(),
                None => {
                    let reason = if name.starts_with('[') {
                        "This reference points into another workbook."
                    } else {
                        "No worksheet of this name exists in the workbook."
                    };
                    return out.push(|p| &mut p.untraced, json!({"text": format!("{name}!{}", range_text(&r.kind)), "reason": reason}));
                }
            }
        }
        SheetSel::Span(a, b) => {
            return out.push(
                |p| &mut p.untraced,
                json!({"text": format!("{a}:{b}!{}", range_text(&r.kind)), "reason": "A reference spanning several worksheets is listed, not highlighted."}),
            );
        }
    };
    let rect = match r.kind {
        RefKind::Cell(a) => CellRange {
            top: a.row,
            left: a.col,
            bottom: a.row,
            right: a.col,
        },
        RefKind::Range(a, b) => CellRange {
            top: a.row.min(b.row),
            left: a.col.min(b.col),
            bottom: a.row.max(b.row),
            right: a.col.max(b.col),
        },
        RefKind::Rows(r0, _, r1, _) => CellRange {
            top: r0.min(r1),
            left: 0,
            bottom: r0.max(r1),
            right: LAST_COL - 1,
        },
        RefKind::Cols(c0, _, c1, _) => CellRange {
            top: 0,
            left: c0.min(c1),
            bottom: LAST_ROW - 1,
            right: c0.max(c1),
        },
    };
    let kind = match r.kind {
        RefKind::Cell(_) => "cell",
        RefKind::Range(..) => "range",
        RefKind::Rows(..) => "rows",
        RefKind::Cols(..) => "columns",
    };
    out.push(
        |p| &mut p.precedents,
        region(ctx, &sheet, kind, range_text(&r.kind), &rect),
    );
}

fn region(ctx: &Context<'_>, sheet: &str, kind: &str, text: String, r: &CellRange) -> Value {
    json!({
        "kind": kind,
        "sheet": sheet,
        "same_sheet": sheet == ctx.sheet,
        "text": text,
        // 1-based, inclusive, as the grid addresses rows and columns.
        "top": r.top + 1, "left": r.left + 1, "bottom": r.bottom + 1, "right": r.right + 1,
    })
}

fn name(ctx: &Context<'_>, n: &str, out: &mut Parts) {
    let scoped = format!("{} · {n}", ctx.sheet).to_lowercase();
    let found = ctx
        .names
        .get(&scoped)
        .or_else(|| ctx.names.get(&n.to_lowercase()));
    if let Some(d) = found {
        let entry = match (&d.sheet, &d.range, d.unavailable) {
            (Some(sheet), Some(r), None) => {
                json!({"name": n, "resolved": region(ctx, sheet, "range", rect_text(r), r)})
            }
            (_, _, reason) => json!({"name": n, "resolved": Value::Null,
                "reason": reason.unwrap_or("The name does not refer to one fixed worksheet range.")}),
        };
        return out.push(|p| &mut p.names, entry);
    }
    if let Some((sheet, t)) = ctx
        .tables
        .iter()
        .find(|(_, t)| t.name.eq_ignore_ascii_case(n))
    {
        let data = data_rows(t);
        return out.push(
            |p| &mut p.names,
            json!({"name": n, "resolved": region(ctx, sheet, "range", rect_text(&data), &data)}),
        );
    }
    out.push(
        |p| &mut p.names,
        json!({"name": n, "resolved": Value::Null,
            "reason": "Not a fixed defined name or table of this workbook (it may be dynamic, external, or a LET/LAMBDA parameter)."}),
    );
}

fn structured(ctx: &Context<'_>, s: &StructRef, out: &mut Parts) {
    let text = gridcraft_formula::printer::struct_ref(s);
    let owner = if s.table.is_empty() {
        // `[@Col]` inside a table refers to the table that holds the formula; it is resolved by name only.
        None
    } else {
        ctx.tables
            .iter()
            .find(|(_, t)| t.name.eq_ignore_ascii_case(&s.table))
    };
    let Some((sheet, t)) = owner else {
        return out.push(
            |p| &mut p.structured,
            json!({"text": text, "resolved": Value::Null,
            "reason": "The table this reference names is not declared in the workbook."}),
        );
    };
    if s.specifiers.contains(&StructItem::ThisRow) {
        return out.push(|p| &mut p.structured, json!({"text": text, "resolved": Value::Null,
            "reason": "A this-row reference depends on the row it is used in and is listed, not highlighted."}));
    }
    let mut r = if s.specifiers.contains(&StructItem::All) {
        t.range
    } else {
        let headers = s.specifiers.contains(&StructItem::Headers);
        let totals = s.specifiers.contains(&StructItem::Totals);
        let data = s.specifiers.is_empty() || s.specifiers.contains(&StructItem::Data);
        let body = data_rows(t);
        let top = if headers && t.header {
            t.range.top
        } else {
            body.top
        };
        let bottom = if totals && t.totals {
            t.range.bottom
        } else {
            body.bottom
        };
        if (headers && !t.header && !data) || (totals && !t.totals && !data) || top > bottom {
            return out.push(
                |p| &mut p.structured,
                json!({"text": text, "resolved": Value::Null,
                "reason": "The table has no such row section."}),
            );
        }
        CellRange {
            top,
            bottom,
            ..t.range
        }
    };
    if let Some(start) = &s.col_start {
        let at = |c: &str| t.columns.iter().position(|n| n.eq_ignore_ascii_case(c));
        let end = s.col_end.as_deref().unwrap_or(start);
        match (at(start), at(end)) {
            (Some(a), Some(b)) => {
                r.left = t.range.left + a.min(b) as u32;
                r.right = t.range.left + a.max(b) as u32;
            }
            _ => {
                return out.push(
                    |p| &mut p.structured,
                    json!({"text": text, "resolved": Value::Null,
                    "reason": "The column this reference names is not in the table."}),
                );
            }
        }
    }
    out.push(
        |p| &mut p.structured,
        json!({"text": text, "resolved": region(ctx, sheet, "range", rect_text(&r), &r)}),
    );
}

fn data_rows(t: &DeclaredTable) -> CellRange {
    let top = t.range.top + u32::from(t.header);
    let bottom = t.range.bottom.saturating_sub(u32::from(t.totals));
    CellRange {
        top,
        bottom: bottom.max(top),
        ..t.range
    }
}

fn a1(row: u32, col: u32) -> String {
    format!("{}{}", column_letters(col), row + 1)
}

fn rect_text(r: &CellRange) -> String {
    let (a, b) = (a1(r.top, r.left), a1(r.bottom, r.right));
    if a == b { a } else { format!("{a}:{b}") }
}

fn range_text(k: &RefKind) -> String {
    let anchor = |row: u32, col: u32, ra: bool, ca: bool| {
        format!(
            "{}{}{}{}",
            if ca { "$" } else { "" },
            column_letters(col),
            if ra { "$" } else { "" },
            row + 1
        )
    };
    match *k {
        RefKind::Cell(a) => anchor(a.row, a.col, a.row_abs, a.col_abs),
        RefKind::Range(a, b) => format!(
            "{}:{}",
            anchor(a.row, a.col, a.row_abs, a.col_abs),
            anchor(b.row, b.col, b.row_abs, b.col_abs)
        ),
        RefKind::Rows(r0, a0, r1, a1_) => {
            format!(
                "{}{}:{}{}",
                if a0 { "$" } else { "" },
                r0 + 1,
                if a1_ { "$" } else { "" },
                r1 + 1
            )
        }
        RefKind::Cols(c0, a0, c1, a1_) => format!(
            "{}{}:{}{}",
            if a0 { "$" } else { "" },
            column_letters(c0),
            if a1_ { "$" } else { "" },
            column_letters(c1)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn f(text: &str, si: Option<u32>, kind: Option<&str>, range: Option<&str>) -> XlCell {
        XlCell {
            value: XValue::Number("3".into()),
            formula: Some(Formula {
                text: text.into(),
                shared_index: si,
                kind: kind.map(Into::into),
                range: range.map(Into::into),
            }),
            style: 0,
        }
    }

    fn run(cells: &[((u32, u32), XlCell)], cell: &str) -> Value {
        let formulas: BTreeMap<_, _> = cells.iter().cloned().collect();
        let sheets = vec!["Data".to_owned(), "Other Sheet".to_owned()];
        let names = HashMap::from([(
            "rates".to_owned(),
            DefinedRange {
                name: "Rates".into(),
                sheet: Some("Other Sheet".into()),
                range: Some(CellRange {
                    top: 0,
                    left: 0,
                    bottom: 4,
                    right: 0,
                }),
                unavailable: None,
            },
        )]);
        let tables = vec![(
            "Data".to_owned(),
            DeclaredTable {
                name: "Sales".into(),
                range: CellRange {
                    top: 9,
                    left: 1,
                    bottom: 20,
                    right: 3,
                },
                header: true,
                totals: true,
                columns: vec!["Item".into(), "Qty".into(), "Price".into()],
            },
        )];
        let ctx = Context {
            sheet: "Data",
            sheets: &sheets,
            formulas: &formulas,
            names: &names,
            tables: &tables,
        };
        inspect(&ctx, cell).unwrap()
    }

    #[test]
    fn value_cell_has_no_formula() {
        assert_eq!(run(&[], "A1")["formula"], Value::Null);
    }

    #[test]
    fn precedents_names_tables_and_dynamic_parts() {
        let v = run(
            &[(
                (0, 4),
                f(
                    "SUM(A1:A5)*Rates+'Other Sheet'!$B$2+SUM(Sales[Qty])+INDIRECT(\"A1\")+Missing",
                    None,
                    None,
                    None,
                ),
            )],
            "E1",
        );
        let fm = &v["formula"];
        assert_eq!(
            fm["text"],
            "=SUM(A1:A5)*Rates+'Other Sheet'!$B$2+SUM(Sales[Qty])+INDIRECT(\"A1\")+Missing"
        );
        assert_eq!(fm["cached"]["text"], "3");
        let p = fm["precedents"].as_array().unwrap();
        assert!(
            p.iter()
                .any(|r| r["text"] == "A1:A5" && r["same_sheet"] == true && r["bottom"] == 5)
        );
        assert!(p.iter().any(|r| r["sheet"] == "Other Sheet"
            && r["same_sheet"] == false
            && r["text"] == "$B$2"));
        assert_eq!(fm["names"][0]["resolved"]["text"], "A1:A5");
        assert!(
            fm["names"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n["name"] == "Missing" && n["resolved"].is_null())
        );
        // Qty is the second column; data rows exclude the header and totals rows.
        assert_eq!(fm["structured"][0]["resolved"]["text"], "C11:C20");
        assert!(
            fm["untraced"][0]["reason"]
                .as_str()
                .unwrap()
                .starts_with("INDIRECT")
        );
    }

    #[test]
    fn shared_child_shows_master_translated() {
        let v = run(
            &[
                ((1, 2), f("A2*B2", Some(0), Some("shared"), Some("C2:C4"))),
                ((3, 2), f("", Some(0), Some("shared"), None)),
            ],
            "C4",
        );
        assert_eq!(v["formula"]["text"], "=A4*B4");
        assert_eq!(v["formula"]["kind"], "shared");
        assert_eq!(v["formula"]["master"], "C2");
    }

    #[test]
    fn array_member_shows_master_unshifted() {
        let v = run(
            &[((0, 0), f("A5:A7*2", None, Some("array"), Some("A1:A3")))],
            "A3",
        );
        assert_eq!(v["formula"]["text"], "=A5:A7*2");
        assert_eq!(v["formula"]["master"], "A1");
        assert_eq!(
            run(
                &[((0, 0), f("A5:A7*2", None, Some("array"), Some("A1:A3")))],
                "A4"
            )["formula"],
            Value::Null
        );
    }

    #[test]
    fn unknown_sheet_external_and_parse_error_are_reasons_not_failures() {
        let v = run(&[((0, 0), f("Nowhere!A1+1", None, None, None))], "A1");
        assert_eq!(
            v["formula"]["untraced"][0]["reason"],
            "No worksheet of this name exists in the workbook."
        );
        let v = run(&[((0, 0), f("SUM(", None, None, None))], "A1");
        assert!(v["formula"]["parse_error"].is_string());
        assert_eq!(v["formula"]["text"], "=SUM(");
        let v = run(&[((0, 0), f("", Some(7), None, None))], "A1");
        assert!(
            v["formula"]["parse_error"]
                .as_str()
                .unwrap()
                .contains("master")
        );
    }

    #[test]
    fn unquoted_external_sheets_are_listed_and_keep_the_other_precedents() {
        let text = "[1]Veri!A1+'[2]a b'!A2+Sales[[#This Row],[Qty]]&\"[3]x!A1\"+B7";
        assert_eq!(
            quote_external(text),
            "'[1]Veri'!A1+'[2]a b'!A2+Sales[[#This Row],[Qty]]&\"[3]x!A1\"+B7"
        );
        let v = run(&[((0, 0), f(text, None, None, None))], "A1");
        assert_eq!(v["formula"]["text"], format!("={text}"));
        assert_eq!(v["formula"]["untraced"][0]["text"], "[1]Veri!A1");
        assert_eq!(
            v["formula"]["untraced"][0]["reason"],
            "This reference points into another workbook."
        );
        assert_eq!(v["formula"]["precedents"][0]["text"], "B7");
    }

    #[test]
    fn whole_rows_and_columns_are_bounded_rectangles() {
        let v = run(&[((0, 9), f("SUM(B:B)+SUM(3:4)", None, None, None))], "J1");
        let p = v["formula"]["precedents"].as_array().unwrap();
        assert!(
            p.iter()
                .any(|r| r["kind"] == "columns" && r["left"] == 2 && r["bottom"] == 1_048_576)
        );
        assert!(
            p.iter()
                .any(|r| r["kind"] == "rows" && r["top"] == 3 && r["right"] == 16_384)
        );
    }
}
