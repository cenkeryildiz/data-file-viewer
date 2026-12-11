//! B6: `insertComputedColumns` through the production lane on synthetic temp files, then independent
//! PyArrow readback (myproject Python) for Parquet/Arrow and a byte check for CSV.
use dfv_table_engine::Tables;
use dfv_table_protocol::errors::{POLICY_REFUSED, READ_ONLY, UNSUPPORTED};
use dfv_table_protocol::{Control, ErrorBody, Lane};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
fn call(t: &mut Tables, m: &str, v: Value) -> Result<Value, ErrorBody> {
    t.call(m, v.as_object().unwrap(), &Control::unbounded())
}
fn mid() -> String {
    format!("b6-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed))
}
fn oracle(args: &[&Path]) {
    let python = std::env::var("DFV_REF_PYTHON").expect("use myproject Python for independent readback");
    let out = Command::new(python).arg("-B").arg("-c").arg(ORACLE).args(args).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}
fn insert(t: &mut Tables, s: &str, revision: &str, sql: &str) -> Result<Value, ErrorBody> {
    call(t, "insertComputedColumns", json!({"session":s,"expected_revision":revision,"mutation_id":mid(),"table":"rows","sql":sql}))
}

const CSV: &[u8] = b"id,price,qty,label\n1,2.5,4,\"a,b\"\n2,1.0,3,c\n3,,2,d\n";

/// Refusals first (each leaves the file byte-identical), then one accepted insert, checked independently.
fn round_trip(ext: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("rows.{ext}"));
    if ext == "csv" {
        std::fs::write(&path, CSV).unwrap();
    } else {
        oracle(&[Path::new("generate"), &path]);
    }
    let original = std::fs::read(&path).unwrap();
    let mut t = Tables::default();
    let s = call(&mut t, "open", json!({"path":path})).unwrap()["session"].as_str().unwrap().to_owned();
    let good = "select *, price * qty as total from rows";
    // Safe Mode still on: nothing is written.
    assert_eq!(insert(&mut t, &s, "1", good).unwrap_err().code, READ_ONLY, "{ext}");
    call(&mut t, "setSafeMode", json!({"session":s,"enabled":false,"expected_revision":"1"})).unwrap();
    for (sql, why) in [
        ("select *, 1 as k from rows union all select *, 2 as k from rows", "rows"),
        ("select id, price * 2 as price, qty, label, 1 as k from rows", "changes existing columns"),
        ("select id, qty, label, 1 as k from rows", "Every column"),
        ("select * from rows", "adds no calculated column"),
    ] {
        let e = insert(&mut t, &s, "1", sql).unwrap_err();
        assert_eq!(e.code, POLICY_REFUSED, "{ext}: {sql}");
        assert!(e.message.contains(why), "{ext}: {sql}: {}", e.message);
        assert_eq!(std::fs::read(&path).unwrap(), original, "{ext}: refusal wrote the file");
    }
    let receipt = insert(&mut t, &s, "1", good).unwrap();
    assert_eq!(receipt["rows_changed"], "3", "{ext}");
    let check = call(&mut t, "runQuery", json!({"session":s,"sql":"select count(*) from rows where total is distinct from price * qty"})).unwrap();
    assert_eq!(check["rows"][0][0]["v"], "0", "{ext}");
    call(&mut t, "close", json!({"session":s})).unwrap();
    if ext == "csv" {
        // Every existing byte is kept; each record only gains its new trailing field.
        let after = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
        let before = std::str::from_utf8(CSV).unwrap();
        let added: Vec<&str> = after
            .lines()
            .zip(before.lines())
            .map(|(a, b)| a.strip_prefix(b).and_then(|r| r.strip_prefix(',')).expect("kept prefix"))
            .collect();
        assert_eq!(after.lines().count(), before.lines().count());
        assert_eq!(added[0], "total");
        assert_eq!(added[1].parse::<f64>().unwrap(), 10.0);
        assert_eq!(added[2].parse::<f64>().unwrap(), 3.0);
        assert_eq!(added[3], "");
    } else {
        let before = dir.path().join(format!("original.{ext}"));
        std::fs::write(&before, &original).unwrap();
        oracle(&[Path::new("verify"), &before, &path]);
    }
}
#[test]
fn csv_gains_a_calculated_column_and_keeps_every_byte() {
    round_trip("csv");
}
#[test]
fn parquet_gains_a_calculated_column_and_keeps_its_values() {
    round_trip("parquet");
}
#[test]
fn arrow_gains_a_calculated_column_and_keeps_its_values() {
    round_trip("arrow");
}
#[test]
fn workbooks_refuse_calculated_columns_and_stay_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.xlsx");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../test/fixtures/xlsx-corpus/repeated.xlsx"),
        &path,
    )
    .unwrap();
    let original = std::fs::read(&path).unwrap();
    let mut t = Tables::default();
    let s = call(&mut t, "open", json!({"path":path})).unwrap()["session"].as_str().unwrap().to_owned();
    let e = insert(&mut t, &s, "1", "select *, 1 as k from Sheet").unwrap_err();
    assert_eq!(e.code, UNSUPPORTED, "{}", e.message);
    assert_eq!(std::fs::read(&path).unwrap(), original);
}
#[test]
fn databases_refuse_calculated_columns_and_stay_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let (duck, lite) = (dir.path().join("rows.duckdb"), dir.path().join("rows.sqlite"));
    duckdb::Connection::open(&duck).unwrap().execute_batch("create table rows as select 1 as id").unwrap();
    rusqlite::Connection::open(&lite).unwrap().execute_batch("create table rows(id integer); insert into rows values (1)").unwrap();
    for path in [duck, lite] {
        let original = std::fs::read(&path).unwrap();
        let mut t = Tables::default();
        let s = call(&mut t, "open", json!({"path":path})).unwrap()["session"].as_str().unwrap().to_owned();
        let e = insert(&mut t, &s, "1", "select *, 1 as k from rows").unwrap_err();
        assert_eq!(e.code, UNSUPPORTED, "{}", e.message);
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }
}

const ORACLE: &str = r###"
"""Synthetic B6 fixtures and independent readback; never reads user files."""
import sys
import pyarrow as pa
import pyarrow.ipc as ipc
import pyarrow.parquet as pq

def read(p):
    if p.endswith(".parquet"):
        return pq.read_table(p)
    with pa.memory_map(p) as f:
        return ipc.open_file(f).read_all()

mode, *paths = sys.argv[1:]
if mode == "generate":
    t = pa.table({"id": pa.array([1, 2, 3], pa.int64()), "price": pa.array([2.5, 1.0, None]),
                  "qty": pa.array([4, 3, 2], pa.int64()), "label": ["a,b", "c", "d"]})
    p = paths[0]
    if p.endswith(".parquet"):
        pq.write_table(t, p)
    else:
        with ipc.new_file(p, t.schema) as w:
            w.write_table(t)
else:
    old, new = read(paths[0]), read(paths[1])
    assert new.column_names == old.column_names + ["total"], new.column_names
    for name in old.column_names:
        assert new.column(name).combine_chunks().equals(old.column(name).combine_chunks()), name
        assert new.schema.field(name).type == old.schema.field(name).type, name
    assert new.column("total").to_pylist() == [10.0, 3.0, None], new.column("total").to_pylist()
"###;
