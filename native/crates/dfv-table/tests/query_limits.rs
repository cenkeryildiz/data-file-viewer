//! G1/G2 over the real worker: held results above 100,000 rows read by window, and the engine limits the
//! host passes at start (memory, threads, deadline).
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Worker {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next: u64,
}
impl Worker {
    fn start(flags: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_dfv-table"))
            .arg("--stdio")
            .args(flags)
            .env_remove("DFV_TABLE_TEST_DOC")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut w = Self {
            child,
            input,
            output,
            next: 0,
        };
        assert_eq!(w.reply()["kind"], "capabilities");
        w
    }
    fn write(&mut self, frame: &Value) {
        writeln!(self.input, "{frame}").unwrap();
        self.input.flush().unwrap();
    }
    fn send(&mut self, method: &str, args: Value) -> String {
        self.next += 1;
        let id = self.next.to_string();
        self.write(&json!({"protocol":"dfv-table","version":1,"kind":"request","id":id,"method":method,"args":args}));
        id
    }
    fn reply(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.output.read_line(&mut line).unwrap() > 0,
            "worker exited"
        );
        serde_json::from_str(&line).unwrap()
    }
    fn call(&mut self, method: &str, args: Value) -> Value {
        self.send(method, args);
        self.reply()
    }
    fn ok(&mut self, method: &str, args: Value) -> Value {
        let r = self.call(method, args);
        assert_eq!(r["ok"], true, "{method}: {r}");
        r["result"].clone()
    }
    fn error(&mut self, method: &str, args: Value) -> Value {
        let r = self.call(method, args);
        assert_eq!(r["ok"], false, "{method}: {r}");
        r["error"].clone()
    }
    fn open(&mut self, path: &Path) -> String {
        self.ok("open", json!({"path":path}))["session"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Source(PathBuf);
impl Source {
    /// `t(i, k)`: i = 0..n in file order, k a permutation of 0..n (7919 is coprime to n).
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dfv-limits-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        duckdb::Connection::open(dir.join("big.duckdb"))
            .unwrap()
            .execute_batch(&format!(
                "create table t as select i, (i * 7919) % {N} as k from range({N}) r(i)"
            ))
            .unwrap();
        Self(dir)
    }
    fn path(&self) -> PathBuf {
        self.0.join("big.duckdb")
    }
}
impl Drop for Source {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
const N: i64 = 250_000;

fn number(cell: &Value) -> i64 {
    cell["v"].as_str().unwrap().parse().unwrap()
}
/// The first page and every later window of a held result.
fn scroll(w: &mut Worker, first: &Value) -> Vec<(i64, i64)> {
    let mut rows = vec![];
    let mut page = first.clone();
    loop {
        for row in page["rows"].as_array().unwrap() {
            rows.push((number(&row[0]), number(&row[1])));
        }
        let Some(offset) = page["page"]["next_offset"].as_str().map(str::to_owned) else {
            return rows;
        };
        page = w.ok(
            "readResource",
            json!({"resource":first["resource"]["id"],"offset":offset,"page_size":1000}),
        );
    }
}

#[test]
fn a_held_result_above_100k_rows_scrolls_sorts_and_counts_like_the_full_result() {
    let source = Source::new("window");
    let before = std::fs::read(source.path()).unwrap();
    let mut permissions = std::fs::metadata(source.path()).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(source.path(), permissions).unwrap();
    let mut w = Worker::start(&[]);
    let s = w.open(&source.path());
    let query = |sql: &str| json!({"session":s,"sql":sql,"max_rows":100_000_000,"page_size":1000,"hold_above":"100000"});
    let all: Vec<(i64, i64)> = (0..N).map(|i| (i, (i * 7919) % N)).collect();

    // File order end to end, then a window read out of sequence.
    let first = w.ok("runQuery", query("select i, k from t"));
    assert_eq!(first["page"]["total_rows"], N.to_string());
    assert!(scroll(&mut w, &first) == all, "file order");
    let jump = w.ok(
        "readResource",
        json!({"resource":first["resource"]["id"],"offset":"123456","page_size":1}),
    );
    assert_eq!(number(&jump["rows"][0][0]), 123_456);

    let mut by_k = all.clone();
    by_k.sort_by_key(|r| r.1);
    let ordered = w.ok("runQuery", query("select i, k from t order by k"));
    assert!(scroll(&mut w, &ordered) == by_k, "order by");
    by_k.reverse();
    let mut sort = query("select i, k from t");
    sort["column"] = json!("k");
    sort["direction"] = json!("desc");
    let sorted = w.ok("runSortedQuery", sort);
    assert!(scroll(&mut w, &sorted) == by_k, "server-side sort");
    let count = w.ok(
        "countMatchingRows",
        json!({"session":s,"sql":"select * from t where k % 2 = 0"}),
    );
    let even = all.iter().filter(|r| r.1 % 2 == 0).count();
    assert_eq!(count["count"], even.to_string());

    // The temp tables that hold results are not relations user SQL may read.
    assert_eq!(
        w.error("runQuery", query("select * from temp.main._dfv_held_1"))["code"],
        "policy_refused"
    );
    // Closing the session drops its held results.
    w.ok("close", json!({"session":s}));
    assert_eq!(
        w.call("readResource", json!({"resource":first["resource"]["id"]}))["ok"],
        false
    );
    assert!(std::fs::read(source.path()).unwrap() == before, "source changed");
    assert_eq!(std::fs::read_dir(&source.0).unwrap().count(), 1);
}

#[test]
fn configured_limits_lock_and_a_query_above_the_memory_limit_names_it() {
    let source = Source::new("memory");
    let before = std::fs::read(source.path()).unwrap();
    // Every open proves the lock-down: these values must read back or the open is refused.
    for (memory, threads) in [("64", "1"), ("300", "2"), ("512", "1"), ("2048", "1")] {
        let mut w = Worker::start(&["--memory-mb", memory, "--threads", threads]);
        w.open(&source.path());
    }
    let mut w = Worker::start(&["--memory-mb", "64", "--threads", "1"]);
    let s = w.open(&source.path());
    for sql in [
        "set memory_limit='1TB'",
        "reset memory_limit",
        "pragma threads=8",
        "set threads=8",
        "set lock_configuration=false",
    ] {
        assert_eq!(
            w.error("runQuery", json!({"session":s,"sql":sql}))["code"],
            "policy_refused",
            "{sql}"
        );
    }
    // About 160 MB: as a held temp table, then as a group-by that never becomes one.
    let big = "select a.i * 250000 + b.i as z, b.k from t a, t b where b.i < 40";
    for (method, args) in [
        ("runQuery", json!({"max_rows":100_000_000,"hold_above":"100000"})),
        ("getColumnTopValues", json!({"column":"z","limit":5})),
    ] {
        let mut args = args;
        args["session"] = json!(s);
        args["sql"] = json!(big);
        let e = w.error(method, args);
        assert_eq!(e["code"], "resource_limit", "{e}");
        let message = e["message"].as_str().unwrap();
        assert!(message.contains("memory limit (64 MB)"), "{message}");
    }
    // The refusal leaves the session usable and the file untouched.
    let count = w.ok("countMatchingRows", json!({"session":s,"sql":"select * from t"}));
    assert_eq!(count["count"], N.to_string());
    assert!(std::fs::read(source.path()).unwrap() == before, "source changed");
}

#[test]
fn the_configured_deadline_stops_a_query_and_no_deadline_still_cancels() {
    const SLOW: &str = "select count(*) from t a, t b where (a.i * b.k) % 7 = 3";
    let source = Source::new("deadline");
    let mut w = Worker::start(&["--deadline-ms", "1000"]);
    let s = w.open(&source.path());
    assert_eq!(
        w.error("runQuery", json!({"session":s,"sql":SLOW}))["code"],
        "deadline_exceeded"
    );
    // The setting's 0 arrives as the longest timer; cancel is then the only stop.
    let mut w = Worker::start(&["--deadline-ms", "2147000000"]);
    let s = w.open(&source.path());
    w.ok("runQuery", json!({"session":s,"sql":"select 1 as one from t limit 1"}));
    let id = w.send("runQuery", json!({"session":s,"sql":SLOW}));
    std::thread::sleep(std::time::Duration::from_millis(1500));
    w.write(&json!({"protocol":"dfv-table","version":1,"kind":"cancel","id":id}));
    let r = w.reply();
    assert_eq!((r["id"].as_str(), &r["error"]["code"]), (Some(id.as_str()), &json!("cancelled")), "{r}");
}
