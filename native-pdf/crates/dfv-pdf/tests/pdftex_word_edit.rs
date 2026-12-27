//! LTX-3: words inside a pdfTeX line (one kerned `TJ`, word gaps as numbers) are replaced through the
//! real worker, and the document is read back by reopening the exported file. Fixtures are synthetic
//! (`tests/fixtures/*.tex`, built with pdfTeX; no private content).

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Worker {
    child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    next: u64,
    dir: PathBuf,
}
impl Worker {
    fn new(name: &str) -> Self {
        Self::with_fonts(name, Some(Path::new("")))
    }
    fn with_fonts(name: &str, fonts: Option<&Path>) -> Self {
        let dir = std::env::temp_dir().join(format!("dfv-ltx3-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("rec")).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_dfv-pdf"));
        match fonts {
            Some(path) => command.env("DFV_FONT_DIRS", path),
            None => command.env_remove("DFV_FONT_DIRS"),
        };
        let mut child = command
            .arg("--stdio")
            .env("PATH", "/nonexistent")
            .env("TMPDIR", &dir)
            .env("DFV_PDF_RECOVERY_ROOT", dir.join("rec"))
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn dfv-pdf");
        let stdin = child.stdin.take().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            out,
            next: 0,
            dir,
        }
    }
    fn call(
        &mut self,
        method: &str,
        session: Option<&str>,
        params: Value,
        rev: Option<u64>,
    ) -> Value {
        self.next += 1;
        let mut frame =
            json!({"protocol_version":1,"request_id":self.next,"method":method,"params":params});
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
        r["result"]["session_id"]
            .as_str()
            .unwrap_or_else(|| panic!("{r}"))
            .to_owned()
    }
    fn revision(&mut self, s: &str) -> u64 {
        self.call("get_state", Some(s), json!({}), None)["result"]["revision"]
            .as_u64()
            .unwrap()
    }
    /// The page's lines as (text, chars with boxes).
    fn lines(&mut self, s: &str) -> Vec<(String, Vec<Value>)> {
        let r = self.call("get_page_lines", Some(s), json!({"page_no":0}), None);
        r["result"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| {
                let chars = l["chars"].as_array().unwrap().clone();
                (
                    chars.iter().map(|c| c["c"].as_str().unwrap()).collect(),
                    chars,
                )
            })
            .collect()
    }
    /// Probe the middle of `word` and ask for `new` in its place; returns the apply answer.
    fn replace(&mut self, s: &str, word: &str, new: &str, whole_line: bool) -> Value {
        let lines = self.lines(s);
        let (text, chars) = lines
            .iter()
            .find(|(t, _)| t.contains(word))
            .expect("line with the word");
        // A char index, not a byte offset: formulas put multibyte symbols before the word.
        let at = text[..text.find(word).unwrap()].chars().count() + word.chars().count() / 2;
        let b = &chars[at]["bbox"];
        let (x, y) = (
            (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.,
            (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.,
        );
        let probe = self.call("probe_text", Some(s), json!({"page":0,"x":x,"y":y}), None);
        if probe.get("error").is_some() {
            return probe;
        }
        let mut command = json!({"kind":"text.replace","page":0,"x":x,"y":y,"geo":probe["result"]["geo"],"new_text":new,"allow_shift":true});
        if !whole_line {
            command["expect_old"] = json!(word);
        }
        let rev = self.revision(s);
        self.call(
            "apply_edit",
            Some(s),
            json!({ "command": command }),
            Some(rev),
        )
    }
    fn export(&mut self, s: &str, name: &str) -> PathBuf {
        let target = self.dir.join(name);
        let rev = self.revision(s);
        let r = self.call(
            "export_verified",
            Some(s),
            json!({"destination": &target}),
            Some(rev),
        );
        assert!(r.get("error").is_none(), "{r}");
        target
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[test]
fn qualified_inline_and_separate_markers_stay_editable_beside_pdftex_support() {
    for (name, body) in [
        ("legacy_markers.pdf", "Numbered source item."),
        ("legacy_marker_separate.pdf", "Separately positioned body."),
    ] {
        let source = fixture(name);
        let original = std::fs::read(&source).unwrap();
        let mut w = Worker::new(name);
        let s = w.open(&source);
        let before = w.lines(&s);
        let (_, chars) = before.iter().find(|(text, _)| text.contains(body)).unwrap();
        let b = &chars[chars.len() / 2]["bbox"];
        let (x, y) = (
            (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.,
            (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.,
        );
        let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
        assert_eq!(
            probe["result"]["marker"],
            json!({"text":"1.","kind":"number"}),
            "{probe}"
        );
        let revision = w.revision(&s);
        let result = w.call(
            "apply_edit",
            Some(&s),
            json!({"command":{
                "kind":"list.remove_marker","page":0,"x":x,"y":y,"geo":probe["result"]["geo"]
            }}),
            Some(revision),
        );
        assert!(result.get("error").is_none(), "{result}");
        let out = w.export(&s, "without-marker.pdf");
        let after = texts(&mut w, &out);
        assert_eq!(after[0], body);
        let before_text: Vec<_> = before.iter().map(|(t, _)| t.clone()).collect();
        assert!(before_text[0].contains(body));
        assert_eq!(&after[1..], &before_text[1..]);
        assert_eq!(std::fs::read(&source).unwrap(), original);
    }
}
fn texts(w: &mut Worker, path: &Path) -> Vec<String> {
    let s = w.open(path);
    let lines = w.lines(&s).into_iter().map(|(t, _)| t).collect();
    w.call(
        "close_document",
        Some(&s),
        json!({"disposition":"discard"}),
        None,
    );
    lines
}
fn reason(v: &Value) -> &str {
    v["error"]["reason"]
        .as_str()
        .unwrap_or_else(|| panic!("expected a refusal: {v}"))
}

#[test]
fn a_word_a_line_start_and_a_whole_line_are_replaced_with_the_kerning_around_them_kept() {
    let source = fixture("pdftex_kerned.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("words");
    let before = texts(&mut w, &source);
    assert_eq!(before.len(), 3, "{before:?}");
    let s = w.open(&source);
    // A word in the middle of the first line.
    let r = w.replace(&s, "longer", "larger", false);
    assert!(r.get("error").is_none(), "{r}");
    let edited = w.export(&s, "word.pdf");
    let after = texts(&mut w, &edited);
    assert_eq!(after[0], before[0].replace("longer", "larger"));
    assert_eq!(after[1..], before[1..], "other lines are untouched");
    // Undo gives the original lines back; the source file never changed.
    let rev = w.revision(&s);
    let undo = w.call(
        "undo",
        Some(&s),
        json!({"change_id": r["result"]["change_id"]}),
        Some(rev),
    );
    assert!(undo.get("error").is_none(), "{undo}");
    let back = w.export(&s, "undone.pdf");
    assert_eq!(texts(&mut w, &back), before);
    // The first word of a line, then the whole line (words reversed).
    let r = w.replace(&s, "Kerning", "Kerned", false);
    assert!(r.get("error").is_none(), "{r}");
    let r = w.replace(&s, "A second", "line second short A", true);
    assert!(r.get("error").is_none(), "{r}");
    let edited = w.export(&s, "start-and-line.pdf");
    let after = texts(&mut w, &edited);
    assert_eq!(after[0], before[0].replace("Kerning", "Kerned"));
    assert_eq!(after[2], "line second short A");
    assert_eq!(
        std::fs::read(&source).unwrap(),
        original,
        "the source PDF is never written"
    );
}

#[test]
fn letters_the_font_subset_lacks_and_a_line_that_would_overrun_are_refused_by_name() {
    let source = fixture("pdftex_kerned.pdf");
    let mut w = Worker::new("refusals");
    let s = w.open(&source);
    assert_eq!(
        reason(&w.replace(&s, "longer", "漢ebra", false)),
        "missing_glyph"
    );
    // The first line fills the column; a longer word cannot be carried past its right edge.
    assert_eq!(
        reason(&w.replace(&s, "longer", "longerwordsgapwhile", false)),
        "text_edit_overrun"
    );
    assert_eq!(w.revision(&s), 0, "a refusal changes nothing");
    // `q` has a code in the shared encoding but no outline in this face's subset: the outline is added.
    let q = w.replace(&s, "longer", "lqnger", false);
    assert!(q.get("error").is_none(), "{q}");
    let out = w.export(&s, "lqnger.pdf");
    assert!(texts(&mut w, &out).iter().any(|t| t.contains("lqnger")));
}

#[test]
fn a_line_with_a_ligature_opens_and_edits_around_it_and_takes_a_typed_f() {
    let source = fixture("pdftex_ligature.pdf");
    let mut w = Worker::new("ligature");
    let s = w.open(&source);
    let r = w.replace(&s, "slowly", "slowest", false);
    assert!(r.get("error").is_none(), "{r}");
    // The subset keeps the fl ligature but no plain f.
    let f = w.replace(&s, "cold", "fold", false);
    assert!(f.get("error").is_none(), "{f}");
    let out = w.export(&s, "fold.pdf");
    assert!(texts(&mut w, &out).iter().any(|t| t.contains("fold")));
}

#[test]
fn a_heading_and_a_displayed_equation_are_not_joined_to_the_text_beside_them() {
    let mut w = Worker::new("parted");
    let s = w.open(&fixture("pdftex_parted.pdf"));
    for (word, other) in [("estimator", "Consider"), ("numerator", "estimator"), ("augmented", "more")] {
        let lines = w.lines(&s);
        let (text, chars) = lines.iter().find(|(t, _)| t.contains(word)).unwrap();
        let b = &chars[text[..text.find(word).unwrap()].chars().count() + 2]["bbox"];
        let (x, y) = (b[0].as_f64().unwrap() + 1., (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.);
        let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
        let text = probe["result"]["paragraph"]["text"].as_str().unwrap_or("");
        assert!(!text.contains(other), "{word}: {text}");
    }
}

#[test]
fn a_title_sharing_its_baseline_with_a_page_number_is_rewritten() {
    let source = fixture("pdftex_footer.pdf");
    let mut w = Worker::new("footer");
    let s = w.open(&source);
    let b = &w.lines(&s)[0].1[3]["bbox"];
    let x = (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.;
    let y = (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.;
    let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
    let text = probe["result"]["paragraph"]["text"].as_str().unwrap().replace("Quantitative", "Quantitativeev");
    let rev = w.revision(&s);
    let r = w.call(
        "apply_edit",
        Some(&s),
        json!({"command":{"kind":"text.reflow","page":0,"x":x,"y":y,"geo":probe["result"]["geo"],"new_text":text}}),
        Some(rev),
    );
    assert!(r.get("error").is_none(), "{r}");
}

#[test]
fn text_beside_or_inside_a_plain_rectangle_clip_is_edited() {
    let mut w = Worker::new("clips");
    let s = w.open(&fixture("pdftex_clip.pdf"));
    let r = w.replace(&s, "longer", "larger", false);
    assert!(r.get("error").is_none(), "{r}");
    let t = w.open(&fixture("pdftex_clip_text.pdf"));
    // Text inside a rectangle clip is edited too, and nothing else on the page changes.
    let before = w.lines(&t).into_iter().map(|(x, _)| x).collect::<Vec<_>>();
    let r = w.replace(&t, "longer", "larger", false);
    assert!(r.get("error").is_none(), "{r}");
    let after = w.lines(&t).into_iter().map(|(x, _)| x).collect::<Vec<_>>();
    let want = before.iter().map(|x| x.replace("longer", "larger")).collect::<Vec<_>>();
    assert_eq!(after, want);
}

fn right_edge(w: &mut Worker, s: &str, line: usize) -> f64 {
    let lines = w.lines(s);
    lines[line].1.last().unwrap()["bbox"][2].as_f64().unwrap()
}

#[test]
fn a_justified_line_keeps_its_width_when_a_word_gets_shorter_or_a_little_longer() {
    // LTX-5: the word gaps of a line that fills the column are rescaled like TeX's glue, so the
    // line still ends at the column edge and nothing after it moves.
    let source = fixture("pdftex_kerned.pdf");
    let mut w = Worker::new("justify");
    let s = w.open(&source);
    let edge = right_edge(&mut w, &s, 0);
    let before = w.lines(&s).into_iter().map(|(t, _)| t).collect::<Vec<_>>();
    for (old, new) in [("longer", "long"), ("writes", "wrote"), ("every", "each")] {
        let r = w.replace(&s, old, new, false);
        assert!(r.get("error").is_none(), "{old}->{new}: {r}");
        assert!(
            (right_edge(&mut w, &s, 0) - edge).abs() < 0.05,
            "{old}->{new} moved the line end"
        );
        let rev = w.revision(&s);
        let u = w.call(
            "undo",
            Some(&s),
            json!({"change_id": r["result"]["change_id"]}),
            Some(rev),
        );
        assert!(u.get("error").is_none(), "{u}");
    }
    assert_eq!(
        w.lines(&s).into_iter().map(|(t, _)| t).collect::<Vec<_>>(),
        before
    );
    // A word far too long for the gaps to absorb is still refused, never squeezed.
    let r = w.replace(&s, "longer", "togetherwordstogetherwordstogether", false);
    assert_eq!(reason(&r), "text_edit_overrun", "{r}");
}

#[test]
fn a_click_on_a_formula_is_refused_by_name_and_leaves_the_document_alone() {
    let source = fixture("pdftex_math.pdf");
    let mut w = Worker::new("formula");
    let s = w.open(&source);
    // A Greek letter (math font), the script digit after it, and a summation sign.
    for glyph in ["σ", "∑"] {
        let r = w.replace(&s, glyph, "x", false);
        assert_eq!(reason(&r), "formula_not_editable", "{glyph}: {r}");
        assert!(r["error"]["message"].as_str().unwrap().contains("formula"));
    }
    assert!(
        !w.call("get_state", Some(&s), json!({}), None)["result"]["dirty"]
            .as_bool()
            .unwrap_or(false)
    );
}

#[test]
fn text_beside_an_inline_formula_is_still_edited_and_the_formula_survives() {
    let source = fixture("pdftex_math.pdf");
    let mut w = Worker::new("beside");
    let before = texts(&mut w, &source);
    let s = w.open(&source);
    let r = w.replace(&s, "variance", "spread", false);
    assert!(r.get("error").is_none(), "{r}");
    let edited = w.export(&s, "beside.pdf");
    let after = texts(&mut w, &edited);
    assert_eq!(after.len(), before.len());
    assert!(
        after.iter().any(|t| t.contains("The spread is")),
        "{after:?}"
    );
    let formula = |lines: &[String]| {
        lines
            .iter()
            .flat_map(|t| t.chars())
            .filter(|c| "σ∑¯=".contains(*c))
            .collect::<String>()
    };
    assert_eq!(
        formula(&after),
        formula(&before),
        "the formula glyphs are unchanged"
    );
}

#[test]
fn the_fraction_of_the_formula_below_does_not_move_with_a_word_edit() {
    let source = fixture("pdftex_display.pdf");
    let mut w = Worker::new("display");
    let s = w.open(&source);
    let before = w.lines(&s);
    let r = w.replace(&s, "with", "withht", false);
    assert!(r.get("error").is_none(), "{r}");
    let edited = w.export(&s, "display.pdf");
    let s = w.open(&edited);
    let after = w.lines(&s);
    assert!(after.iter().any(|(t, _)| t.contains("iid withht")), "{after:?}");
    // The formula's pieces, numerator included, keep their places; only the edited line's own pieces move.
    let boxes = |lines: &[(String, Vec<Value>)]| {
        lines
            .iter()
            .filter(|(t, _)| t.contains('\u{221a}') || t.starts_with('n'))
            .flat_map(|(_, chars)| chars.iter().map(|c| c["bbox"].to_string()))
            .collect::<Vec<_>>()
    };
    assert!(!boxes(&before).is_empty());
    assert_eq!(boxes(&after), boxes(&before));
}

#[test]
fn a_script_sized_digit_beside_text_is_a_formula_run_too() {
    let source = fixture("pdftex_math.pdf");
    let mut w = Worker::new("script");
    let s = w.open(&source);
    // The only "2" on the page is the exponent of sigma.
    let r = w.replace(&s, "2", "3", false);
    assert_eq!(reason(&r), "formula_not_editable", "{r}");
}

#[test]
fn licensed_cff_subset_extends_for_word_edit() {
    let fonts = Path::new(&std::env::var_os("HOME").unwrap()).join("texlive-dfv/2026/texmf-dist/fonts/opentype/public/tex-gyre");
    let fonts = std::env::var_os("DFV_PDF_CFF_FIXTURES").map(std::path::PathBuf::from).unwrap_or(fonts);
    if !fonts.join("texgyrepagella-regular.otf").is_file() { eprintln!("local licensed CFF fixture unavailable"); return; }
    let source = fixture("cff_subset.pdf");
    let original = std::fs::read(&source).unwrap();
    let override_fonts = std::env::var_os("DFV_PDF_CFF_FIXTURES").map(std::path::PathBuf::from);
    let mut w = Worker::with_fonts("cff-extension", override_fonts.as_deref());
    let s = w.open(&source);
    let answer = w.replace(&s, "Alpha", "Alz", false);
    assert!(answer.get("error").is_none(), "{answer}");
    let out = w.export(&s, "cff-extended.pdf");
    assert_eq!(texts(&mut w, &out), vec!["Alz test"]);
    assert_eq!(std::fs::read(&source).unwrap(), original);
    if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
        std::fs::copy(&out, Path::new(&dir).join("cff-extended.pdf")).unwrap();
    }
}

#[test]
fn licensed_type1_subset_extends_for_word_edit() {
    let fonts = Path::new(&std::env::var_os("HOME").unwrap()).join("texlive-dfv/2026/texmf-dist/fonts/type1/public/amsfonts/cm");
    let fonts = std::env::var_os("DFV_PDF_TYPE1_FIXTURES").map(std::path::PathBuf::from).unwrap_or(fonts);
    if !fonts.join("cmbx10.pfb").is_file() { eprintln!("local licensed Type1 fixture unavailable"); return; }
    let source = fixture("pdftex_subset.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::with_fonts("type1-extension", Some(&fonts));
    let before = texts(&mut w, &source);
    let s = w.open(&source);
    let answer = w.replace(&s, "heading", "headm", false);
    assert!(answer.get("error").is_none(), "{answer}");
    let out = w.export(&s, "type1-extended.pdf");
    let after = texts(&mut w, &out);
    assert_eq!(after[2], before[2].replace("heading", "headm"));
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1], before[1]);
    assert_eq!(after[3], before[3]);
    assert_eq!(std::fs::read(&source).unwrap(), original);
    if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
        std::fs::copy(&out, Path::new(&dir).join("type1-extended.pdf")).unwrap();
    }
}

/// LTX-4: every face in a pdfTeX file embeds only the glyphs it draws, so a letter another face holds can still be
/// missing from the face being edited. Drawing it would show nothing, so the edit is refused by name, lists the
/// letters and the face, and leaves the document and the source file alone; a letter the subset holds is accepted.
#[test]
fn a_letter_missing_from_the_edited_faces_subset_is_refused_with_its_name_and_face() {
    let source = fixture("pdftex_subset.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("subset");
    let before = texts(&mut w, &source);
    let s = w.open(&source);
    // No subset and no matching face holds these letters; each refusal names the letters and the face. The words are the first run of their line, where word edits apply.
    for (word, new, missing, face) in [
        ("heading", "head漢ng", json!(["漢"]), "CMBX10"),
        ("leading", "漢eading", json!(["漢"]), "CMTI10"),
        ("leading", "lea字ing", json!(["字"]), "CMTI10"),
        // Words in a later run of a mixed-font line are checked against that run's own face.
        ("italic", "it漢lic", json!(["漢"]), "CMTI10"),
        ("bold", "bo漢d", json!(["漢"]), "CMBX10"),
    ] {
        let r = w.replace(&s, word, new, false);
        assert_eq!(reason(&r), "missing_glyph", "{word}->{new}: {r}");
        assert_eq!(
            r["error"]["details"]["missing"], missing,
            "{word}->{new}: {r}"
        );
        let font = r["error"]["details"]["font"].as_str().unwrap();
        assert!(font.contains(face), "{word}->{new}: {font}");
    }
    assert_eq!(w.revision(&s), 0, "a refusal changes nothing");
    // The same letters inside the subsets are fine, and the text read back is exactly what was typed.
    for (word, new) in [
        ("heading", "hailing"),
        ("leading", "reading"),
        ("italic", "itlaic"),
        ("bold", "bald"),
    ] {
        let r = w.replace(&s, word, new, false);
        assert!(r.get("error").is_none(), "{word}->{new}: {r}");
    }
    let out = w.export(&s, "subset.pdf");
    // An independent reader (PyMuPDF) checks this copy when the evidence directory is set.
    if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
        std::fs::copy(&out, Path::new(&dir).join("subset-edited.pdf")).unwrap();
    }
    let after = texts(&mut w, &out);
    assert_eq!(before.len(), 4, "{before:?}");
    assert_eq!(after[1], before[1], "the untouched line stays as it was");
    assert_eq!(after[2], before[2].replace("heading", "hailing"));
    assert_eq!(after[3], before[3].replace("leading", "reading"));
    // Words inside the middle of the first line, in the italic and bold runs, were replaced in place.
    let first = before[0]
        .replace("italic", "itlaic")
        .replace("bold", "bald");
    assert_eq!(after[0], first);
    assert_eq!(
        std::fs::read(&source).unwrap(),
        original,
        "the source PDF is never written"
    );
}

/// A longer first word pushes the rest of its line along, the separately drawn footnote mark included; it used to run
/// into the mark and was refused.
#[test]
fn a_longer_word_moves_the_footnote_mark_after_its_line() {
    let source = fixture("pdftex_table.pdf");
    let mut w = Worker::new("readback");
    let s = w.open(&source);
    let probe = w.call(
        "probe_text",
        Some(&s),
        json!({"page":0,"x":116.44,"y":206.835}),
        None,
    );
    let left = |v: &Value| v[0]["bbox"][0].as_f64().unwrap();
    let before = w.lines(&s);
    let command = json!({"kind":"text.replace","page":0,"x":116.44,"y":206.835,"geo":probe["result"]["geo"],"new_text":"note","expect_old":"A"});
    let rev = w.revision(&s);
    let r = w.call(
        "apply_edit",
        Some(&s),
        json!({ "command": command }),
        Some(rev),
    );
    assert_eq!(
        probe["result"]["text"],
        "A closing sentence cites a second note."
    );
    assert!(r.get("error").is_none(), "{r}");
    let delta = r["result"]["delta"].as_f64().unwrap();
    assert!(delta > 5., "{r}");
    let after = w.lines(&s);
    assert_eq!(before.len(), after.len());
    let mut moved = vec![];
    for ((a, aw), (b, bw)) in before.iter().zip(&after) {
        let (aw, bw) = (json!(aw), json!(bw));
        if a != b {
            assert_eq!(*b, a.replacen("A closing", "note closing", 1));
        } else if (left(&aw) - left(&bw)).abs() > 0.01 {
            assert!((left(&bw) - left(&aw) - delta).abs() < 0.06, "{a}");
            moved.push(a.clone());
        }
    }
    assert!(moved.len() <= 1, "only the footnote mark moves: {moved:?}");
}

#[test]
fn justified_pdftex_paragraph_refills_repeatedly_and_retains_its_source_identity() {
    let source = fixture("pdftex_paragraph.pdf");
    let bytes = std::fs::read(&source).unwrap();
    let mut w = Worker::new("paragraph-refill");
    let mut s = w.open(&source);
    let lines = w.lines(&s);
    let b = &lines[0].1[5]["bbox"];
    let x = (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.;
    let y = (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.;
    let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
    assert_eq!(probe["result"]["paragraph"]["align"], "justify", "{probe}");
    let original = probe["result"]["paragraph"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    let prepared = w.call(
        "prepare_edit",
        Some(&s),
        json!({"page":0,"x":x,"y":y,
        "geo":probe["result"]["geo"],"new_text":original,"allow_growth":false}),
        None,
    );
    assert!(
        prepared["result"]["token"].is_string(),
        "initial preview: {prepared}"
    );
    w.call(
        "cancel_edit",
        Some(&s),
        json!({"token":prepared["result"]["token"]}),
        None,
    );
    assert_eq!(
        w.revision(&s),
        0,
        "preparing/cancelling never changes the document"
    );
    let longer = format!("{original} The quick brown fox jumps over the lazy dog.");
    let shorter = "The quick brown fox jumps over the lazy dog while a vexing wizard quickly judges five boxing marathons for the final prize.".to_owned();
    for (index, text) in [longer, shorter, original].into_iter().enumerate() {
        let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
        let rev = w.revision(&s);
        let command = json!({"kind":"text.reflow","page":0,"x":x,"y":y,
            "geo":probe["result"]["geo"],"new_text":text,"allow_growth":true});
        let r = w.call(
            "apply_edit",
            Some(&s),
            json!({"command":command}),
            Some(rev),
        );
        assert!(r.get("error").is_none(), "cycle {index}: {r}");
        let out = w.export(&s, &format!("paragraph-{index}.pdf"));
        if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
            std::fs::copy(&out, Path::new(&dir).join(format!("paragraph-{index}.pdf"))).unwrap();
        }
        let reopened = w.open(&out);
        let again = w.call("probe_text", Some(&reopened), json!({"page":0,"x":x,"y":y}), None);
        assert_eq!(again["result"]["paragraph"]["text"], text, "{again}");
        for (method, suffix) in [("undo", "undo"), ("redo", "redo")] {
            let rev = w.revision(&s);
            let answer = w.call(
                method,
                Some(&s),
                json!({"change_id":r["result"]["change_id"]}),
                Some(rev),
            );
            assert!(answer.get("error").is_none(), "{answer}");
            let out = w.export(&s, &format!("paragraph-{index}-{suffix}.pdf"));
            if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
                std::fs::copy(
                    &out,
                    Path::new(&dir).join(format!("paragraph-{index}-{suffix}.pdf")),
                )
                .unwrap();
            }
        }
        w.call(
            "close_document",
            Some(&s),
            json!({"disposition":"discard"}),
            None,
        );
        s = reopened;
    }
    assert_eq!(std::fs::read(source).unwrap(), bytes);
}

/// The probe at the third character of `key` on the line that holds it, with that point.
fn probe_word(w: &mut Worker, s: &str, key: &str) -> (f64, f64, Value) {
    let lines = w.lines(s);
    let (text, chars) = lines
        .iter()
        .find(|(t, _)| t.contains(key))
        .unwrap_or_else(|| panic!("{key} in {:?}", lines.iter().map(|l| &l.0).collect::<Vec<_>>()));
    let at = text[..text.find(key).unwrap()].chars().count() + 2;
    let b = &chars[at]["bbox"];
    let (x, y) = (
        (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.,
        (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.,
    );
    let probe = w.call("probe_text", Some(s), json!({"page":0,"x":x,"y":y}), None);
    (x, y, probe)
}

#[test]
fn a_symbol_face_list_marker_stays_while_its_item_is_rewritten() {
    let source = fixture("pdftex_markers.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("markers");
    let s = w.open(&source);
    let before = w.lines(&s);
    let (x, y, probe) = probe_word(&mut w, &s, "A star marker");
    let old = probe["result"]["paragraph"]["text"].as_str().expect("paragraph").to_owned();
    assert!(old.starts_with("A star marker"), "{old}");
    let new = old.replace("second line", "line");
    let rev = w.revision(&s);
    let r = w.call(
        "apply_edit",
        Some(&s),
        json!({"command":{"kind":"text.reflow","page":0,"x":x,"y":y,
            "geo":probe["result"]["geo"],"new_text":new,"allow_growth":true}}),
        Some(rev),
    );
    assert!(r.get("error").is_none(), "{r}");
    let out = w.export(&s, "item.pdf");
    if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
        std::fs::copy(&out, Path::new(&dir).join("markers-item.pdf")).unwrap();
    }
    let reopened = w.open(&out);
    let after = w.lines(&reopened);
    // The reader may join a marker to the text beside it; compare the marker glyphs by their boxes.
    let stars = |lines: &[(String, Vec<Value>)]| {
        let mut boxes: Vec<String> = lines
            .iter()
            .flat_map(|l| l.1.iter())
            .filter(|c| c["c"] == "\u{22c6}")
            .map(|c| c["bbox"].to_string())
            .collect();
        boxes.sort();
        boxes
    };
    assert_eq!(stars(&before).len(), 2, "the item's star and the mixed item's star");
    assert_eq!(stars(&after), stars(&before), "no marker moved, redrawn or dropped");
    // Every other line of the page is as it was; the item's rows are the only ones that differ.
    let text = |l: &(String, Vec<Value>)| l.0.trim_start_matches("\u{22c6}").trim().to_owned();
    let (was, now): (Vec<_>, Vec<_>) = (before.iter().map(text).collect(), after.iter().map(text).collect());
    let new_rows: Vec<_> = now.iter().filter(|t| !was.contains(t)).cloned().collect();
    // A row the edit does not reach stays as it was drawn.
    assert!(!new_rows.is_empty() && new.ends_with(&new_rows.join(" ")), "{new_rows:?}");
    assert_eq!(now.len(), was.len(), "no other line appeared or went");
    // The rewritten item reads back as one paragraph, still hanging beside its marker.
    let (_, _, again) = probe_word(&mut w, &reopened, "A star marker");
    assert_eq!(again["result"]["paragraph"]["text"], new, "{again}");
    // An item with an inline bold word is rewritten row by row; its marker is not part of the text.
    let (x, y, probe) = probe_word(&mut w, &s, "word makes");
    let old = probe["result"]["paragraph"]["text"].as_str().expect("paragraph").to_owned();
    assert!(old.starts_with("A bold word"), "{old}");
    let new = old.replace("makes", "made");
    let held = stars(&w.lines(&s));
    let rev = w.revision(&s);
    let r = w.call(
        "apply_edit",
        Some(&s),
        json!({"command":{"kind":"text.reflow","page":0,"x":x,"y":y,
            "geo":probe["result"]["geo"],"new_text":new,"allow_growth":false}}),
        Some(rev),
    );
    assert!(r.get("error").is_none(), "{r}");
    assert_eq!(stars(&w.lines(&s)), held, "no marker moved, redrawn or dropped");
    let (_, _, again) = probe_word(&mut w, &s, "word made");
    assert_eq!(again["result"]["paragraph"]["text"], new, "{again}");
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn pdftex_refill_keeps_growth_obstacle_and_missing_glyph_refusals() {
    let source = fixture("pdftex_paragraph.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("paragraph-refusals");
    let s = w.open(&source);
    let lines = w.lines(&s);
    let b = &lines[0].1[5]["bbox"];
    let x = (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.;
    let y = (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.;
    let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
    let text = probe["result"]["paragraph"]["text"].as_str().unwrap();
    for (new_text, growth, expected) in [
        (format!("{text} 漢"), true, "missing_glyph"),
        (
            format!("{text} {text} {text}"),
            false,
            "paragraph_growth_required",
        ),
        (format!("{text} {text} {text}"), true, "paragraph_obstacle"),
    ] {
        let command = json!({"kind":"text.reflow","page":0,"x":x,"y":y,
            "geo":probe["result"]["geo"],"new_text":new_text,"allow_growth":growth});
        let r = w.call("apply_edit", Some(&s), json!({"command":command}), Some(0));
        assert_eq!(reason(&r), expected, "{r}");
        assert_eq!(w.revision(&s), 0);
    }
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn unmatched_table_rows_and_script_marks_refuse_both_probe_and_direct_edits() {
    let source = fixture("pdftex_table.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("unmatched-and-scripts");
    let s = w.open(&source);
    let overlay = w.call("get_page_text", Some(&s), json!({"page_no":0}), None);
    let mut checked = 0;
    for span in overlay["result"]["spans"].as_array().unwrap() {
        let reason = if span["bbox"].is_null() {
            "overlay_source_mismatch"
        } else if span["size"].as_f64().unwrap() < 6.0 {
            "formula_not_editable"
        } else {
            continue;
        };
        let b = if span["bbox"].is_null() {
            &span["source_box"]
        } else {
            &span["bbox"]
        };
        let x = (b[0].as_f64().unwrap() + b[2].as_f64().unwrap()) / 2.;
        let y = (b[1].as_f64().unwrap() + b[3].as_f64().unwrap()) / 2.;
        let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
        assert_eq!(self::reason(&probe), reason, "{probe}");
        // A caller bypassing the probe must meet the same refusal without staging a mutation.
        let command = json!({"kind":"text.replace","page":0,"x":x,"y":y,
            "geo":overlay["result"]["geo"],"new_text":"1","allow_shift":true});
        let r = w.call("apply_edit", Some(&s), json!({"command":command}), Some(0));
        assert_eq!(self::reason(&r), reason, "{r}");
        assert_eq!(w.revision(&s), 0);
        checked += 1;
    }
    assert_eq!(
        checked, 5,
        "three unmatched table rows and two script marks"
    );
    assert_eq!(std::fs::read(source).unwrap(), original);
}

#[test]
fn a_separately_placed_footnote_reference_edits_without_changing_the_body() {
    let source = fixture("pdftex_table.pdf");
    let original = std::fs::read(&source).unwrap();
    let mut w = Worker::new("footnote-reference");
    let before = texts(&mut w, &source);
    let s = w.open(&source);
    let (x, y) = (223.175, 101.925);
    let probe = w.call("probe_text", Some(&s), json!({"page":0,"x":x,"y":y}), None);
    assert_eq!(probe["result"]["text"], "1", "{probe}");
    let command = json!({"kind":"text.replace","page":0,"x":x,"y":y,
        "geo":probe["result"]["geo"],"expect_old":"1","new_text":"2","allow_shift":true});
    let r = w.call("apply_edit", Some(&s), json!({"command":command}), Some(0));
    assert!(r.get("error").is_none(), "{r}");
    let out = w.export(&s, "footnote-reference.pdf");
    if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
        std::fs::copy(&out, Path::new(&dir).join("footnote-reference.pdf")).unwrap();
    }
    let after = texts(&mut w, &out);
    let mut expected = before.clone();
    assert!(expected[1].ends_with('1'), "{expected:?}");
    expected[1].pop();
    expected[1].push('2');
    assert_eq!(after, expected, "only the reference changes");
    for (method, name, expected) in [
        ("undo", "footnote-undo.pdf", &before),
        ("redo", "footnote-redo.pdf", &after),
    ] {
        let rev = w.revision(&s);
        let answer = w.call(
            method,
            Some(&s),
            json!({"change_id":r["result"]["change_id"]}),
            Some(rev),
        );
        assert!(answer.get("error").is_none(), "{answer}");
        let out = w.export(&s, name);
        assert_eq!(&texts(&mut w, &out), expected);
        if let Some(dir) = std::env::var_os("DFV_EVIDENCE_COPY") {
            std::fs::copy(&out, Path::new(&dir).join(name)).unwrap();
        }
    }
    assert_eq!(std::fs::read(source).unwrap(), original);
}

/// Every letter of the page with its place, for telling which lines an edit touched.
fn letters(w: &mut Worker, s: &str) -> Vec<(String, i64, i64)> {
    w.lines(s)
        .iter()
        .flat_map(|l| l.1.iter())
        .filter(|c| c["c"].as_str().is_some_and(|c| !c.trim().is_empty()))
        .map(|c| {
            let at = |i: usize| (c["bbox"][i].as_f64().unwrap() * 10.).round() as i64;
            (c["c"].as_str().unwrap().to_owned(), at(0), at(3))
        })
        .collect()
}
fn reflow(w: &mut Worker, s: &str, key: &str, old: &str, new: &str, grow: bool) -> Value {
    let (x, y, probe) = probe_word(w, s, key);
    let text = probe["result"]["paragraph"]["text"].as_str().unwrap_or_else(|| panic!("{probe}"));
    assert!(text.contains(old), "{text}");
    let rev = w.revision(s);
    w.call(
        "apply_edit",
        Some(s),
        json!({"command":{"kind":"text.reflow","page":0,"x":x,"y":y,"geo":probe["result"]["geo"],
            "new_text":text.replacen(old, new, 1),"allow_growth":grow}}),
        Some(rev),
    )
}

#[test]
fn a_paragraph_drawn_in_touching_pieces_wraps_from_the_changed_line_only() {
    let source = fixture("word_runs.pdf");
    let bytes = std::fs::read(&source).unwrap();
    let mut w = Worker::new("runs");
    let s = w.open(&source);
    let before = letters(&mut w, &s);
    let mut heights: Vec<i64> = before.iter().map(|l| l.2).collect();
    heights.sort_unstable();
    heights.dedup();
    let r = reflow(&mut w, &s, "spread", "spread", "spreading", false);
    assert!(r.get("error").is_none(), "{r}");
    let after = letters(&mut w, &s);
    let row = |all: &[(String, i64, i64)], n: usize| {
        let mut row = all.iter().filter(|l| l.2 == heights[n]).cloned().collect::<Vec<_>>();
        row.sort_by_key(|l| l.1);
        row
    };
    let text = |all: &[(String, i64, i64)], n: usize| {
        row(all, n).into_iter().map(|l| l.0).collect::<String>()
    };
    // The two rows above the change and the paragraphs below are drawn exactly as before.
    for n in [0, 1, 4, 5, 6, 7, 8, 9] {
        assert_eq!(row(&after, n), row(&before, n), "row {n}");
    }
    let joined = text(&after, 2) + &text(&after, 3);
    assert_eq!(joined, (text(&before, 2) + &text(&before, 3)).replace("spread", "spreading"));
    let right = |all: &[(String, i64, i64)], n: usize| row(all, n).last().unwrap().1;
    assert!((right(&after, 2) - right(&before, 0)).abs() < 80, "the row still fills the column");
    // Undo restores the page; a saved copy holds the new text.
    let out = w.export(&s, "runs.pdf");
    let reopened = w.open(&out);
    assert_eq!(letters(&mut w, &reopened), after);
    let rev = w.revision(&s);
    let u = w.call("undo", Some(&s), json!({"change_id": r["result"]["change_id"]}), Some(rev));
    assert!(u.get("error").is_none(), "{u}");
    assert_eq!(letters(&mut w, &s), before);
    assert_eq!(std::fs::read(&source).unwrap(), bytes);
}

#[test]
fn a_paragraph_by_rows_refuses_what_it_would_cover_or_leave_behind() {
    let mut w = Worker::new("runs-refused");
    let s = w.open(&fixture("word_runs.pdf"));
    // More rows need consent first, and then room above the next paragraph.
    let more = "spread quickly and then again through every other bank in the country and beyond";
    let r = reflow(&mut w, &s, "spread", "spread", more, false);
    assert_eq!(reason(&r), "paragraph_growth_required", "{r}");
    let r = reflow(&mut w, &s, "spread", "spread", more, true);
    assert_eq!(reason(&r), "paragraph_obstacle", "{r}");
    assert_eq!(w.revision(&s), 0);
    // The last paragraph but one has a free row below it.
    let r = reflow(&mut w, &s, "exactly", "drawn.", "drawn, down to the very last of them all.", true);
    assert!(r.get("error").is_none(), "{r}");
}

#[test]
fn a_paragraph_by_rows_is_prepared_and_committed_like_any_other() {
    let mut w = Worker::new("runs-prepared");
    let s = w.open(&fixture("word_runs.pdf"));
    let (x, y, probe) = probe_word(&mut w, &s, "shortage");
    let text = probe["result"]["paragraph"]["text"].as_str().unwrap().to_owned();
    let rev = w.revision(&s);
    for new in [text.clone(), text.replace("shortage", "deficiency")] {
        let p = w.call(
            "prepare_edit",
            Some(&s),
            json!({"page":0,"x":x,"y":y,"geo":probe["result"]["geo"],"new_text":new}),
            None,
        );
        assert_eq!(p["result"]["ok"], true, "{p}");
        assert!(p["result"]["preview"]["png"].is_string(), "{p}");
        assert_eq!(p["result"]["layout"]["min_width"], p["result"]["layout"]["max_width"]);
        if new != text {
            let c = w.call(
                "commit_edit",
                Some(&s),
                json!({"token":p["result"]["token"],"geo":p["result"]["geo"]}),
                Some(rev),
            );
            assert!(c.get("error").is_none(), "{c}");
        }
    }
    let (_, _, again) = probe_word(&mut w, &s, "deficiency");
    assert_eq!(again["result"]["paragraph"]["text"], text.replace("shortage", "deficiency"));
}

/// Ten edits in a row in one open document, each taken back before the next. A row that ends after the
/// hyphen of a compound must not leave "credit- default" behind when its parts meet on one row.
#[test]
fn a_paragraph_takes_ten_edits_in_a_row_and_a_compound_stays_one_word() {
    let mut w = Worker::new("compound");
    let s = w.open(&fixture("pdftex_compound.pdf"));
    let text = |w: &mut Worker, key: &str| {
        let (_, _, probe) = probe_word(w, &s, key);
        probe["result"]["paragraph"]["text"].as_str().unwrap_or_default().to_owned()
    };
    let first = text(&mut w, "broad");
    assert!(first.contains("new credit-default swap"), "{first}");
    let mut met = false;
    for (old, new) in [
        ("simpler", "simple"),
        ("quickly", "fast"),
        ("broad and much", "broad"),
        ("contracts", "contractors"),
        ("every bank", "every other bank"),
    ] {
        for (from, to) in [(old, new), (new, old)] {
            let r = reflow(&mut w, &s, "market", from, to, true);
            assert!(r.get("error").is_none(), "{from} -> {to}: {r}");
            let want = if to == old { first.clone() } else { first.replacen(old, new, 1) };
            assert_eq!(text(&mut w, "market"), want, "{from} -> {to}");
            let rows = w.lines(&s);
            assert!(!rows.iter().any(|l| l.0.contains("credit- ")), "{from} -> {to}: {rows:?}");
            met |= rows.iter().any(|l| l.0.contains("credit-default"));
        }
    }
    assert!(met, "some edit brings both parts onto one row");
}

/// Taking words out of a ragged paragraph pulls the next ones up: a short row in its middle would be read
/// as its end, and the next edit would be offered only a part of it.
#[test]
fn a_ragged_paragraph_stays_whole_when_its_rows_get_shorter() {
    let mut w = Worker::new("ragged");
    let s = w.open(&fixture("pdftex_ragged.pdf"));
    let text = |w: &mut Worker| {
        let (_, _, probe) = probe_word(w, &s, "ratio");
        probe["result"]["paragraph"]["text"].as_str().unwrap_or_default().to_owned()
    };
    let first = text(&mut w);
    assert!(first.ends_with("settlement system."), "{first}");
    for (old, new) in [("simple efficiency ratio", "ratio"), ("each participant", "each"), ("all payments", "payments")] {
        for (from, to) in [(old, new), (new, old)] {
            let r = reflow(&mut w, &s, "ratio", from, to, true);
            assert!(r.get("error").is_none(), "{from} -> {to}: {r}");
            let want = if to == old { first.clone() } else { first.replacen(old, new, 1) };
            assert_eq!(text(&mut w), want, "{from} -> {to}");
        }
    }
}

/// Edit, save, open the saved copy and edit the same words again, as someone working on a file does.
#[test]
fn a_saved_paragraph_is_edited_again_from_its_saved_copy() {
    for (file, word, longer) in [
        ("word_runs.pdf", "shortage", "shortcomings"),
        ("word_runs.pdf", "central", "centralised"),
        ("pdftex_paragraph.pdf", "", ""),
        ("pdftex_markers.pdf", "marker", "markers"),
        ("pdftex_fractions.pdf", "household", "households"),
    ] {
        let mut w = Worker::new("again");
        let mut s = w.open(&fixture(file));
        let first = w.lines(&s);
        let (word, longer) = if word.is_empty() {
            let line = first.iter().max_by_key(|l| l.0.len()).unwrap().0.clone();
            let word = line
                .split(' ')
                .filter(|x| x.len() > 5 && x.chars().all(|c| c.is_ascii_lowercase()))
                .next()
                .unwrap()
                .to_owned();
            (word.clone(), format!("{word}{}", &word[word.len() - 1..]))
        } else {
            (word.to_owned(), longer.to_owned())
        };
        let before = letters(&mut w, &s);
        for (round, (old, new)) in [(&word, &longer), (&longer, &word), (&word, &longer)]
            .into_iter()
            .enumerate()
        {
            let r = reflow(&mut w, &s, old, old, new, true);
            assert!(r.get("error").is_none(), "{file} round {round}: {r}");
            let out = w.export(&s, &format!("round{round}.pdf"));
            s = w.open(&out);
            let (_, _, probe) = probe_word(&mut w, &s, new);
            let text = probe["result"]["paragraph"]["text"].as_str().unwrap_or_default();
            assert!(text.contains(new.as_str()), "{file} round {round}: {probe}");
        }
        let count = |all: &[(String, i64, i64)]| {
            let mut all = all.iter().map(|l| l.0.clone()).collect::<Vec<_>>();
            all.sort();
            all.concat().len()
        };
        assert_eq!(count(&letters(&mut w, &s)), count(&before) + longer.len() - word.len(), "{file}");
    }
}

/// Fractions, roots and bars are drawn with a line of their own: it travels with its formula when
/// the words in front of it change.
#[test]
fn a_formula_moves_in_one_piece_with_its_bar_when_words_before_it_change() {
    let source = fixture("pdftex_fractions.pdf");
    let mut w = Worker::new("fractions");
    let s = w.open(&source);
    let before = letters(&mut w, &s);
    let r = reflow(&mut w, &s, "steady", "steady", "steadily falling", false);
    assert!(r.get("error").is_none(), "{r}");
    let out = w.export(&s, "fractions.pdf");
    let s2 = w.open(&out);
    let after = letters(&mut w, &s2);
    assert_eq!(after.len(), before.len() + "steadily falling".len() - 1 - "steady".len());
    // Underlined words take their line along.
    let r = reflow(&mut w, &s2, "paragraph", "paragraph", "paragraph paragraph", false);
    assert!(r.get("error").is_none(), "{r}");
}

/// A line may grow over free paper, not through the edge of a box beside it.
#[test]
fn a_longer_line_stops_at_a_box_edge_beside_it() {
    let mut w = Worker::new("box-edge");
    let s = w.open(&fixture("pdftex_box_edge.pdf"));
    for (word, fits) in [("framed", false), ("second", true)] {
        let (x, y, probe) = probe_word(&mut w, &s, word);
        let text = probe["result"]["text"].as_str().unwrap().to_owned();
        let rev = w.revision(&s);
        let r = w.call(
            "apply_edit",
            Some(&s),
            json!({"command":{"kind":"text.replace","page":0,"x":x,"y":y,"geo":probe["result"]["geo"],
                "expect_old":text,"new_text":text.replace("sentence", "sentence sentence")}}),
            Some(rev),
        );
        assert_eq!(r.get("error").is_none(), fits, "{word}: {r}");
        if !fits {
            assert_eq!(reason(&r), "text_edit_overrun", "{r}");
        }
    }
}

/// The click area of a link goes with the words when a line gets longer before it, and grows with them.
#[test]
fn a_link_follows_its_words_when_the_line_changes() {
    let mut w = Worker::new("line-link");
    let s = w.open(&fixture("pdftex_box_edge.pdf"));
    let area = |w: &mut Worker| {
        let r = w.call("get_page_links", Some(&s), json!({"page_no":0}), None);
        let links = r["result"]["links"].as_array().unwrap_or_else(|| panic!("{r}")).clone();
        assert_eq!(links.len(), 1);
        [0, 2].map(|i| links[0]["rect"][i].as_f64().unwrap())
    };
    let word = |w: &mut Worker, text: &str| {
        let lines = w.lines(&s);
        let (line, chars) = lines.iter().find(|l| l.0.contains(text)).unwrap();
        let at = line[..line.find(text).unwrap()].chars().count();
        let x = |n: usize, side: usize| chars[n]["bbox"][side].as_f64().unwrap();
        [x(at, 0), x(at + text.chars().count() - 1, 2)]
    };
    let close = |a: [f64; 2], b: [f64; 2]| a.iter().zip(b).all(|(p, q)| (p - q).abs() < 1.6);
    let first = area(&mut w);
    assert!(close(first, word(&mut w, "link inside")));
    for (old, new, linked) in [("remark", "remark remark", "link inside"), ("inside", "insider", "link insider")] {
        let (x, y, probe) = probe_word(&mut w, &s, old);
        let text = probe["result"]["text"].as_str().unwrap().to_owned();
        let rev = w.revision(&s);
        let r = w.call(
            "apply_edit",
            Some(&s),
            json!({"command":{"kind":"text.replace","page":0,"x":x,"y":y,"geo":probe["result"]["geo"],
                "expect_old":text,"new_text":text.replacen(old, new, 1)}}),
            Some(rev),
        );
        assert!(r.get("error").is_none(), "{old}: {r}");
        let (now, words) = (area(&mut w), word(&mut w, linked));
        assert!(close(now, words), "{old}: {now:?} {words:?}");
    }
    assert!(area(&mut w)[0] > first[0] + 20.);
}
