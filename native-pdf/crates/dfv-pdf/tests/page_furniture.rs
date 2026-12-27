//! D-P4 release check, engine side: header/footer, watermarks and word counts through the real worker, read back
//! after the verified export with independent readers (PyMuPDF + pypdf in `check_page_marks.py`; Node + the viewer's
//! own `word-count.js` in `word_count_harness.mjs`). Fixtures are synthetic: `pdftex_marks` (pdfTeX, built from the
//! committed .tex) and `word_quartz_sample` (a Word export from the ENG-03 synthetic corpus, Quartz PDFContext).
//! Python: `DFV_PYTHON` or the myproject env. The word-count tests need the viewer script: `DFV_WORD_COUNT_JS`.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const TESTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests");

fn fixture(name: &str) -> PathBuf {
    Path::new(TESTS).join("fixtures").join(name)
}
fn python() -> PathBuf {
    std::env::var_os("DFV_PYTHON").map_or_else(
        || Path::new(&std::env::var("HOME").unwrap()).join("miniforge3/envs/myproject/bin/python"),
        PathBuf::from,
    )
}
fn run(program: &Path, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap_or_else(|e| panic!("{program:?}: {e}"));
    assert!(out.status.success(), "{program:?} {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}
fn py(args: &[&str]) -> Value {
    let script = format!("{TESTS}/check_page_marks.py");
    let mut all = vec!["-I", script.as_str()];
    all.extend(args);
    serde_json::from_str(&run(&python(), &all)).unwrap()
}
/// Per page: rect, spans, content streams, alpha values, font names (see the helper).
fn inspect(path: &Path) -> Vec<Value> {
    py(&["inspect", path.to_str().unwrap()]).as_array().unwrap().clone()
}
fn texts(page: &Value) -> Vec<String> {
    page["spans"].as_array().unwrap().iter().map(|s| s["text"].as_str().unwrap().to_owned()).collect()
}
fn hashes(page: &Value) -> Vec<String> {
    page["streams"].as_array().unwrap().iter().map(|s| s["sha256"].as_str().unwrap().to_owned()).collect()
}
fn num(v: &Value) -> f64 {
    v.as_f64().unwrap()
}
/// Spans of `page` that the source page does not have: the marks.
fn marks(source: &Value, page: &Value) -> Vec<Value> {
    let mut rest: Vec<&Value> = source["spans"].as_array().unwrap().iter().collect();
    page["spans"].as_array().unwrap().iter().filter(|s| match rest.iter().position(|o| *o == *s) {
        Some(i) => { rest.remove(i); false }
        None => true,
    }).cloned().collect()
}
/// The marked page keeps every original span and, in order and unchanged, every original content stream and font.
fn assert_original_intact(source: &Value, page: &Value) {
    let (old, new) = (hashes(source), hashes(page));
    assert!(new.windows(old.len()).any(|w| w == old.as_slice()), "original content streams changed: {old:?} not in {new:?}");
    assert_eq!(source["rect"], page["rect"]);
    let fonts = page["fonts"].as_array().unwrap();
    assert!(source["fonts"].as_array().unwrap().iter().all(|f| fonts.contains(f)), "an original font resource went missing");
    let mut spans: Vec<&Value> = page["spans"].as_array().unwrap().iter().collect();
    for s in source["spans"].as_array().unwrap() {
        let i = spans.iter().position(|p| *p == s).unwrap_or_else(|| panic!("original text lost: {s}"));
        spans.remove(i);
    }
}
fn assert_same_as_source(source: &Value, page: &Value) {
    assert_eq!(source["spans"], page["spans"], "text differs from the source");
    assert_eq!(hashes(source), hashes(page), "content streams differ from the source");
}

struct Worker { child: Child, stdin: ChildStdin, out: BufReader<ChildStdout>, next: u64, dir: PathBuf }
impl Worker {
    fn new(name: &str) -> Self {
        // Unique per worker: the tests run in parallel and every export reopens through a "reopen" worker, whose Drop
        // would otherwise delete the directory another test's worker still uses.
        static NEXT_DIR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("dfv-p4-{name}-{}-{}", std::process::id(), NEXT_DIR.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(dir.join("rec")).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_dfv-pdf")).arg("--stdio")
            .env("PATH", "/nonexistent").env("TMPDIR", &dir).env("DFV_PDF_RECOVERY_ROOT", dir.join("rec")).current_dir(&dir)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("spawn dfv-pdf");
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, out, next: 0, dir }
    }
    fn call(&mut self, method: &str, session: Option<&str>, params: Value, rev: Option<u64>) -> Value {
        self.next += 1;
        let mut frame = json!({"protocol_version":1,"request_id":self.next,"method":method,"params":params});
        if let Some(s) = session { frame["session_id"] = json!(s); }
        if let Some(r) = rev { frame["expected_revision"] = json!(r); }
        writeln!(self.stdin, "{frame}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "worker exited");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("event").is_none() && v["request_id"] == json!(self.next) { return v; }
        }
    }
    fn open(&mut self, path: &Path) -> String {
        let r = self.call("open_document", None, json!({"source_path": path}), None);
        r["result"]["session_id"].as_str().unwrap_or_else(|| panic!("{r}")).to_owned()
    }
    fn close(&mut self, s: &str) {
        self.call("close_document", Some(s), json!({"disposition":"discard"}), None);
    }
    fn state(&mut self, s: &str) -> Value {
        self.call("get_state", Some(s), json!({}), None)["result"].clone()
    }
    /// A page-mark edit against the current revision and tokens; the raw answer (result or error).
    fn mark(&mut self, s: &str, command: Value) -> Value {
        let st = self.state(s);
        let mut command = command;
        command["doc"] = st["document_id"].clone();
        command["layout"] = st["layout"].clone();
        self.call("apply_edit", Some(s), json!({"command": command}), st["revision"].as_u64())
    }
    fn ok(&mut self, s: &str, command: Value) -> Value {
        let r = self.mark(s, command);
        assert!(r.get("error").is_none(), "{r}");
        r
    }
    /// Export through the verified-copy path; the written file is then read by the independent reader.
    fn export(&mut self, s: &str, name: &str) -> Vec<Value> {
        let target = self.dir.join(name);
        let rev = self.state(s)["revision"].as_u64();
        let r = self.call("export_verified", Some(s), json!({"destination": &target}), rev);
        assert!(r.get("error").is_none(), "{r}");
        // Reopen with the engine too (the worker holds one document, so a second worker does it).
        let mut other = Worker::new("reopen");
        let again = other.open(&target);
        assert_eq!(other.state(&again)["page_count"], self.state(s)["page_count"]);
        inspect(&target)
    }
    fn lines(&mut self, s: &str, page: usize) -> Value {
        self.call("get_page_lines", Some(s), json!({"page_no": page}), None)["result"].clone()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn refusal(v: &Value) -> (&str, &str, &str) {
    let e = &v["error"];
    (e["code"].as_str().unwrap_or_else(|| panic!("expected an error: {v}")), e["reason"].as_str().unwrap(), e["message"].as_str().unwrap())
}
fn sha(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

fn hf(texts: [&str; 6], start: u64) -> Value {
    json!({"kind":"page.header_footer","pages":[1,2],"text":texts,"start_number":start,"font_size":10})
}

#[test]
fn header_footer_numbers_over_a_range_then_replace_then_remove() {
    let source = fixture("pdftex_marks.pdf");
    let original = sha(&source);
    let base = inspect(&source);
    let mut w = Worker::new("hf");
    let s = w.open(&source);
    w.ok(&s, hf(["Left <<1>>", "", "Right <<Page 1 of n>>", "", "Foot <<1/n>>", "<<yyyy-mm-dd>>"], 5));
    let out = w.export(&s, "hf1.pdf");
    for p in [1usize, 2] {
        let n = 5 + (p - 1);
        let page = &out[p];
        assert_original_intact(&base[p], page);
        let m = marks(&base[p], page);
        let t: Vec<_> = m.iter().map(|x| x["text"].as_str().unwrap().to_owned()).collect();
        // `n` is the document's page count (4), not the range length; <<1>> counts from start_number along the range.
        assert_eq!(t[..3], [format!("Left {n}"), format!("Right Page {n} of 4"), format!("Foot {n}/4")], "page {p}: {t:?}");
        assert_eq!(t.len(), 4, "{t:?}");
        let date = &t[3];
        assert!(date.len() == 10 && date.starts_with("20") && date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-', "{date}");
        let (pw, ph) = (num(&page["rect"][2]), num(&page["rect"][3]));
        let b = |i: usize| m[i]["bbox"].as_array().unwrap().iter().map(num).collect::<Vec<_>>();
        // Placement: header 36 pt below the top edge, footer 36 pt above the bottom, left/right margins 72 pt.
        let (l, r, c, d) = (b(0), b(1), b(2), b(3));
        assert!((l[0] - 72.0).abs() < 1.5 && l[1] > 28.0 && l[3] < 52.0, "{l:?}");
        assert!((r[2] - (pw - 72.0)).abs() < 1.5 && r[1] > 28.0 && r[3] < 52.0, "{r:?}");
        assert!(((c[0] + c[2]) / 2.0 - pw / 2.0).abs() < 1.5 && c[1] > ph - 60.0 && c[3] < ph - 28.0, "{c:?}");
        assert!((d[2] - (pw - 72.0)).abs() < 1.5 && d[1] > ph - 60.0 && d[3] < ph - 28.0, "{d:?}");
        assert!(m.iter().all(|x| (num(&x["size"]) - 10.0).abs() < 0.01 && num(&x["angle"]).abs() < 0.1));
    }
    for p in [0usize, 3] { assert_same_as_source(&base[p], &out[p]); }

    // Replace: the old marks go, the new ones stand once, and the original is still intact.
    w.ok(&s, hf(["", "", "v2 <<1 of n>>", "", "", ""], 1));
    let out = w.export(&s, "hf2.pdf");
    for (p, want) in [(1usize, "v2 1 of 4"), (2, "v2 2 of 4")] {
        assert_original_intact(&base[p], &out[p]);
        let m: Vec<_> = marks(&base[p], &out[p]).iter().map(|x| x["text"].as_str().unwrap().to_owned()).collect();
        assert_eq!(m.join("|").replace(' ', ""), want.replace(' ', ""), "{m:?}");
        assert_eq!(out[p]["streams"].as_array().unwrap().len(), base[p]["streams"].as_array().unwrap().len() + 3, "one header stream plus the two wrappers");
    }
    // Remove one page, then the other: nothing of the marks stays and the content equals the source.
    w.ok(&s, json!({"kind":"page.remove_header_footer","pages":[1]}));
    let out = w.export(&s, "hf3.pdf");
    assert_same_as_source(&base[1], &out[1]);
    assert!(texts(&out[2]).iter().any(|t| t.starts_with("v2")));
    w.ok(&s, json!({"kind":"page.remove_header_footer","pages":[2]}));
    let out = w.export(&s, "hf4.pdf");
    for p in 0..4 { assert_same_as_source(&base[p], &out[p]); }
    assert_eq!(sha(&source), original, "the source file is never written");
}

fn wm(text: &str, pages: &[u64], opacity: f64, rotation: f64) -> Value {
    json!({"kind":"page.watermark","pages":pages,"text":text,"opacity":opacity,"rotation":rotation})
}
fn only_mark(source: &Value, page: &Value) -> Value {
    let m = marks(source, page);
    assert_eq!(m.len(), 1, "{m:?}");
    m[0].clone()
}
fn assert_watermark(source: &Value, page: &Value, text: &str, opacity: f64, rotation: f64) {
    assert_original_intact(source, page);
    let m = only_mark(source, page);
    assert_eq!(m["text"], text);
    assert!((num(&m["angle"]) - rotation).abs() < 0.6, "{m}");
    // A replaced watermark may leave its old (unused) ExtGState entry behind; the new opacity must be there.
    assert!(page["ca"].as_array().unwrap().contains(&json!(opacity)), "{}", page["ca"]);
    // Centred on the page. MuPDF's span box runs from the font's ascender to its descender, which is not symmetric about the
    // visual centre of upright text (about 0.04 em off for the standard font), so allow 0.06 em besides the 3 pt.
    let slack = 3.0_f64.max(0.06 * num(&m["size"]));
    let b: Vec<f64> = m["bbox"].as_array().unwrap().iter().map(num).collect();
    let (pw, ph) = (num(&page["rect"][2]), num(&page["rect"][3]));
    assert!(((b[0] + b[2]) / 2.0 - pw / 2.0).abs() < slack && ((b[1] + b[3]) / 2.0 - ph / 2.0).abs() < slack, "{b:?} on {pw}x{ph}");
    assert!(b[0] >= -1.0 && b[2] <= pw + 1.0 && b[1] >= -1.0 && b[3] <= ph + 1.0, "mark leaves the page: {b:?}");
}

#[test]
fn draft_preprint_and_custom_watermarks_replace_and_remove_on_pdftex_and_word_samples() {
    for (name, last) in [("pdftex_marks.pdf", 3u64), ("word_quartz_sample.pdf", 5)] {
        let source = fixture(name);
        let base = inspect(&source);
        let mut w = Worker::new(name);
        let s = w.open(&source);
        w.ok(&s, wm("DRAFT", &[0, 1], 0.3, 45.0));
        let out = w.export(&s, "wm1.pdf");
        assert_watermark(&base[0], &out[0], "DRAFT", 0.3, 45.0);
        assert_watermark(&base[1], &out[1], "DRAFT", 0.3, 45.0);
        assert_same_as_source(&base[2], &out[2]);
        // Preprint over page 1 replaces DRAFT there; DRAFT stays on page 0; page 2 is new.
        w.ok(&s, wm("Preprint", &[1, 2], 0.15, 0.0));
        let out = w.export(&s, "wm2.pdf");
        assert_watermark(&base[0], &out[0], "DRAFT", 0.3, 45.0);
        assert_watermark(&base[1], &out[1], "Preprint", 0.15, 0.0);
        assert_watermark(&base[2], &out[2], "Preprint", 0.15, 0.0);
        // A custom text with its own size, colour, opacity and rotation on the last page.
        let mut custom = wm("Confidential v2", &[last], 0.5, -30.0);
        custom["font_size"] = json!(40);
        custom["color"] = json!([1, 0, 0]);
        w.ok(&s, custom);
        let out = w.export(&s, "wm3.pdf");
        assert_watermark(&base[last as usize], &out[last as usize], "Confidential v2", 0.5, -30.0);
        assert!((num(&only_mark(&base[last as usize], &out[last as usize])["size"]) - 40.0).abs() < 0.01);
        // A header does not disturb a watermark and vice versa: removing the watermark keeps the header.
        w.ok(&s, json!({"kind":"page.header_footer","pages":[0],"text":["HDR","","","","",""]}));
        w.ok(&s, json!({"kind":"page.remove_watermark","pages":[0,1,2,last]}));
        let out = w.export(&s, "wm4.pdf");
        let m: Vec<_> = marks(&base[0], &out[0]).iter().map(|x| x["text"].as_str().unwrap().to_owned()).collect();
        assert_eq!(m, ["HDR"], "{name}");
        for p in [1usize, 2, last as usize] { assert_same_as_source(&base[p], &out[p]); }
        w.ok(&s, json!({"kind":"page.remove_header_footer","pages":[0]}));
        let out = w.export(&s, "wm5.pdf");
        for p in 0..base.len() { assert_same_as_source(&base[p], &out[p]); }
    }
}

#[test]
fn stale_tokens_and_revisions_are_refused_and_change_nothing() {
    let source = fixture("pdftex_marks.pdf");
    let base = inspect(&source);
    let mut w = Worker::new("fence");
    let s = w.open(&source);
    let st = w.state(&s);
    let cmd = |doc: &Value, layout: &Value| json!({"command":{"kind":"page.watermark","pages":[1],"text":"DRAFT","doc":doc,"layout":layout}});
    let (doc, layout) = (st["document_id"].clone(), st["layout"].clone());
    let r = w.call("apply_edit", Some(&s), cmd(&doc, &layout), Some(7));
    assert_eq!(refusal(&r).0, "STALE_REVISION", "{r}");
    let r = w.call("apply_edit", Some(&s), cmd(&json!("other"), &layout), Some(0));
    assert_eq!((refusal(&r).0, refusal(&r).1), ("STALE_GEOMETRY", "document_changed"));
    let r = w.call("apply_edit", Some(&s), cmd(&doc, &json!(format!("{}.9", doc.as_str().unwrap()))), Some(0));
    assert_eq!(refusal(&r).0, "STALE_GEOMETRY", "{r}");
    let r = w.call("apply_edit", Some(&s), json!({"command":{"kind":"page.watermark","pages":[1],"text":"DRAFT"}}), Some(0));
    // The wire contract rejects a mark command without both tokens before any engine check.
    assert_eq!((refusal(&r).0, refusal(&r).1), ("INVALID_ARGUMENT", "invalid_request"));
    assert_eq!(w.state(&s)["revision"], 0);
    // A real edit bumps the revision; replaying the old token is refused, and the page token of the edited page moves.
    let before = [w.lines(&s, 0)["geo"].clone(), w.lines(&s, 1)["geo"].clone()];
    w.ok(&s, wm("DRAFT", &[1], 0.3, 45.0));
    let r = w.call("apply_edit", Some(&s), cmd(&doc, &layout), Some(0));
    assert_eq!(refusal(&r).0, "STALE_REVISION", "{r}");
    assert_eq!(w.lines(&s, 0)["geo"], before[0], "an unmarked page keeps its token");
    assert_ne!(w.lines(&s, 1)["geo"], before[1], "a marked page gets a new token");
    let out = w.export(&s, "fence.pdf");
    assert_same_as_source(&base[0], &out[0]);
    assert_eq!(marks(&base[1], &out[1]).len(), 1, "the refused edits wrote nothing");
}

#[test]
fn known_limits_are_refused_by_name_and_nothing_is_written() {
    let mut w = Worker::new("limits");
    // UserUnit != 1: only a page that is selected is refused.
    let dir = w.dir.clone();
    let uu = dir.join("userunit2.pdf");
    run(&python(), &["-I", &format!("{TESTS}/check_page_marks.py"), "userunit", fixture("pdftex_marks.pdf").to_str().unwrap(), uu.to_str().unwrap(), "2"]);
    let s = w.open(&uu);
    let r = w.mark(&s, wm("DRAFT", &[0], 0.3, 45.0));
    let (code, reason, message) = refusal(&r);
    assert_eq!((code, reason), ("REFUSED", "page_mark_unsupported"));
    assert!(message.contains("ordinary PDF units"), "{message}");
    let r = w.mark(&s, json!({"kind":"page.header_footer","pages":[0],"text":["a","","","","",""]}));
    assert_eq!(refusal(&r).1, "page_mark_unsupported", "{r}");
    assert_eq!(w.state(&s)["revision"], 0);
    w.ok(&s, wm("DRAFT", &[1], 0.3, 45.0));
    // Letters outside WinAnsi are refused, in a watermark and in a header; Latin-1 Turkish letters still draw.
    w.close(&s);
    let s = w.open(&fixture("pdftex_marks.pdf"));
    for text in ["Şişli", "Çağrı", "ı", "İstanbul", "Привет"] {
        let r = w.mark(&s, wm(text, &[1], 0.3, 45.0));
        let (code, reason, message) = refusal(&r);
        assert_eq!((code, reason), ("REFUSED", "page_mark_unsupported"), "{text}");
        assert!(message.contains("Western European"), "{message}");
    }
    let r = w.mark(&s, json!({"kind":"page.header_footer","pages":[1],"text":["ğ","","","","",""]}));
    assert_eq!((refusal(&r).0, refusal(&r).1), ("REFUSED", "page_mark_unsupported"));
    assert_eq!(w.state(&s)["revision"], 0, "refusals change nothing");
    w.ok(&s, wm("Üçüncü Öle", &[1], 0.3, 45.0));
    // Bad arguments are named too.
    for bad in [wm("x", &[9], 0.3, 45.0), wm("x", &[], 0.3, 45.0), wm("x", &[1], 1.5, 45.0), wm("  ", &[1], 0.3, 45.0), wm("x", &[1, 1], 0.3, 45.0)] {
        assert_eq!(refusal(&w.mark(&s, bad)).0, "INVALID_ARGUMENT");
    }
}

// ---- word count -------------------------------------------------------------------------------------------------

fn viewer_script() -> Option<String> {
    let p = std::env::var("DFV_WORD_COUNT_JS").ok();
    if p.is_none() { eprintln!("DFV_WORD_COUNT_JS is not set: the viewer word-count tests are skipped"); }
    p
}
fn harness(script: &str, pdf: &Path, scenario: Value) -> Value {
    let h = format!("{TESTS}/word_count_harness.mjs");
    let out = run(Path::new("node"), &[&h, env!("CARGO_BIN_EXE_dfv-pdf"), script, pdf.to_str().unwrap(), &scenario.to_string()]);
    serde_json::from_str(&out).unwrap()
}
fn leading_number(result: &Value) -> u64 {
    result["result"].as_str().unwrap().split_whitespace().next().unwrap().replace(',', "").parse().unwrap_or_else(|_| panic!("{result}"))
}
fn independent(pdf: &Path, args: &[&str]) -> u64 {
    let mut a = vec!["words", pdf.to_str().unwrap()];
    a.extend(args);
    py(&a)["count"].as_u64().unwrap()
}

/// The viewer counts with Unicode word boundaries (Intl.Segmenter); the independent count is whitespace tokens with a
/// letter or digit. They differ exactly where a token holds a hyphen or '@' (split by the first, one word for the
/// second): pdftex_marks page 1 has "well-known", "e-mail" and "a@b.example" (+3) and page 2 "re-entry" (+1). In the Word sample page 4 has four probability terms such as "𝑃(𝐴", one token to whitespace and two
/// words (math italic letters around a parenthesis) to the segmenter (+4).
#[test]
fn viewer_word_counts_match_an_independent_count_on_pdftex_and_word_samples() {
    let Some(script) = viewer_script() else { return };
    for (name, pages, extra) in [("pdftex_marks.pdf", 4usize, vec![3u64, 1, 0, 0]), ("word_quartz_sample.pdf", 6, vec![0, 0, 0, 4, 0, 0])] {
        let pdf = fixture(name);
        let first_last = |a: usize, b: usize| (a..b).map(|p| extra[p]).sum::<u64>();
        // Whole document.
        let got = leading_number(&harness(&script, &pdf, json!({"scope":"document"})));
        assert_eq!(got, independent(&pdf, &["0", &pages.to_string()]) + first_last(0, pages), "{name} document");
        // Pages 2-3 (1-based, inclusive).
        let got = leading_number(&harness(&script, &pdf, json!({"scope":"range","first":2,"last":3})));
        assert_eq!(got, independent(&pdf, &["1", "3"]) + first_last(1, 3), "{name} range");
        // Selection: lines 1..4 of page 1, as the viewer builds it (line texts joined by newlines), against the
        // same lines as a rectangle in the independent reader.
        let mut w = Worker::new(name);
        let s = w.open(&pdf);
        let lines = w.lines(&s, 0)["lines"].as_array().unwrap().clone();
        let chosen = &lines[1..4];
        let text = chosen.iter().map(|l| l["chars"].as_array().unwrap().iter().map(|c| c["c"].as_str().unwrap()).collect::<String>()).collect::<Vec<_>>().join("\n");
        let (mut y0, mut y1) = (f64::MAX, f64::MIN);
        for c in chosen.iter().flat_map(|l| l["chars"].as_array().unwrap()) {
            y0 = y0.min(num(&c["bbox"][1]));
            y1 = y1.max(num(&c["bbox"][3]));
        }
        let (a, b) = (y0.to_string(), y1.to_string());
        let want = independent(&pdf, &["0", "1", "0", &a, "10000", &b]);
        let got = leading_number(&harness(&script, &pdf, json!({"scope":"selection","selection":text})));
        // Count the ICU/whitespace difference inside the selection with the same two rules on the same text.
        let ws = text.split_whitespace().filter(|t| t.chars().any(char::is_alphanumeric)).count() as u64;
        let split: u64 = text.split_whitespace().map(|t| t.split(|c: char| c == '-' || c == '@').filter(|p| p.chars().any(char::is_alphanumeric)).count().saturating_sub(1) as u64).sum();
        assert_eq!(want, ws, "{name}: the engine's selected text and the independent rectangle disagree");
        assert_eq!(got, ws + split, "{name} selection");
    }
}

#[test]
fn a_running_count_stops_on_cancel_and_refuses_a_changed_document() {
    let Some(script) = viewer_script() else { return };
    let pdf = fixture("pdftex_marks.pdf");
    // Stop after two pages: no total, and no further page is requested.
    let r = harness(&script, &pdf, json!({"scope":"document","after":{"requests":2,"do":"stop"}}));
    assert_eq!((r["result"].as_str().unwrap(), r["requests"].as_u64().unwrap()), ("Count stopped; no complete total is available.", 2), "{r}");
    // The viewer's revision moved on: refused, count incomplete.
    let r = harness(&script, &pdf, json!({"scope":"document","after":{"requests":1,"do":"revision"}}));
    assert!(r["result"].as_str().unwrap().starts_with("Count incomplete: The document changed"), "{r}");
    // A mark edit on a page not yet counted changes its engine token, which the viewer compares.
    let r = harness(&script, &pdf, json!({"scope":"document","after":{"requests":1,"do":"edit","page":2}}));
    assert!(r["result"].as_str().unwrap().starts_with("Count incomplete: The document changed"), "{r}");
    assert_eq!(r["requests"], 3, "the count stops at the first changed page: {r}");
}
