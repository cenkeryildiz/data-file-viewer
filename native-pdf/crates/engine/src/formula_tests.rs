//! MATH-2 gate F1 over the real session registry, pinned writer and verifier: insert, replace (longer and
//! shorter), undo/redo with exact byte hashes, typed refusals that change nothing, export and reopen in a fresh
//! session, and an audit that the formula adds paths and fills only.
use crate::formula::{self, Formula};
use crate::session::Sessions;
use crate::verify::digest;
use dfv_pdf_protocol::errors::{NOT_FOUND, STALE_GEOMETRY, STALE_REVISION};
use pdfcraft_cos::{Document, Object};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// One 200x200 page with an ordinary content stream, empty resources (no fonts) and extra page entries.
fn pdf_with(extra: &str) -> Vec<u8> {
    pdf_custom(extra, "<< >>", "0 0 1 rg 10 10 40 40 re f")
}

pub(crate) fn pdf_custom(extra: &str, resources: &str, content: &str) -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] {extra} /Resources {resources} /Contents 4 0 R >>"
        ),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    pdf_objects(&objects)
}
/// A PDF of numbered `objects`; the first is the catalog.
pub(crate) fn pdf_objects(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

pub(crate) struct Fixture {
    pub(crate) dir: PathBuf,
    pub(crate) source: PathBuf,
    original: Vec<u8>,
}
impl Fixture {
    fn new() -> Self {
        Self::with("")
    }
    fn with(extra: &str) -> Self {
        Self::from_bytes(pdf_with(extra))
    }
    pub(crate) fn from_bytes(original: Vec<u8>) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "dfv-formula-{}-{}",
            std::process::id(),
            crate::transaction::random_hex(8).unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let source = dir.join("source.pdf");
        std::fs::write(&source, &original).unwrap();
        Self {
            dir,
            source,
            original,
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        assert_eq!(
            std::fs::read(&self.source).unwrap(),
            self.original,
            "source must never change"
        );
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) fn params(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn formulas(bytes: &[u8]) -> Vec<Formula> {
    formula::list(&Document::open(Arc::new(bytes.to_vec())).unwrap())
}

pub(crate) struct Harness {
    pub(crate) sessions: Sessions,
    pub(crate) id: String,
}
impl Harness {
    pub(crate) fn state(&self) -> Value {
        self.sessions.state(&self.id).unwrap()
    }
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.sessions.verified_bytes(&self.id).unwrap().1.to_vec()
    }
    pub(crate) fn edit(
        &mut self,
        revision: u64,
        command: Value,
    ) -> Result<Value, dfv_pdf_protocol::errors::ErrorBody> {
        let mut command = command;
        if command.get("doc").is_none() {
            command["doc"] = self.sessions.document_info(&self.id).unwrap()["doc"].clone();
        }
        self.sessions.apply_edit(
            &self.id,
            Some(revision),
            None,
            &params(json!({"command": command})),
            None,
        )
    }
    pub(crate) fn history(&mut self, direction: &str) -> Value {
        let state = self.state();
        self.sessions
            .restore_history(
                &self.id,
                direction,
                state["revision"].as_u64(),
                &params(json!({"change_id": if direction == "undo" { state["undo_change_id"].clone() } else { state["redo_change_id"].clone() }})),
                None,
            )
            .unwrap()
    }
}

fn insert(source: &str) -> Value {
    json!({"kind": "formula.insert", "page": 0, "x": 40, "y": 120, "source": source, "display": false, "size": 14})
}

#[test]
fn insert_replace_undo_redo_export_reopen_and_refusals() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let opened = sessions
        .open(&params(json!({"source_path": fixture.source})))
        .unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    let mut h = Harness { sessions, id };
    assert!(
        h.sessions
            .document_info(&h.id)
            .unwrap()
            .get("doc")
            .is_some(),
        "the document token is exposed"
    );
    let h0 = digest(&h.bytes());

    // (a) insert
    let answer = h.edit(0, insert(r"\frac{a}{b}+x^{2}")).unwrap();
    assert_eq!(answer["revision"], 1, "{answer}");
    let xref = u32::try_from(answer["formula"]["xref"].as_u64().unwrap()).unwrap();
    let after_insert = h.bytes();
    let h1 = digest(&after_insert);
    assert!(
        after_insert.starts_with(&fixture.original),
        "incremental update: the original bytes stay a prefix"
    );
    let found = formulas(&after_insert);
    assert_eq!(found.len(), 1);
    let first = found[0].clone();
    assert_eq!(
        (first.xref, first.source.as_str(), first.page),
        (xref, r"\frac{a}{b}+x^{2}", 0)
    );
    assert!(
        first.bbox[2] >= first.advance
            && first.bbox[3] >= first.ascent
            && first.bbox[1] <= -first.descent
    );
    assert_eq!((first.x, first.y, first.size), (40.0, 120.0, 14.0));

    // (f) audit: paths and fills only; no fonts added to the page or the form; page content kept.
    let document = Document::open(Arc::new(after_insert.clone())).unwrap();
    let page = &pdfcraft_model::pages(&document)[0];
    let resources = document.dict(page.dict.get(b"Resources").unwrap()).unwrap();
    assert!(resources.get(b"Font").is_none(), "no font may be added");
    let Object::Stream(form) = &*document.get(pdfcraft_cos::ObjRef {
        num: xref,
        generation: 0,
    }) else {
        panic!("formula form is not a stream")
    };
    assert!(form.dict.get(b"Font").is_none());
    let content = String::from_utf8(form.decoded().unwrap()).unwrap();
    for line in content.lines() {
        assert!(
            ["rg", "m", "l", "c", "h", "f", "re"].contains(&line.rsplit(' ').next().unwrap()),
            "{line}"
        );
    }

    // (c) replace longer, then shorter, in place (same object and id)
    let longer = r"\sum_{i=1}^{n} i^{2}=\frac{n(n+1)(2n+1)}{6}";
    let a2 = h
        .edit(
            1,
            json!({"kind": "formula.replace", "xref": xref, "source": longer}),
        )
        .unwrap();
    assert_eq!(a2["revision"], 2, "{a2}");
    let after_longer = h.bytes();
    let h2 = digest(&after_longer);
    let f2 = formulas(&after_longer);
    assert_eq!(
        (
            f2.len(),
            f2[0].xref,
            f2[0].id.as_str(),
            f2[0].source.as_str()
        ),
        (1, xref, first.id.as_str(), longer)
    );
    assert!(f2[0].advance > first.advance, "a longer formula is wider");
    let a3 = h
        .edit(
            2,
            json!({"kind": "formula.replace", "xref": xref, "source": "x"}),
        )
        .unwrap();
    assert_eq!(a3["revision"], 3, "{a3}");
    let after_shorter = h.bytes();
    let h3 = digest(&after_shorter);
    let f3 = formulas(&after_shorter);
    assert_eq!((f3.len(), f3[0].source.as_str()), (1, "x"));
    assert!(f3[0].advance < f2[0].advance);
    assert_eq!(
        (f3[0].x, f3[0].y),
        (40.0, 120.0),
        "replace keeps the placement"
    );

    // (e) typed refusals change nothing
    let before = (h.state(), h.bytes());
    let big = "x".repeat(formula::MAX_SOURCE + 1);
    for (source, reason) in [
        (r"\frac{1}{2}{".to_owned(), "invalid_syntax"),
        (r"\nosuchcommand".to_owned(), "unsupported_syntax"),
        (r"\ce{H2O}".to_owned(), "unsupported_syntax"), // chemistry is compiled out of the engine
        (r"\text{日本}".to_owned(), "missing_glyph"),
        (big, "source_too_large"),
        ("   ".to_owned(), "invalid_syntax"),
    ] {
        let e = h.edit(3, insert(&source)).unwrap_err();
        assert_eq!(&*e.reason, reason, "{source:.20}: {e:?}");
        assert_eq!(
            (h.state(), h.bytes()),
            before,
            "{reason} must change nothing"
        );
    }
    let mut off_page = insert("x");
    off_page["page"] = json!(9);
    assert_eq!(h.edit(3, off_page).unwrap_err().code, NOT_FOUND);
    assert_eq!(h.edit(2, insert("x")).unwrap_err().code, STALE_REVISION);
    let mut no_token = insert("x");
    no_token["doc"] = json!("");
    assert_eq!(h.edit(3, no_token).unwrap_err().code, STALE_GEOMETRY);
    let replace_missing = json!({"kind": "formula.replace", "xref": 4, "source": "x"});
    assert_eq!(h.edit(3, replace_missing).unwrap_err().code, NOT_FOUND);
    assert_eq!(
        (h.state(), h.bytes()),
        before,
        "refusals leave revision, tokens and bytes exactly as they were"
    );

    // (d) undo x3 / redo x3 return exactly the recorded states
    let mut seen = Vec::new();
    for _ in 0..3 {
        h.history("undo");
        seen.push(digest(&h.bytes()));
    }
    assert_eq!(seen, [h2.clone(), h1.clone(), h0.clone()]);
    assert!(formulas(&h.bytes()).is_empty());
    let mut redone = Vec::new();
    for _ in 0..3 {
        h.history("redo");
        redone.push(digest(&h.bytes()));
    }
    assert_eq!(redone, [h1, h2, h3.clone()]);

    // (b) export, then a fresh session reads the exact source back
    let destination = fixture.dir.join("exported.pdf");
    let revision = h.state()["revision"].as_u64();
    h.sessions
        .export_verified(
            &h.id,
            revision,
            &params(json!({"destination": destination})),
            None,
        )
        .unwrap();
    let exported = std::fs::read(&destination).unwrap();
    assert_eq!(
        digest(&exported),
        h3,
        "export is exactly the verified state"
    );
    if let Some(dump) = std::env::var_os("DFV_FORMULA_DUMP") {
        // lets an independent tool audit the exported PDF and the longer intermediate state
        std::fs::write(&dump, &exported).unwrap();
        std::fs::write(
            PathBuf::from(&dump).with_extension("long.pdf"),
            &after_longer,
        )
        .unwrap();
    }
    let mut fresh = Sessions::default();
    let reopened = fresh
        .open(&params(json!({"source_path": destination})))
        .unwrap();
    let fresh_bytes = fresh
        .verified_bytes(reopened["session_id"].as_str().unwrap())
        .unwrap()
        .1
        .to_vec();
    let again = formulas(&fresh_bytes);
    assert_eq!(
        (again.len(), again[0].source.as_str(), again[0].xref),
        (1, "x", xref)
    );
    assert_eq!(again[0], f3[0]);
}

#[test]
fn a_tampered_record_is_not_trusted_and_not_offered_for_editing() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let opened = sessions
        .open(&params(json!({"source_path": fixture.source})))
        .unwrap();
    let id = opened["session_id"].as_str().unwrap().to_owned();
    let mut h = Harness { sessions, id };
    h.edit(0, insert("x+y")).unwrap();
    let mut bytes = h.bytes();
    // Flip one byte of the record's recorded digest by editing the form's content digest text in place is not
    // possible inside Flate data, so corrupt the stream of the form itself: any change breaks the digest check.
    let document = Document::open(Arc::new(bytes.clone())).unwrap();
    let xref = formula::list(&document)[0].xref;
    let Object::Stream(form) = &*document.get(pdfcraft_cos::ObjRef {
        num: xref,
        generation: 0,
    }) else {
        panic!("not a stream")
    };
    let raw = form.raw.to_vec();
    let at = bytes
        .windows(raw.len())
        .position(|w| w == raw.as_slice())
        .unwrap();
    bytes[at + raw.len() / 2] ^= 0x55;
    let list = Document::open(Arc::new(bytes))
        .map(|d| formula::list(&d))
        .unwrap_or_default();
    assert!(
        list.is_empty(),
        "a form that no longer matches its record must not be offered"
    );
}

/// Measurement, not a gate: `cargo test --release -p dfv-pdf-engine formula_latency -- --ignored --nocapture`.
#[test]
#[ignore]
fn formula_latency() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let id = sessions
        .open(&params(json!({"source_path": fixture.source})))
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut h = Harness { sessions, id };
    let mut ms = Vec::new();
    for revision in 0..30u64 {
        let started = std::time::Instant::now();
        h.edit(
            revision,
            insert(r"\sum_{i=1}^{n} i^{2}=\frac{n(n+1)(2n+1)}{6}"),
        )
        .unwrap();
        ms.push(started.elapsed().as_secs_f64() * 1e3);
    }
    let first = ms[0];
    let mut rest = ms[1..].to_vec();
    rest.sort_by(f64::total_cmp);
    println!(
        "formula_latency first_ms={first:.1} repeat_median_ms={:.1} repeat_max_ms={:.1}",
        rest[rest.len() / 2],
        rest[rest.len() - 1]
    );
}

/// A rotated page with a CropBox offset: the displayed point the user clicks must land under the formula's
/// baseline origin, upright, and `list_formulas` must report where it is drawn as displayed.
#[test]
fn display_space_placement_on_a_rotated_cropped_page() {
    for rotate in [0, 90, 180, 270] {
        let fixture = Fixture::with(&format!("/Rotate {rotate} /CropBox [20 30 180 150]"));
        let mut sessions = Sessions::default();
        let id = sessions
            .open(&params(json!({"source_path": fixture.source})))
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut h = Harness { sessions, id };
        let info = h.sessions.document_info(&h.id).unwrap();
        let (w, ph) = (
            info["pages"][0]["width"].as_f64().unwrap(),
            info["pages"][0]["height"].as_f64().unwrap(),
        );
        assert_eq!(
            (w, ph),
            if rotate % 180 == 0 {
                (160.0, 120.0)
            } else {
                (120.0, 160.0)
            }
        );
        let mut command = insert("x+y");
        command["space"] = json!("display");
        (command["x"], command["y"]) = (json!(30), json!(40));
        h.edit(0, command).unwrap();
        let found = formulas(&h.bytes());
        let f = &found[0];
        let rect = f
            .display_rect(&Document::open(Arc::new(h.bytes())).unwrap())
            .unwrap();
        // Upright as displayed: the drawn box is advance wide, and its baseline sits at the clicked point.
        assert!(
            (rect[0] - 30.0).abs() < f.advance.max(1.0) * 0.2 + 1.0,
            "{rotate}: {rect:?}"
        );
        assert!(
            (rect[2] - rect[0] - (f.bbox[2] - f.bbox[0])).abs() < 1e-6,
            "{rotate}: {rect:?}"
        );
        assert!(
            (rect[3] - 40.0).abs() <= f.descent + 1e-6 + 0.5,
            "{rotate}: {rect:?}"
        );
        assert!(
            rect[1] < 40.0 && rect[3] >= 40.0 - 1e-6 - 0.5,
            "{rotate}: {rect:?}"
        );
        if let Some(dump) = std::env::var_os("DFV_FORMULA_DUMP") {
            let at = PathBuf::from(&dump).with_extension(format!("rot{rotate}.pdf"));
            std::fs::write(&at, h.bytes()).unwrap();
            std::fs::write(at.with_extension("json"), json!(rect).to_string()).unwrap();
        }
        let listed = h.sessions.formulas(&h.id).unwrap();
        assert_eq!(listed["formulas"][0]["rect"], json!(rect));
        // Replace keeps the placement and orientation; a point outside the page is refused.
        h.edit(
            1,
            json!({"kind": "formula.replace", "xref": f.xref, "source": "x"}),
        )
        .unwrap();
        let again = formulas(&h.bytes());
        assert_eq!(
            (again[0].x, again[0].y, again[0].matrix),
            (f.x, f.y, f.matrix)
        );
        let mut outside = insert("x");
        (outside["space"], outside["y"]) = (json!("display"), json!(ph + 1.0));
        assert!(h.edit(2, outside).is_err());
    }
}

#[test]
fn pdftex_source_replacement_is_atomic_bounded_and_reeditable() {
    let mut fixture = Fixture::new();
    let tex = fixture.dir.join("pdftex-source-formulas.tex");
    std::fs::write(
        &tex,
        include_str!("../tests/fixtures/pdftex-source-formulas.tex"),
    )
    .unwrap();
    let compiler = std::env::var_os("DFV_PDFTEX")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap())
                .join("texlive-dfv/2026/bin/universal-darwin/pdflatex")
        });
    let result = std::process::Command::new(compiler)
        .current_dir(&fixture.dir)
        .args([
            "-interaction=nonstopmode",
            "-halt-on-error",
            "pdftex-source-formulas.tex",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "synthetic TeX compilation failed");
    fixture.original = std::fs::read(fixture.dir.join("pdftex-source-formulas.pdf")).unwrap();
    std::fs::write(&fixture.source, &fixture.original).unwrap();
    let mut sessions = Sessions::default();
    let opened = sessions
        .open(&params(json!({"source_path": fixture.source})))
        .unwrap();
    let mut h = Harness {
        sessions,
        id: opened["session_id"].as_str().unwrap().to_owned(),
    };
    for page in 0..5 {
        let document = Document::open(Arc::new(h.bytes())).unwrap();
        let lines = crate::text_edit::source_lines(&document, page).unwrap();
        let line = lines
            .iter()
            .find(|l| crate::text_edit::formula_run(&lines, l))
            .unwrap();
        let (x, y) = (
            (line.rect[0] + line.rect[2]) / 2.,
            (line.rect[1] + line.rect[3]) / 2.,
        );
        let command = json!({"kind":"formula.replace_pdftex", "page":page, "x":x,"y":y,"source":"x","size":2});
        let before = h.bytes();
        let revision = h.state()["revision"].as_u64().unwrap();
        let mut oversized = command.clone();
        oversized["size"] = json!(400);
        assert_eq!(
            h.edit(revision, oversized).unwrap_err().reason,
            "formula_does_not_fit"
        );
        assert_eq!(h.bytes(), before);
        h.edit(revision, command).unwrap();
        let found = formulas(&h.bytes());
        let f = found.iter().find(|f| f.page == page).unwrap();
        assert!(f.source_bounds.is_some());
        let after = h.bytes();
        h.history("undo");
        assert_eq!(h.bytes(), before);
        h.history("redo");
        assert_eq!(h.bytes(), after);
        h.edit(
            h.state()["revision"].as_u64().unwrap(),
            json!({"kind":"formula.replace", "xref":f.xref,"source":"z","size":2}),
        )
        .unwrap();
    }
    // A fraction's vector rule has no owned text-show operator: no partial replacement.
    let document = Document::open(Arc::new(h.bytes())).unwrap();
    let line = crate::text_edit::source_lines(&document, 5)
        .unwrap()
        .remove(0);
    let before = h.bytes();
    assert_eq!(h.edit(h.state()["revision"].as_u64().unwrap(), json!({"kind":"formula.replace_pdftex","page":5,
        "x":(line.rect[0]+line.rect[2])/2.,"y":(line.rect[1]+line.rect[3])/2.,"source":"x","size":2})).unwrap_err().reason,
        "formula_source_unsupported");
    assert_eq!(h.bytes(), before);
}
