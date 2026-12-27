//! P5 (A6 + A9) through the real worker, judged by independent readers (`check_privacy_output.py`:
//! pikepdf, pypdf, PyMuPDF, pdfminer, pdftotext). Inputs are synthetic: hand-written PDFs with an
//! attachment, JavaScript, a hidden layer, comments, Info + XMP, images, vector paths and a prior
//! incremental revision that holds the secret, plus a pdfTeX page built from a committed `.tex`.
//! The unique sentinel `SENTINEL-REDACT-7Q` must not survive anywhere in an exported file.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

const SENTINEL: &str = "SENTINEL-REDACT-7Q";

fn python() -> PathBuf {
    std::env::var_os("DFV_TEST_PYTHON").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap()).join("miniforge3/envs/myproject/bin/python")
    })
}
fn helper(args: &[&str]) -> String {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/check_privacy_output.py");
    let out = Command::new(python()).arg("-I").arg(script).args(args).output().expect("python helper");
    assert!(out.status.success(), "helper failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}
/// Independent verdict on an exported file; the list of violations must be empty.
fn violations(dir: &Path, pdf: &Path, spec: Value) -> Vec<String> {
    let spec_path = dir.join(format!("spec-{}.json", pdf.file_name().unwrap().to_string_lossy()));
    std::fs::write(&spec_path, spec.to_string()).unwrap();
    let v: Value = serde_json::from_str(&helper(&["verify", pdf.to_str().unwrap(), spec_path.to_str().unwrap()])).unwrap();
    v["violations"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_owned()).collect()
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    next: u64,
}
impl Worker {
    fn new(dir: &Path, recovery: Option<&Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_dfv-pdf"));
        command.arg("--stdio").env("PATH", "/nonexistent").env("TMPDIR", dir).current_dir(dir);
        match recovery {
            Some(root) => command.env("DFV_PDF_RECOVERY_ROOT", root),
            None => command.env_remove("DFV_PDF_RECOVERY_ROOT"),
        };
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().expect("spawn dfv-pdf");
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, out, next: 0 }
    }
    fn call(&mut self, method: &str, session: Option<&str>, params: Value, rev: Option<u64>) -> Value {
        self.next += 1;
        let mut frame = json!({"protocol_version":1,"request_id":self.next,"method":method,"params":params});
        if let Some(s) = session {
            frame["session_id"] = json!(s);
        }
        if let Some(r) = rev {
            frame["expected_revision"] = json!(r);
        }
        writeln!(self.stdin, "{frame}").unwrap();
        self.stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.out.read_line(&mut line).unwrap() > 0, "worker exited");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v.get("event").is_none() && v["request_id"] == json!(self.next) {
                return v;
            }
        }
    }
    fn open(&mut self, path: &Path) -> String {
        let r = self.call("open_document", None, json!({"source_path": path}), None);
        r["result"]["session_id"].as_str().unwrap_or_else(|| panic!("{r}")).to_owned()
    }
    fn state(&mut self, s: &str) -> Value {
        self.call("get_state", Some(s), json!({}), None)["result"].clone()
    }
    /// A privacy command with the document and layout tokens the engine requires.
    fn privacy(&mut self, s: &str, mut command: Value) -> Value {
        let st = self.state(s);
        command["doc"] = st["document_id"].clone();
        command["layout"] = st["layout"].clone();
        self.call("apply_edit", Some(s), json!({ "command": command }), st["revision"].as_u64())
    }
    fn export(&mut self, s: &str, target: &Path) -> Value {
        let rev = self.state(s)["revision"].as_u64();
        self.call("export_verified", Some(s), json!({"destination": target}), rev)
    }
    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A private (0700) scratch directory with the synthetic fixtures built into it.
struct Scratch {
    dir: PathBuf,
}
impl Scratch {
    fn new(name: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!("dfv-p5-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        Self { dir: std::fs::canonicalize(dir).unwrap() }
    }
    fn fixtures(&self) -> Value {
        serde_json::from_str(&helper(&["build", self.dir.join("in").to_str().unwrap()])).unwrap()
    }
    fn input(&self, name: &str) -> PathBuf {
        self.dir.join("in").join(name)
    }
    fn files(&self, folder: &str) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(self.dir.join(folder))
            .map(|d| d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default();
        names.sort();
        names
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn ok(v: &Value) -> &Value {
    assert!(v.get("error").is_none(), "{v}");
    &v["result"]
}
fn reason(v: &Value) -> &str {
    v["error"]["reason"].as_str().unwrap_or_else(|| panic!("expected a refusal: {v}"))
}
fn tok(suffix: &str) -> String {
    format!("{SENTINEL}-{suffix}")
}

#[test]
fn the_independent_checker_sees_every_seeded_secret_in_the_inputs() {
    let t = Scratch::new("control");
    t.fixtures();
    let v = violations(
        &t.dir,
        &t.input("hidden.pdf"),
        json!({"absent":[SENTINEL],"forbid":["EmbeddedFile","EF","JavaScript","JS","OCG","Metadata","Info","Text","FileAttachment","Link","Outlines","PieceInfo"],"single_revision":true}),
    );
    let all = v.join("\n");
    for expected in ["raw file contains", "kind EmbeddedFile", "kind JavaScript", "kind OCG", "kind Metadata", "kind Info", "kind Outlines", "kind PieceInfo", "not a single full rewrite", "pymupdf extracts", "pdftotext extracts", "pypdf extracts", "pdfminer extracts"] {
        assert!(all.contains(expected), "the checker is blind to {expected}:\n{all}");
    }
    let marks = t.fixtures()["marks"].clone();
    let v = violations(&t.dir, &t.input("crossing_stroke.pdf"), json!({"absent":[SENTINEL],"marks":marks,"forbid":["Text","Widget","Thumb"]})).join("\n");
    for expected in ["PyMuPDF word", "pdftotext word", "render:", "lies fully under a mark", "keeps", "kind Thumb"] {
        assert!(v.contains(expected), "the checker is blind to {expected}:\n{v}");
    }
}

/// (categories, tokens that must be gone, kinds that must reach zero)
const CATEGORIES: &[(&str, &[&str], &[&str])] = &[
    ("metadata", &["AUTHOR", "AUTHOROLD", "CREATOR", "XMP", "IMGXMP", "PAGEXMP"], &["Info", "Metadata"]),
    ("attachments", &["ATT"], &["EmbeddedFile", "EmbeddedFiles", "EF", "FileAttachment"]),
    ("comments", &["COMMENT"], &["Text"]),
    ("hidden-layers", &["LAYER"], &[]),
    ("hidden-text", &["INVISIBLE"], &[]),
    ("links-actions-scripts", &["JS", "LINKJS", "FIELDJS"], &["JavaScript", "JS", "Link"]),
    ("private-data", &["PRIV", "PAGEPRIV"], &["PieceInfo"]),
    ("bookmarks", &["BOOKMARK"], &["Outlines"]),
    ("form-fields", &[], &[]),
];

#[test]
fn each_hidden_data_category_leaves_no_trace_in_a_single_full_rewrite() {
    let t = Scratch::new("hidden");
    t.fixtures();
    let source = t.input("hidden.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new(&t.dir, None);
    for (category, tokens, forbid) in CATEGORIES {
        let s = w.open(&source);
        let r = w.privacy(&s, json!({"kind":"privacy.remove_hidden","categories":[category]}));
        let result = ok(&r);
        // The verified copy lists what was removed.
        if !tokens.is_empty() {
            let listed = result["privacy_report"]["removed"].as_array().unwrap_or_else(|| panic!("{r}"));
            assert!(listed.iter().any(|e| e["category"] == *category && e["count"].as_u64().unwrap() > 0), "{category}: {listed:?}");
        }
        let out = t.dir.join(format!("out-{category}.pdf"));
        ok(&w.export(&s, &out));
        let mut absent: Vec<String> = tokens.iter().map(|x| tok(x)).collect();
        absent.push(tok("OLD")); // the prior incremental revision
        let v = violations(&t.dir, &out, json!({"absent":absent,"forbid":forbid,"single_revision":true,"present":["KEEP-ME-VISIBLE"]}));
        assert!(v.is_empty(), "{category}: {v:#?}");
        w.call("close_document", Some(&s), json!({"disposition":"discard"}), None);
    }
    assert_eq!(std::fs::read(&source).unwrap(), original, "the source is never written");
}

#[test]
fn all_categories_and_an_info_edit_remove_every_secret_and_keep_the_visible_page() {
    let t = Scratch::new("all");
    t.fixtures();
    let source = t.input("hidden.pdf");
    let mut w = Worker::new(&t.dir, None);
    let s = w.open(&source);
    let all: Vec<&str> = CATEGORIES.iter().map(|c| c.0).collect();
    ok(&w.privacy(&s, json!({"kind":"privacy.remove_hidden","categories":all})));
    let out = t.dir.join("all.pdf");
    ok(&w.export(&s, &out));
    let v = violations(
        &t.dir,
        &out,
        // The visible layer's OCG stays with its text (present below); the hidden layer's content and name must be gone.
        json!({"absent":[SENTINEL,"Secret layer"],"forbid":["EmbeddedFile","EmbeddedFiles","EF","JavaScript","JS","Metadata","Info","Text","Popup","FileAttachment","Link","Outlines","PieceInfo","Prev"],
               "single_revision":true,"present":["KEEP-ME-VISIBLE","VISIBLE-LAYER-TEXT"]}),
    );
    assert!(v.is_empty(), "{v:#?}");
    // Edit Info: only the supplied field survives, and the old Info and every XMP packet are gone.
    let s = w.open(&source);
    ok(&w.privacy(&s, json!({"kind":"privacy.metadata","fields":{"Title":"Anonymous"}})));
    let out = t.dir.join("meta.pdf");
    ok(&w.export(&s, &out));
    let v = violations(
        &t.dir,
        &out,
        json!({"absent":[tok("AUTHOR"),tok("AUTHOROLD"),tok("CREATOR"),tok("XMP"),tok("IMGXMP"),tok("PAGEXMP"),tok("OLD")],
               "forbid":["Metadata"],"info_equals":{"Title":"Anonymous"},"single_revision":true,"present":["KEEP-ME-VISIBLE"]}),
    );
    assert!(v.is_empty(), "{v:#?}");
    // Clearing everything leaves no Info at all.
    let s = w.open(&source);
    ok(&w.privacy(&s, json!({"kind":"privacy.metadata","fields":{}})));
    let out = t.dir.join("meta-empty.pdf");
    ok(&w.export(&s, &out));
    let v = violations(&t.dir, &out, json!({"absent":[tok("AUTHOR"),tok("XMP")],"forbid":["Info","Metadata"],"single_revision":true}));
    assert!(v.is_empty(), "{v:#?}");
}

#[test]
fn redaction_destroys_text_images_vectors_forms_annotations_fields_and_old_revisions() {
    let t = Scratch::new("redact");
    let marks = t.fixtures()["marks"].clone();
    let source = t.input("redact.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new(&t.dir, None);
    let s = w.open(&source);
    let regions: Vec<Value> = marks.as_array().unwrap().iter().map(|m| json!({"page":m["page"],"rect":m["rect"]})).collect();
    let r = w.privacy(&s, json!({"kind":"privacy.redact","regions":regions}));
    let report = ok(&r)["privacy_report"].clone();
    assert!(report["glyphs"].as_u64().unwrap() > 0 && report["images_removed"].as_u64().unwrap() > 0, "{report}");
    let out = t.dir.join("redacted.pdf");
    ok(&w.export(&s, &out));
    let v = violations(
        &t.dir,
        &out,
        json!({"absent":[SENTINEL],"absent_tokens":["301.37","401.73"],"marks":marks,"single_revision":true,
               "forbid":["Text","Popup","Widget","Thumb","Redact","Prev"],"present":["KEEP-ME-VISIBLE","AFTER-MARK-KEPT"]}),
    );
    assert!(v.is_empty(), "{v:#?}");
    assert_eq!(std::fs::read(&source).unwrap(), original, "the source is never written");
}

#[test]
fn a_pdftex_line_is_redacted_while_the_lines_around_it_stay() {
    let t = Scratch::new("pdftex");
    let src = t.dir.join("tex");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("p.tex"), include_str!("fixtures/privacy_pdftex.tex")).unwrap();
    let compiler = std::env::var_os("DFV_PDFTEX").map(PathBuf::from).unwrap_or_else(|| {
        PathBuf::from(std::env::var_os("HOME").unwrap()).join("texlive-dfv/2026/bin/universal-darwin/pdflatex")
    });
    let built = Command::new(compiler).current_dir(&src).args(["-interaction=nonstopmode", "-halt-on-error", "p.tex"]).output().unwrap();
    assert!(built.status.success(), "synthetic TeX compilation failed");
    let source = src.join("p.pdf");
    let hit: Vec<f64> = serde_json::from_str(&helper(&["locate", source.to_str().unwrap(), &tok("TEX")])).unwrap();
    let rect = json!([hit[0] - 0.5, hit[1], hit[2] + 0.5, hit[3]]);
    let mut w = Worker::new(&t.dir, None);
    let s = w.open(&source);
    ok(&w.privacy(&s, json!({"kind":"privacy.redact","regions":[{"page":0,"rect":rect}]})));
    let out = t.dir.join("tex-redacted.pdf");
    ok(&w.export(&s, &out));
    let v = violations(
        &t.dir,
        &out,
        json!({"absent":[SENTINEL],"marks":[{"page":0,"rect":rect}],"single_revision":true,"present":["KEEP-LINE-ONE","KEEP-LINE-THREE"]}),
    );
    assert!(v.is_empty(), "{v:#?}");
}

/// A case the reader cannot prove safe must be refused by name: nothing changes and no file appears.
/// Redacting it instead is acceptable only if an independent reader then finds nothing under the mark.
#[test]
fn unsafe_redactions_are_refused_by_name_or_independently_clean_never_partial() {
    let t = Scratch::new("refuse");
    t.fixtures();
    let mut w = Worker::new(&t.dir, None);
    let cases: &[(&str, [f64; 4], Option<&str>)] = &[
        ("marked.pdf", [60., 170., 300., 200.], Some("existing_redaction_marks")),
        ("vertical.pdf", [90., 170., 130., 200.], None),
        ("gs_font.pdf", [70., 175., 117., 200.], None),
        ("rotated_text.pdf", [280., 131., 310., 200.], None),
        ("cmap_rksj.pdf", [70., 175., 120., 200.], None),
        ("same_name_fields.pdf", [60., 152., 330., 232.], Some("privacy_unsupported")),
        ("crossing_stroke.pdf", [290., 347., 360., 397.], Some("redaction_graphics_unsupported")),
    ];
    for (name, rect, expected) in cases {
        let source = t.input(name);
        let original = std::fs::read(&source).unwrap();
        let before_files = t.files("in");
        let s = w.open(&source);
        let state = w.state(&s);
        let r = w.privacy(&s, json!({"kind":"privacy.redact","regions":[{"page":0,"rect":rect}]}));
        if r.get("error").is_some() {
            let why = reason(&r);
            assert!(!why.is_empty());
            if let Some(expected) = expected {
                assert_eq!(why, *expected, "{name}: {r}");
            }
            assert_eq!(w.state(&s), state, "{name}: a refusal changes nothing");
            assert_eq!(t.files("in"), before_files, "{name}: a refusal writes no output");
        } else {
            assert!(expected.is_none(), "{name} must be refused");
            let out = t.dir.join(format!("out-{name}"));
            ok(&w.export(&s, &out));
            let v = violations(&t.dir, &out, json!({"absent":[SENTINEL],"marks":[{"page":0,"rect":rect}],"single_revision":true}));
            assert!(v.is_empty(), "{name} was redacted but is not clean (fail-open): {v:#?}");
        }
        assert_eq!(std::fs::read(&source).unwrap(), original, "{name}: the source is never written");
        w.call("close_document", Some(&s), json!({"disposition":"discard"}), None);
    }
}

/// A stroke's painted extent includes line width, caps, joins and the CTM. One that lies wholly under the mark is
/// removed; one that reaches past it is refused by name (or clipped, then independently clean). Never visible ink under
/// the mark with a success report: with the overlay stripped, the render must be bare paper.
#[test]
fn strokes_under_a_mark_are_removed_or_refused_never_left_visible() {
    let t = Scratch::new("strokes");
    let rot90: Vec<f64> = t.fixtures()["rot90_mark"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    let mut w = Worker::new(&t.dir, None);
    let rect = [290., 347., 360., 397.];
    // (fixture, must the rule be removed with success?)
    let cases = [
        ("rule_inside", true),
        ("rule_vertical_inside", true),
        ("rule_scaled_inside", true),
        ("rule_edge_inside", true),
        ("rect_stroked_inside", true),
        ("rule_on_edge", false),
        ("rule_overhang", false),
        ("rule_wide_outside", false),
        // 100 points away: untouched and not refused.
        ("rule_far_outside", true),
        ("rule_inside_rot90", true),
    ];
    for (name, must_succeed) in cases {
        let rect = if name.ends_with("rot90") { [rot90[0], rot90[1], rot90[2], rot90[3]] } else { rect };
        let source = t.input(&format!("{name}.pdf"));
        let s = w.open(&source);
        let state = w.state(&s);
        let r = w.privacy(&s, json!({"kind":"privacy.redact","regions":[{"page":0,"rect":rect}]}));
        if r.get("error").is_some() {
            assert!(!must_succeed, "{name} must be redacted, not refused: {r}");
            assert_eq!(reason(&r), "redaction_graphics_unsupported", "{name}: {r}");
            assert_eq!(w.state(&s), state, "{name}: a refusal changes nothing");
        } else {
            let out = t.dir.join(format!("out-{name}.pdf"));
            ok(&w.export(&s, &out));
            // pdfminer does not read the kept text on a rotated page; the ink check is what matters there.
            let present = if name.ends_with("rot90") { json!([]) } else { json!(["KEEP-ME-VISIBLE"]) };
            let v = violations(&t.dir, &out, json!({"marks":[{"page":0,"rect":rect}],"single_revision":true,"present":present}));
            assert!(v.is_empty(), "{name} was reported redacted but ink remains under the mark: {v:#?}");
        }
        w.call("close_document", Some(&s), json!({"disposition":"discard"}), None);
    }
}

/// A partly covered image keeps its outside samples and has every sample whose centre lies under the mark set to the
/// redaction fill (black). A colour space whose zero sample is not black cannot be cleared that way: refused by name.
#[test]
fn a_partly_covered_image_is_cleared_to_the_redaction_fill_or_refused() {
    let t = Scratch::new("images");
    t.fixtures();
    let mut w = Worker::new(&t.dir, None);
    let rect = [100., 450., 142., 492.];
    for (name, n, clearable) in [("image_rgb", 3, true), ("image_gray", 1, true), ("image_cmyk", 4, false)] {
        let source = t.input(&format!("{name}.pdf"));
        let s = w.open(&source);
        let state = w.state(&s);
        let r = w.privacy(&s, json!({"kind":"privacy.redact","regions":[{"page":0,"rect":rect}]}));
        if clearable {
            assert_eq!(ok(&r)["privacy_report"]["images_cleared"], 1, "{name}: {r}");
            let out = t.dir.join(format!("out-{name}.pdf"));
            ok(&w.export(&s, &out));
            let v = violations(&t.dir, &out, json!({"single_revision":true,"present":["KEEP-ME-VISIBLE"],"image_cleared":{"rect":rect,"n":n}}));
            assert!(v.is_empty(), "{name}: {v:#?}");
        } else {
            assert_eq!(reason(&r), "redaction_image_unsupported", "{name}: {r}");
            assert_eq!(w.state(&s), state, "{name}: a refusal changes nothing");
        }
        w.call("close_document", Some(&s), json!({"disposition":"discard"}), None);
    }
}

// ------------------------------------------------------------------------------- A9 ------
fn recovery_entries(root: &Path) -> Vec<String> {
    let mut v: Vec<_> = std::fs::read_dir(root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}
fn tree_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir).unwrap().map(|e| std::fs::symlink_metadata(e.unwrap().path()).unwrap().len()).sum()
}
fn rotate(w: &mut Worker, s: &str) -> Value {
    let st = w.state(s);
    ok(&w.call("apply_edit", Some(s), json!({"command":{"kind":"page.rotate","pages":[0],"degrees":90,"layout":st["layout"]}}), st["revision"].as_u64()));
    w.state(s)
}

#[test]
fn cleanup_removes_only_confirmed_dead_owner_entries_records_bytes_and_keeps_live_drafts() {
    use std::os::unix::fs::DirBuilderExt;
    let t = Scratch::new("a9");
    t.fixtures();
    let root = t.dir.join("rec");
    std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    let work = t.dir.join("work");
    std::fs::DirBuilder::new().mode(0o700).create(&work).unwrap();
    let (dead_src, live_src) = (t.dir.join("dead.pdf"), t.dir.join("live.pdf"));
    std::fs::copy(t.input("redact.pdf"), &dead_src).unwrap();
    std::fs::copy(t.input("redact.pdf"), &live_src).unwrap();

    // A dirty draft whose owner is then killed (dead), and a dirty draft whose owner stays up (live).
    let mut dead = Worker::new(&work, Some(&root));
    let s = dead.open(&dead_src);
    let dead_state = rotate(&mut dead, &s);
    dead.kill();
    let mut live = Worker::new(&work, Some(&root));
    let ls = live.open(&live_src);
    let live_state = rotate(&mut live, &ls);
    // Distractors that must survive: a corrupt entry of an unknown owner and a plain file.
    let corrupt = root.join(".pdfstudio_2147483646_recovery_corrupt");
    std::fs::create_dir(&corrupt).unwrap();
    std::fs::write(corrupt.join("manifest.json"), "{bad").unwrap();
    std::fs::write(root.join("notes.txt"), "keep").unwrap();
    assert_eq!(recovery_entries(&root).len(), 4);

    // "Restart": a new worker lists only the proven-dead dirty entry.
    let mut w = Worker::new(&work, Some(&root));
    let listed = ok(&w.call("list_recoveries", None, json!({}), None)).clone();
    let records = listed["recoveries"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{listed}");
    let rec = &records[0];
    assert_eq!(rec["current_state_id"], dead_state["current_state_id"]);
    let path = PathBuf::from(rec["path"].as_str().unwrap());
    let size = tree_bytes(&path);
    assert_eq!(rec["bytes"].as_u64(), Some(size));
    let id = rec["backup_id"].as_str().unwrap();
    let approval = json!({"created":rec["created"],"bytes":size,"fingerprint":rec["fingerprint"]});

    // A wrong confirmation, a live owner's entry and a plain delete without confirmation all fail.
    let wrong = w.call("delete_backup", None, json!({"backup_id":id,"cleanup":{"created":rec["created"],"bytes":size + 1,"fingerprint":rec["fingerprint"]}}), None);
    assert_eq!(reason(&wrong), "backup_changed");
    assert!(path.exists());
    let manifest: Value = serde_json::from_slice(&std::fs::read(root.join(recovery_entries(&root).iter().find(|n| !path.ends_with(n) && n.contains("_recovery_") && !n.contains("2147483646")).unwrap()).join("manifest.json")).unwrap()).unwrap();
    let foreign = w.call("delete_backup", None, json!({"backup_id":manifest["backup_id"],"cleanup":approval}), None);
    assert_eq!(reason(&foreign), "unknown_backup", "a live owner's draft is not even listed");

    let done = ok(&w.call("delete_backup", None, json!({"backup_id":id,"cleanup":approval}), None)).clone();
    assert_eq!(done["deleted"], true);
    assert_eq!(done["bytes_reclaimed"].as_u64(), Some(size), "{done}");
    assert!(!path.exists());
    let left = recovery_entries(&root);
    assert_eq!(left.len(), 3, "{left:?}");
    assert!(corrupt.exists() && root.join("notes.txt").exists());

    // The active draft survives the cleanup and recovers after its owner dies.
    live.kill();
    let mut again = Worker::new(&work, Some(&root));
    let listed = ok(&again.call("list_recoveries", None, json!({}), None)).clone();
    let records = listed["recoveries"].as_array().unwrap();
    assert_eq!(records.len(), 1, "{listed}");
    assert_eq!(records[0]["current_state_id"], live_state["current_state_id"]);
    let restored = ok(&again.call("restore_backup", None, json!({"backup_path":records[0]["path"]}), None)).clone();
    assert_eq!(restored["state"]["current_state_id"], live_state["current_state_id"]);
    assert_eq!(restored["state"]["dirty"], true);
    assert_eq!(restored["state"]["can_undo"], true);
    assert!(dead_src.exists() && live_src.exists());
}
