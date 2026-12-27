//! D4.6 acceptance tests over the real session registry, pinned writer and verifier.
use crate::session::Sessions;
use crate::transaction::{CommitOutcome, OutcomeKey, TokenFate};
use crate::verify::{self, AllowedChanges};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{
    CANCELLED, INTEGRITY_FAILED, REFUSED, STALE_GEOMETRY, STALE_REVISION, UNAVAILABLE, VERSION_GONE,
};
use pdfcraft_cos::{Document, Object};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::sync::Arc;

/// A small valid PDF with one content stream per page and an exact cross-reference table.
fn pdf(pages: usize) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {pages} >>",
            (0..pages)
                .map(|i| format!("{} 0 R", 3 + 2 * i))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    ];
    for i in 0..pages {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents {} 0 R >>",
            4 + 2 * i
        ));
        let content = format!("0 0 1 rg {} 10 40 40 re f", 10 + i);
        objects.push(format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ));
    }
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

struct Fixture {
    dir: PathBuf,
    source: PathBuf,
    original: Vec<u8>,
}

impl Fixture {
    fn new(pages: usize) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "dfv-d46-unit-{}-{}",
            std::process::id(),
            crate::transaction::random_hex(8).unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.pdf");
        let original = pdf(pages);
        std::fs::write(&source, &original).unwrap();
        Self {
            dir,
            source,
            original,
        }
    }
    fn assert_source_unchanged(&self) {
        assert_eq!(std::fs::read(&self.source).unwrap(), self.original);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn params(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn open(sessions: &mut Sessions, fixture: &Fixture) -> Value {
    sessions
        .open(&params(
            json!({"source_path": fixture.source.to_str().unwrap()}),
        ))
        .unwrap()
}

fn id(state: &Value) -> String {
    state["session_id"].as_str().unwrap().to_owned()
}

fn test_edit(action: &str, page: usize) -> Map<String, Value> {
    params(json!({"command": {"kind": "test.mutation", "action": action, "page": page}}))
}

fn apply(
    sessions: &mut Sessions,
    sid: &str,
    revision: u64,
    action: &str,
    request_id: u64,
) -> Result<Value, dfv_pdf_protocol::errors::ErrorBody> {
    sessions.apply_edit(
        sid,
        Some(revision),
        Some(request_id),
        &test_edit(action, 0),
        None,
    )
}

/// Everything that must stay byte-identical after a refused or failed mutation.
fn snapshot(sessions: &Sessions, sid: &str) -> (Value, Vec<u8>, Arc<Vec<u8>>) {
    let state = sessions.state(sid).unwrap();
    let (disk, verified) = sessions.verified_bytes(sid).unwrap();
    (state, disk, verified)
}

fn annotation_edit(
    sessions: &mut Sessions,
    sid: &str,
    mut command: Value,
) -> Result<Value, dfv_pdf_protocol::errors::ErrorBody> {
    let info = sessions.document_info(sid).unwrap();
    command["doc"] = info["doc"].clone();
    if let Some(page) = command.get("page").and_then(Value::as_u64) {
        command["geo"] = info["pages"][page as usize]["geo"].clone();
    }
    let revision = sessions.state(sid).unwrap()["revision"].as_u64();
    sessions.apply_edit(
        sid,
        revision,
        None,
        &params(json!({"command":command})),
        None,
    )
}

#[test]
fn drawing_comments_change_only_annotations_and_support_history_export_and_reopen() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let mut first = None;
    for (shape, geometry) in [
        ("box", json!({"rect":[20,30,80,70]})),
        ("ellipse", json!({"rect":[20,30,80,70]})),
        ("line", json!({"from":[20,30],"to":[80,70]})),
        ("arrow", json!({"from":[20,30],"to":[80,70]})),
        ("ink", json!({"strokes":[[[20,30],[30,40],[50,30]]]})),
        (
            "text",
            json!({"rect":[20,60,130,100],"contents":"Text comment"}),
        ),
        (
            "callout",
            json!({"rect":[20,60,130,100],"knee":[10,55],"point":[5,40],"contents":"Callout"}),
        ),
        ("stamp", json!({"rect":[20,110,150,150],"stamp":"Draft"})),
    ] {
        let mut command = geometry;
        command["kind"] = json!("annot.draw");
        command["page"] = json!(0);
        command["shape"] = json!(shape);
        command["color"] = json!([0.1, 0.2, 0.3]);
        let result = annotation_edit(&mut sessions, &sid, command).unwrap();
        assert_eq!(result["layout_changed"], false);
        assert_eq!(result["affected_pages"], json!([0]));
        if first.is_none() {
            first = result["annotation"]["xref"].as_u64();
        }
        fixture.assert_source_unchanged();
    }
    let xref = first.unwrap();
    for command in [
        json!({"kind":"annot.move","xref":xref,"delta":[5,5]}),
        json!({"kind":"annot.resize","xref":xref,"rect":[30,40,90,100]}),
        json!({"kind":"annot.style","xref":xref,"color":[1,0,0],"opacity":0.5,"width":2}),
        json!({"kind":"annot.reply","xref":xref,"contents":"A reply"}),
    ] {
        annotation_edit(&mut sessions, &sid, command).unwrap();
        fixture.assert_source_unchanged();
    }
    for fill in [json!([0.2,0.4,0.8]), Value::Null, json!([0.9,0.8,0.7])] {
        annotation_edit(&mut sessions, &sid, json!({"kind":"annot.style","xref":xref,"fill":fill})).unwrap();
        let rows = sessions.annotations(&sid, &params(json!({})), None).unwrap();
        let a = rows["annots"].as_array().unwrap().iter().find(|a| a["xref"] == xref).unwrap();
        assert_eq!(a["fill"], fill);
        fixture.assert_source_unchanged();
    }
    let before_review = sessions.verified_bytes(&sid).unwrap().0;
    annotation_edit(
        &mut sessions,
        &sid,
        json!({"kind":"annot.review","xref":xref,"state":"Accepted"}),
    )
    .unwrap();
    let after_review = sessions.verified_bytes(&sid).unwrap().0;
    let rows = sessions
        .annotations(&sid, &params(json!({})), None)
        .unwrap();
    let annots = rows["annots"].as_array().unwrap();
    assert_eq!(annots.len(), 10);
    assert!(annots.iter().all(|a| a["page"] == 0));
    assert!(
        annots
            .iter()
            .any(|a| a["review_state"] == "Accepted" && a["reply_to"] == xref)
    );
    assert!(
        annots
            .iter()
            .any(|a| a["contents"] == "A reply" && a["reply_to"] == xref)
    );
    for (direction, expected) in [("undo", &before_review), ("redo", &after_review)] {
        let state = sessions.state(&sid).unwrap();
        let key = if direction == "undo" {
            "undo_change_id"
        } else {
            "redo_change_id"
        };
        sessions
            .restore_history(
                &sid,
                direction,
                state["revision"].as_u64(),
                &params(json!({"change_id":state[key]})),
                None,
            )
            .unwrap();
        assert_eq!(&sessions.verified_bytes(&sid).unwrap().0, expected);
    }
    let destination = fixture.dir.join("drawing-export.pdf");
    let revision = sessions.state(&sid).unwrap()["revision"].as_u64();
    sessions
        .export_verified(
            &sid,
            revision,
            &params(json!({"destination":destination})),
            None,
        )
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), after_review);
    let mut fresh = Sessions::default();
    let opened = fresh
        .open(&params(json!({"source_path":destination})))
        .unwrap();
    let reopened = fresh
        .annotations(&id(&opened), &params(json!({})), None)
        .unwrap();
    assert_eq!(reopened["annots"], rows["annots"]);
    fixture.assert_source_unchanged();
}

#[test]
fn malformed_drawing_requests_refuse_without_recording_history_or_touching_sources() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    for mut command in [
        json!({"shape":"box","rect":[80,30,20,70]}),
        json!({"shape":"box","rect":[-1,30,80,70]}),
        json!({"shape":"box","rect":[20,30,80,70],"color":[2,0,0]}),
        json!({"shape":"text","rect":[20,30,80,70],"contents":"Türkçe"}),
        json!({"shape":"text","rect":[20,30,80,70],"contents":"control\u{0000}"}),
        json!({"shape":"ink","strokes":[vec![json!([1,1]);10001]]}),
        json!({"shape":"unavailable","rect":[20,30,80,70]}),
    ] {
        command["kind"] = json!("annot.draw");
        command["page"] = json!(0);
        let before = snapshot(&sessions, &sid);
        assert!(annotation_edit(&mut sessions, &sid, command).is_err());
        assert_eq!(snapshot(&sessions, &sid), before);
        fixture.assert_source_unchanged();
    }
    let info = sessions.document_info(&sid).unwrap();
    let stale = params(
        json!({"command":{"kind":"annot.draw","shape":"box","page":0,"rect":[20,30,80,70],"doc":info["doc"],"geo":"stale"}}),
    );
    assert_eq!(
        sessions
            .apply_edit(&sid, Some(0), None, &stale, None)
            .unwrap_err()
            .code,
        STALE_GEOMETRY
    );
    fixture.assert_source_unchanged();
}

#[test]
fn drawing_text_refuses_uncalibrated_callout_rotation_and_scaled_font_units() {
    let mut document = Document::open(Arc::new(pdf(1))).unwrap();
    let page = pdfcraft_model::pages(&document)[0].obj;
    document
        .update_dict(page, |d| d.set(b"Rotate".to_vec(), Object::Int(90)))
        .unwrap();
    let pages = pdfcraft_model::pages(&document);
    let command = params(
        json!({"shape":"callout","rect":[20,30,80,70],"knee":[10,40],"point":[5,40],"contents":"ASCII"}),
    );
    assert_eq!(
        crate::drawing::parse(&document, &pages[0], &command)
            .unwrap_err()
            .reason,
        "unsupported_drawing"
    );
    document
        .update_dict(page, |d| {
            d.set(b"Rotate".to_vec(), Object::Int(0));
            d.set(b"UserUnit".to_vec(), Object::Real(2.0));
        })
        .unwrap();
    let pages = pdfcraft_model::pages(&document);
    assert!(
        crate::drawing::parse(
            &document,
            &pages[0],
            &params(json!({"shape":"text","rect":[20,30,80,70],"contents":"ASCII"}))
        )
        .is_err()
    );
    assert!(
        crate::drawing::parse(
            &document,
            &pages[0],
            &params(json!({"shape":"box","rect":[20,30,80,70]}))
        )
        .is_ok()
    );
}

fn bookmark_edit(
    sessions: &mut Sessions,
    sid: &str,
    mut command: Value,
) -> Result<Value, dfv_pdf_protocol::errors::ErrorBody> {
    let info = sessions.document_info(sid).unwrap();
    command["doc"] = info["doc"].clone();
    command["layout"] = info["layout"].clone();
    let revision = sessions.state(sid).unwrap()["revision"].as_u64();
    sessions.apply_edit(
        sid,
        revision,
        None,
        &params(json!({"command":command})),
        None,
    )
}

#[test]
fn bookmark_edits_preserve_actions_metadata_pages_history_and_verified_exports() {
    use pdfcraft_cos::{Dict, PdfString};
    let fixture = Fixture::new(2);
    let mut document = Document::open(Arc::new(fixture.original.clone())).unwrap();
    pdfcraft_organize::add_bookmark(&mut document, &[], 0, "Original", 0).unwrap();
    pdfcraft_organize::add_bookmark(&mut document, &[0], 0, "Child", 1).unwrap();
    let original = pdfcraft_organize::bookmarks(&document)[0].obj;
    let action = Object::Dict(Dict::from_iter([
        (b"S".to_vec(), Object::name("URI")),
        (
            b"URI".to_vec(),
            Object::String(PdfString::text("https://example.invalid/unchanged")),
        ),
    ]));
    document
        .update_dict(original, |d| {
            d.remove(b"Dest");
            d.set(b"A".to_vec(), action.clone());
            d.set(
                b"DfvKeep".to_vec(),
                Object::String(PdfString::text("opaque")),
            );
            d.set(
                b"C".to_vec(),
                Object::Array(vec![
                    Object::Real(0.2),
                    Object::Real(0.4),
                    Object::Real(0.6),
                ]),
            );
        })
        .unwrap();
    let source = fixture.dir.join("bookmark-input.pdf");
    let input = pdfcraft_cos::write_incremental(&document, &Default::default()).unwrap();
    std::fs::write(&source, &input).unwrap();
    let mut sessions = Sessions::default();
    let sid = id(&sessions
        .open(&params(json!({"source_path":source})))
        .unwrap());
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.rename","path":[0],"title":"  Renamed İ  "}),
    )
    .unwrap();
    let saved = Document::open(Arc::new(sessions.verified_bytes(&sid).unwrap().0)).unwrap();
    let item = saved.get(original);
    let item = item.as_dict().unwrap();
    assert_eq!(item.get(b"A"), Some(&action));
    assert_eq!(
        item.get(b"DfvKeep"),
        document.get(original).as_dict().unwrap().get(b"DfvKeep")
    );
    assert_eq!(
        item.get(b"C"),
        document.get(original).as_dict().unwrap().get(b"C")
    );
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.add","parent":[0],"index":0,"title":"New","page":0}),
    )
    .unwrap();
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.target","path":[0],"page":1}),
    )
    .unwrap();
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.move","path":[0,0],"parent":[],"index":1}),
    )
    .unwrap();
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.open","path":[0],"open":false}),
    )
    .unwrap();
    let bytes = sessions.verified_bytes(&sid).unwrap().0;
    let saved = Document::open(Arc::new(bytes)).unwrap();
    let list = pdfcraft_organize::bookmarks(&saved);
    assert_eq!(
        list.iter()
            .map(|b| (b.path.clone(), b.title.as_str(), b.page))
            .collect::<Vec<_>>(),
        vec![
            // The stored title keeps its spaces; the pdfcraft reader trims them.
            (vec![0], "Renamed İ", Some(1)),
            (vec![0, 0], "Child", Some(1)),
            (vec![1], "New", Some(0))
        ]
    );
    assert!(!list[0].open);
    assert!(saved.get(original).as_dict().unwrap().get(b"A").is_none());
    bookmark_edit(
        &mut sessions,
        &sid,
        json!({"kind":"bookmark.delete","path":[0]}),
    )
    .unwrap();
    let before = sessions.verified_bytes(&sid).unwrap().0;
    bookmark_edit(&mut sessions,&sid,json!({"kind":"bookmark.promote","title":"Detected headings","entries":[
        {"level":1,"title":"Heading İ","page":0},{"level":2,"title":"Subheading","page":1},{"level":1,"title":"Next","page":1}]})).unwrap();
    let after = sessions.verified_bytes(&sid).unwrap().0;
    let saved = Document::open(Arc::new(after.clone())).unwrap();
    let navigation = crate::navigation::document_navigation(&saved, "test", None).unwrap();
    let outline = navigation["outline"].as_array().unwrap();
    assert_eq!(
        outline
            .iter()
            .map(|i| i["title"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "Detected headings",
            "Heading İ",
            "Subheading",
            "Next",
            "New"
        ]
    );
    assert_eq!(outline[2]["path"], json!([0, 0, 0]));
    assert!(outline[0]["xref"].as_u64().unwrap() > 0);
    for (direction, expected) in [("undo", &before), ("redo", &after)] {
        let state = sessions.state(&sid).unwrap();
        let key = if direction == "undo" {
            "undo_change_id"
        } else {
            "redo_change_id"
        };
        sessions
            .restore_history(
                &sid,
                direction,
                state["revision"].as_u64(),
                &params(json!({"change_id":state[key]})),
                None,
            )
            .unwrap();
        assert_eq!(&sessions.verified_bytes(&sid).unwrap().0, expected);
    }
    let destination = fixture.dir.join("bookmarks-export.pdf");
    let revision = sessions.state(&sid).unwrap()["revision"].as_u64();
    sessions
        .export_verified(
            &sid,
            revision,
            &params(json!({"destination":destination})),
            None,
        )
        .unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), after);
    let reopened = Document::open(Arc::new(std::fs::read(&destination).unwrap())).unwrap();
    assert_eq!(
        crate::navigation::document_navigation(&reopened, "test", None).unwrap()["outline"],
        navigation["outline"]
    );
    assert_eq!(std::fs::read(&source).unwrap(), input);
    fixture.assert_source_unchanged();
}

#[test]
fn malformed_bookmark_ownership_and_invalid_requests_never_publish() {
    let fixture = Fixture::new(1);
    for mode in ["cycle", "parent", "previous", "typed-alias", "direct-root"] {
        let mut doc = Document::open(Arc::new(fixture.original.clone())).unwrap();
        pdfcraft_organize::add_bookmark(&mut doc, &[], 0, "Original", 0).unwrap();
        let item = pdfcraft_organize::bookmarks(&doc)[0].obj;
        let root = doc.root().unwrap();
        match mode {
            "cycle" => doc
                .update_dict(item, |d| d.set(b"Next".to_vec(), Object::Ref(item)))
                .unwrap(),
            "parent" => doc
                .update_dict(item, |d| d.set(b"Parent".to_vec(), Object::Ref(root)))
                .unwrap(),
            "previous" => doc
                .update_dict(item, |d| d.set(b"Prev".to_vec(), Object::Ref(item)))
                .unwrap(),
            "typed-alias" => doc
                .update_dict(item, |d| d.set(b"Type".to_vec(), Object::name("Font")))
                .unwrap(),
            _ => {
                let outline = doc
                    .get(root)
                    .as_dict()
                    .unwrap()
                    .reference(b"Outlines")
                    .unwrap();
                let value = (*doc.get(outline)).clone();
                doc.update_dict(root, |d| d.set(b"Outlines".to_vec(), value))
                    .unwrap();
            }
        }
        let source = fixture.dir.join(format!("bookmark-{mode}.pdf"));
        let bytes = pdfcraft_cos::write_incremental(&doc, &Default::default()).unwrap();
        std::fs::write(&source, &bytes).unwrap();
        let mut sessions = Sessions::default();
        let sid = id(&sessions
            .open(&params(json!({"source_path":source})))
            .unwrap());
        let before = snapshot(&sessions, &sid);
        let error = bookmark_edit(
            &mut sessions,
            &sid,
            json!({"kind":"bookmark.rename","path":[0],"title":"Changed"}),
        )
        .unwrap_err();
        assert_eq!(error.reason, "bookmark_structure_unsupported");
        assert_eq!(snapshot(&sessions, &sid), before);
        assert_eq!(std::fs::read(&source).unwrap(), bytes);
    }
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    for command in [
        json!({"kind":"bookmark.add","parent":[],"title":" ","page":0}),
        json!({"kind":"bookmark.add","parent":[],"title":"Name","page":1}),
        json!({"kind":"bookmark.rename","path":[-1],"title":"Name"}),
        json!({"kind":"bookmark.promote","title":"Group","entries":[]}),
    ] {
        let before = snapshot(&sessions, &sid);
        assert!(bookmark_edit(&mut sessions, &sid, command).is_err());
        assert_eq!(snapshot(&sessions, &sid), before);
    }
    fixture.assert_source_unchanged();
}

#[cfg(unix)]
fn cleanup_recovery(pid: u32) -> (Fixture, PathBuf, Value) {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let backup = sessions.create_backup(&sid, Some(1), &params(json!({"destination":fixture.dir.join("backups")}))).unwrap();
    let old_path = PathBuf::from(backup["path"].as_str().unwrap());
    let (_, mut body) = crate::backup::read_manifest(&old_path).unwrap();
    body["kind"] = json!("recovery");
    body["owner"]["pid"] = json!(pid);
    let path = old_path.parent().unwrap().join(format!(".pdfstudio_{pid}_recovery_cleanup"));
    std::fs::rename(old_path, &path).unwrap();
    std::fs::write(path.join("manifest.json"), serde_json::to_vec(&body).unwrap()).unwrap();
    (fixture, path, body)
}

#[cfg(unix)]
fn cleanup_approval(path: &std::path::Path, body: &Value) -> Value {
    json!({"created":body["created"],"bytes":crate::backup::stored_bytes(path,body).unwrap(),"fingerprint":crate::backup::manifest_fingerprint(body)})
}

#[cfg(unix)]
#[test]
fn recovery_cleanup_requires_dead_owner_exact_approval_and_complete_intact_files() {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert_eq!(crate::owner::life(pid), crate::owner::Life::Dead);
    let (fixture, path, mut body) = cleanup_recovery(pid);
    let approval = cleanup_approval(&path, &body);
    let backup_id = body["backup_id"].as_str().unwrap().to_owned();

    // Equal-length metadata changes must invalidate a confirmation as well.
    body["cause"] = json!("Backup");
    std::fs::write(path.join("manifest.json"), serde_json::to_vec(&body).unwrap()).unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &approval).is_err());
    assert!(path.exists());
    let approval = cleanup_approval(&path, &body);

    let extra = path.join("unrelated.txt");
    std::fs::write(&extra, b"keep").unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &approval).is_err());
    assert_eq!(std::fs::read(&extra).unwrap(), b"keep");
    std::fs::remove_file(extra).unwrap();

    let name = body["artifacts"][0]["name"].as_str().unwrap();
    let artifact = path.join(name);
    let bytes = std::fs::read(&artifact).unwrap();
    std::fs::remove_file(&artifact).unwrap();
    std::os::unix::fs::symlink(&fixture.source, &artifact).unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &approval).is_err());
    std::fs::remove_file(&artifact).unwrap();
    let mut corrupt = bytes.clone();
    corrupt[0] ^= 1;
    std::fs::write(&artifact, corrupt).unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &approval).is_err());
    assert!(path.exists());
    std::fs::write(&artifact, bytes).unwrap();
    let dirty_body = body.clone();
    body["cursor"]["saved"] = body["cursor"]["current"].clone();
    body["dirty"] = json!(false);
    std::fs::write(path.join("manifest.json"), serde_json::to_vec(&body).unwrap()).unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &cleanup_approval(&path, &body)).is_err());
    std::fs::write(path.join("manifest.json"), serde_json::to_vec(&dirty_body).unwrap()).unwrap();
    assert!(crate::backup::delete_obsolete(&path, &backup_id, &approval).unwrap());
    assert!(!path.exists());
    fixture.assert_source_unchanged();
}

#[cfg(unix)]
#[test]
fn recovery_cleanup_keeps_active_and_unknown_owners() {
    for pid in [std::process::id(), 0] {
        let (fixture, path, body) = cleanup_recovery(pid);
        let approval = cleanup_approval(&path, &body);
        assert!(crate::backup::delete_obsolete(&path, body["backup_id"].as_str().unwrap(), &approval).is_err());
        assert!(path.exists());
        fixture.assert_source_unchanged();
    }
}

#[test]
fn commit_advances_revision_tokens_state_and_publishes_one_ordered_event() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    assert_eq!(initial["revision"], 0);
    assert_eq!(initial["dirty"], false);
    assert_eq!(initial["current_state_id"], initial["saved_state_id"]);
    assert!(sessions.take_events().is_empty());

    let answer = apply(&mut sessions, &sid, 0, "touch", 7).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["revision"], 1);
    assert_eq!(answer["affected_pages"], json!([0]));
    assert_eq!(answer["layout_changed"], false);
    assert_eq!(answer["layout"], initial["layout"]);
    let change = answer["change_id"].as_str().unwrap().to_owned();
    assert!(change.starts_with("ch_"));
    // Appearance moved, geometry did not (an edit that moves no text).
    assert_ne!(answer["tokens"]["0"]["look"], initial["pages"][0]["look"]);
    assert_eq!(answer["tokens"]["0"]["geo"], initial["pages"][0]["geo"]);

    let state = sessions.state(&sid).unwrap();
    assert_eq!(state["revision"], 1);
    assert_eq!(state["dirty"], true);
    assert_eq!(state["current_state_id"], answer["state_id"]);
    assert_eq!(state["saved_state_id"], initial["saved_state_id"]);
    assert_eq!(state["pages"][0]["look"], answer["tokens"]["0"]["look"]);
    assert_eq!(
        state["pages"][1], initial["pages"][1],
        "unaffected page keeps its tokens"
    );

    let events = sessions.take_events();
    assert_eq!(events.len(), 1);
    let event = &events[0];
    let keys: Vec<&str> = event
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "session_id",
            "cause",
            "state",
            "pages",
            "change_id",
            "service_seq"
        ]
    );
    assert_eq!(event["cause"], "edit");
    assert_eq!(event["change_id"], json!(change));
    assert_eq!(event["state"], state);
    assert_eq!(event["service_seq"], 1);

    // The working copy is the verified state, appended to the previous bytes; source untouched.
    let (disk, verified) = sessions.verified_bytes(&sid).unwrap();
    assert_eq!(disk, *verified);
    assert!(verified.starts_with(&fixture.original));
    assert!(verified.len() > fixture.original.len());
    let reopened = Document::open(Arc::clone(&verified)).unwrap();
    assert!(reopened.repair_log().is_empty());
    fixture.assert_source_unchanged();

    // A read naming the replaced appearance version is refused, never answered with new bytes.
    let old_look = initial["pages"][0]["look"].as_str().unwrap();
    let gone = sessions
        .render(
            &sid,
            &params(json!({"page_no": 0, "version": old_look})),
            None,
        )
        .unwrap_err();
    assert_eq!(gone.code, VERSION_GONE);
}

#[test]
fn text_moving_commit_replaces_geometry_and_reads_refuse_the_old_version() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let answer = apply(&mut sessions, &sid, 0, "touch_text", 1).unwrap();
    let old_geo = initial["pages"][0]["geo"].as_str().unwrap();
    assert_ne!(answer["tokens"]["0"]["geo"], json!(old_geo));
    let error = sessions
        .text_read(
            &sid,
            "get_page_lines",
            &params(json!({"page_no": 0, "version": old_geo})),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, VERSION_GONE);
}

#[test]
fn stale_and_reused_revision_refuse_without_touching_the_verified_state() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    sessions.take_events();
    let before = snapshot(&sessions, &sid);
    for stale in [0, 2, 99] {
        let error = apply(&mut sessions, &sid, stale, "touch", 2).unwrap_err();
        assert_eq!(error.code, STALE_REVISION);
        assert_eq!(*error.details, params(json!({"revision": 1})));
        assert_eq!(
            error.message,
            format!(
                "The document is at revision 1, not {stale}: something changed it first. Nothing was changed."
            )
        );
    }
    assert_eq!(snapshot(&sessions, &sid), before);
    assert!(sessions.take_events().is_empty());
}

#[test]
fn every_verification_failure_leaves_the_last_verified_state_byte_identical() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    // Start from a committed state so the retained state is a verified revision, not the source.
    apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    sessions.take_events();
    let before = snapshot(&sessions, &sid);
    let cases = [
        ("outside", &["outside_allowed"][..]),
        ("catalog", &["outside_allowed"]),
        ("undeclared_new", &["new_objects"]),
        ("trailer", &["trailer"]),
        ("page_count", &["page_count"]),
        ("semantic_fail", &["semantic"]),
        ("corrupt_prefix", &["prefix"]),
        ("truncate", &["reopen", "semantic", "parse"]),
    ];
    for (n, (action, checks)) in cases.iter().enumerate() {
        let error = apply(&mut sessions, &sid, 1, action, 10 + n as u64).unwrap_err();
        assert_eq!(error.code, INTEGRITY_FAILED, "{action}: {error:?}");
        let check = error.details["check"].as_str().unwrap();
        assert!(checks.contains(&check), "{action}: {check}");
        assert_eq!(snapshot(&sessions, &sid), before, "{action}");
        assert!(sessions.take_events().is_empty(), "{action}");
        assert_eq!(
            sessions
                .outcome(&sid, OutcomeKey::Request(10 + n as u64))
                .unwrap(),
            CommitOutcome::Unknown
        );
    }
    // The retained state still accepts the next valid edit at the same revision.
    let next = apply(&mut sessions, &sid, 1, "touch", 30).unwrap();
    assert_eq!(next["revision"], 2);
    fixture.assert_source_unchanged();
}

#[test]
fn publication_failure_and_cancellation_before_publication_change_nothing() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let before = snapshot(&sessions, &sid);
    let error = apply(&mut sessions, &sid, 0, "fail_publish", 1).unwrap_err();
    assert_eq!(
        (error.code, error.details["stage"].clone()),
        (REFUSED, json!("publication"))
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    let error = apply(&mut sessions, &sid, 0, "cancel_before_publication", 2).unwrap_err();
    assert_eq!(
        (error.code, error.details["stage"].clone()),
        (CANCELLED, json!("before_publication"))
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    // A control cancelled while the edit was staged stops it before publication too.
    let control = ExecutionControl::default();
    control.cancel();
    let error = sessions
        .apply_edit(
            &sid,
            Some(0),
            Some(3),
            &test_edit("touch", 0),
            Some(&control),
        )
        .unwrap_err();
    assert_eq!(error.code, CANCELLED);
    assert_eq!(snapshot(&sessions, &sid), before);
    assert!(sessions.take_events().is_empty());
}

#[test]
fn no_op_commits_nothing_and_publishes_no_event() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let before = snapshot(&sessions, &sid);
    let answer = apply(&mut sessions, &sid, 0, "noop", 1).unwrap();
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["revision"], 0);
    assert!(answer.get("change_id").is_none());
    assert_eq!(snapshot(&sessions, &sid), before);
    assert!(sessions.take_events().is_empty());
}

#[test]
fn prepared_tokens_are_bound_single_use_and_their_outcome_is_queryable() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let prepare = |sessions: &mut Sessions, revision: u64| {
        sessions
            .apply_edit(
                &sid,
                Some(revision),
                None,
                &params(json!({"command": {"kind": "test.mutation", "action": "touch", "page": 0, "prepare": true}})),
                None,
            )
            .unwrap()
    };
    let gone = |e: &dfv_pdf_protocol::errors::ErrorBody| {
        e.code == STALE_GEOMETRY && e.reason == "preparation_gone"
    };
    let before = snapshot(&sessions, &sid);
    let held = prepare(&mut sessions, 0);
    assert_eq!(
        snapshot(&sessions, &sid),
        before,
        "preparing changes nothing"
    );
    let token = held["token"].as_str().unwrap().to_owned();
    assert!(matches!(
        sessions.outcome(&sid, OutcomeKey::Token(&token)).unwrap(),
        CommitOutcome::Prepared { revision: 0, .. }
    ));

    // Forged token; stale revision is checked before the token.
    let forged = sessions
        .commit_edit(
            &sid,
            Some(0),
            Some(1),
            &params(json!({"token": "pt_forged", "geo": held["geo"]})),
            None,
        )
        .unwrap_err();
    assert!(gone(&forged));
    let stale = sessions
        .commit_edit(
            &sid,
            Some(5),
            Some(2),
            &params(json!({"token": token, "geo": held["geo"]})),
            None,
        )
        .unwrap_err();
    assert_eq!(stale.code, STALE_REVISION);
    // Missing geometry: refused and the preparation dropped (reference: cancel on require failure).
    let missing = sessions
        .commit_edit(
            &sid,
            Some(0),
            Some(3),
            &params(json!({"token": token})),
            None,
        )
        .unwrap_err();
    assert_eq!(
        (missing.code, missing.reason.as_ref()),
        (STALE_GEOMETRY, "missing_version")
    );
    assert!(gone(
        &sessions
            .commit_edit(
                &sid,
                Some(0),
                Some(4),
                &params(json!({"token": token, "geo": held["geo"]})),
                None
            )
            .unwrap_err()
    ));
    assert_eq!(
        sessions.outcome(&sid, OutcomeKey::Token(&token)).unwrap(),
        CommitOutcome::NotCommitted(TokenFate::Cancelled)
    );
    assert_eq!(snapshot(&sessions, &sid), before);

    // Two preparations: committing one supersedes the other.
    let a = prepare(&mut sessions, 0);
    let b = prepare(&mut sessions, 0);
    let a_token = a["token"].as_str().unwrap();
    let b_token = b["token"].as_str().unwrap();
    let committed = sessions
        .commit_edit(
            &sid,
            Some(0),
            Some(5),
            &params(json!({"token": a_token, "geo": a["geo"]})),
            None,
        )
        .unwrap();
    assert_eq!(committed["revision"], 1);
    assert_eq!(
        committed["state_id"],
        sessions.state(&sid).unwrap()["current_state_id"]
    );
    assert_eq!(sessions.take_events().len(), 1);
    // Reuse of the spent token, and the superseded one, refuse; the verified state stays.
    let after = snapshot(&sessions, &sid);
    for t in [a_token, b_token] {
        let error = sessions
            .commit_edit(
                &sid,
                Some(1),
                Some(6),
                &params(json!({"token": t, "geo": a["geo"]})),
                None,
            )
            .unwrap_err();
        assert!(gone(&error), "{error:?}");
    }
    assert_eq!(snapshot(&sessions, &sid), after);
    assert!(sessions.take_events().is_empty());
    match sessions.outcome(&sid, OutcomeKey::Token(a_token)).unwrap() {
        CommitOutcome::Committed(record) => {
            assert_eq!(json!(record.change_id), committed["change_id"]);
            assert_eq!(record.token.as_deref(), Some(a_token));
            assert_eq!(record.revision_before, 0);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        sessions.outcome(&sid, OutcomeKey::Token(b_token)).unwrap(),
        CommitOutcome::NotCommitted(TokenFate::Superseded)
    );
    // cancel_edit of a spent token cancels nothing.
    assert_eq!(
        sessions
            .cancel_edit(&sid, &params(json!({"token": a_token})))
            .unwrap(),
        json!({"ok": true, "cancelled": false})
    );
}

#[test]
fn tokens_from_another_session_are_refused() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let one = id(&open(&mut sessions, &fixture));
    let two = id(&open(&mut sessions, &fixture));
    let held = sessions
        .apply_edit(
            &one,
            Some(0),
            None,
            &params(json!({"command": {"kind": "test.mutation", "action": "touch", "page": 0, "prepare": true}})),
            None,
        )
        .unwrap();
    let error = sessions
        .commit_edit(
            &two,
            Some(0),
            Some(1),
            &params(json!({"token": held["token"], "geo": held["geo"]})),
            None,
        )
        .unwrap_err();
    assert_eq!(
        (error.code, error.reason.as_ref()),
        (STALE_GEOMETRY, "preparation_gone")
    );
    let state = sessions.state(&two).unwrap();
    let error = sessions
        .commit_edit(
            &one,
            Some(0),
            Some(2),
            &params(json!({"token": held["token"], "geo": state["pages"][0]["geo"]})),
            None,
        )
        .unwrap_err();
    assert_eq!(
        (error.code, error.reason.as_ref()),
        (STALE_GEOMETRY, "document_changed")
    );
}

#[test]
fn lost_acknowledgement_has_a_queryable_outcome_and_no_mutation_is_replayed() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let answer = apply(&mut sessions, &sid, 0, "touch", 41).unwrap();
    sessions.take_events();
    // The host lost `answer`. By request id and by change id the engine reports the commit.
    let by_request = sessions.outcome(&sid, OutcomeKey::Request(41)).unwrap();
    let CommitOutcome::Committed(record) = &by_request else {
        panic!("{by_request:?}")
    };
    assert_eq!(json!(record.change_id), answer["change_id"]);
    assert_eq!(json!(record.after_state_id), answer["state_id"]);
    assert_eq!((record.revision_before, record.revision), (0, 1));
    assert_eq!(record.request_id, Some(41));
    assert_eq!(
        sessions
            .outcome(&sid, OutcomeKey::Change(record.change_id.as_str()))
            .unwrap(),
        by_request
    );
    let value = by_request.to_value();
    assert_eq!(value["outcome"], "committed");
    assert_eq!(value["change"]["after_state_id"], answer["state_id"]);
    assert_eq!(
        sessions.outcome(&sid, OutcomeKey::Request(42)).unwrap(),
        CommitOutcome::Unknown
    );
    // Resubmitting the same edit (new id, old revision) is refused, never applied twice.
    let before = snapshot(&sessions, &sid);
    let error = apply(&mut sessions, &sid, 0, "touch", 43).unwrap_err();
    assert_eq!(error.code, STALE_REVISION);
    assert_eq!(snapshot(&sessions, &sid), before);
    assert_eq!(sessions.state(&sid).unwrap()["revision"], 1);
}

#[test]
fn layout_change_replaces_every_page_and_font_token() {
    let fixture = Fixture::new(3);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let answer = apply(&mut sessions, &sid, 0, "layout", 1).unwrap();
    assert_eq!(answer["layout_changed"], true);
    assert_eq!(answer["affected_pages"], json!([0, 1, 2]));
    assert!(answer.get("tokens").is_none());
    let state = sessions.state(&sid).unwrap();
    assert_ne!(state["layout"], initial["layout"]);
    for page in 0..3 {
        assert_ne!(state["pages"][page]["look"], initial["pages"][page]["look"]);
        assert_ne!(state["pages"][page]["geo"], initial["pages"][page]["geo"]);
    }
    let error = sessions
        .font(&sid, &params(json!({"xref": 1, "version": format!("{}.0.0", initial["document_id"].as_str().unwrap())})), None)
        .unwrap_err();
    assert_eq!(error.code, VERSION_GONE);
}

#[test]
fn revisions_are_monotonic_and_each_state_extends_the_previous_bytes() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let mut previous = sessions.verified_bytes(&sid).unwrap().1;
    let mut seen = std::collections::HashSet::new();
    seen.insert(sessions.state(&sid).unwrap()["current_state_id"].clone());
    for revision in 0..20_u64 {
        let action = if revision % 3 == 0 {
            "add_object"
        } else {
            "touch"
        };
        let answer = apply(&mut sessions, &sid, revision, action, 100 + revision).unwrap();
        assert_eq!(answer["revision"], revision + 1);
        assert!(
            seen.insert(answer["state_id"].clone()),
            "state ids are never reused"
        );
        let (disk, verified) = sessions.verified_bytes(&sid).unwrap();
        assert_eq!(disk, *verified);
        assert!(verified.starts_with(&previous));
        previous = verified;
    }
    let events = sessions.take_events();
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| e["service_seq"].as_u64().unwrap())
        .collect();
    assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
    let revisions: Vec<u64> = events
        .iter()
        .map(|e| e["state"]["revision"].as_u64().unwrap())
        .collect();
    assert_eq!(revisions, (1..=20).collect::<Vec<_>>());
    fixture.assert_source_unchanged();
}

#[test]
fn search_started_before_a_commit_ends_stale() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let search = sessions
        .search_call(
            &sid,
            "start_search",
            &params(json!({"query": "x", "expected_revision": 0})),
        )
        .unwrap();
    apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    assert!(!sessions.has_background());
    let error = sessions
        .search_call(
            &sid,
            "read_search",
            &params(json!({"search_id": search["search_id"]})),
        )
        .unwrap_err();
    assert_eq!(
        (error.code, error.reason.as_ref()),
        (STALE_REVISION, "search_stale")
    );
    let error = sessions
        .search_call(
            &sid,
            "start_search",
            &params(json!({"query": "x", "expected_revision": 0})),
        )
        .unwrap_err();
    assert_eq!(error.code, STALE_REVISION);
}

#[test]
fn dirty_session_refuses_require_clean_close_and_discard_releases_it() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let error = sessions.close(&sid, &params(json!({}))).unwrap_err();
    assert_eq!((error.code, error.reason.as_ref()), (REFUSED, "dirty"));
    assert_eq!(sessions.state(&sid).unwrap()["revision"], 1);
    let closed = sessions
        .close(&sid, &params(json!({"disposition": "discard"})))
        .unwrap();
    assert_eq!(closed["already"], false);
    fixture.assert_source_unchanged();
}

#[test]
fn unsupported_edit_kinds_refuse_after_the_revision_check() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let before = snapshot(&sessions, &sid);
    let command = params(json!({"command": {"kind": "unimplemented.edit", "page": 0}}));
    let stale = sessions
        .apply_edit(&sid, Some(3), Some(1), &command, None)
        .unwrap_err();
    assert_eq!(stale.code, STALE_REVISION);
    let refused = sessions
        .apply_edit(&sid, Some(0), Some(2), &command, None)
        .unwrap_err();
    assert_eq!(
        (refused.code, refused.reason.as_ref()),
        (UNAVAILABLE, "not_implemented")
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    assert!(sessions.take_events().is_empty());
    let caps = crate::capabilities::capabilities();
    assert_eq!(
        caps["edit_kinds"],
        json!(
            crate::annotations::KINDS
                .into_iter()
                .chain(crate::bookmarks::KINDS)
                .chain(crate::links::KINDS)
                .chain(crate::page_marks::KINDS)
                .chain(crate::privacy::KINDS)
                .chain(crate::pages::KINDS)
                .chain(crate::text_edit::KINDS)
                .chain(crate::formula::KINDS)
                .chain(["text.reflow"])
                .chain(crate::insert_text::KINDS).chain(crate::forms::KINDS).chain([crate::page_objects::KIND])
                .chain(crate::layers::KINDS).chain(crate::structure::KINDS)
                .collect::<Vec<_>>()
        )
    );
    assert_eq!(caps["editing"], true);
}

#[test]
fn verifier_refuses_full_rewrites_unless_declared_and_accepts_declared_appends() {
    let source = Arc::new(pdf(1));
    let before = Document::open(Arc::clone(&source)).unwrap();
    let page = pdfcraft_model::pages(&before)[0].obj;
    let mut staged = before.clone();
    staged
        .update_dict(page, |d| d.set(b"DfvTestRevision".to_vec(), Object::Int(1)))
        .unwrap();
    let options = pdfcraft_cos::SaveOptions {
        object_streams: false,
        ..Default::default()
    };
    let allowed = AllowedChanges {
        objects: [page.num].into(),
        pages: [0].into(),
        ..AllowedChanges::default()
    };
    let appended = Arc::new(pdfcraft_cos::write_incremental(&staged, &options).unwrap());
    let ok = verify::verify(&before, Arc::clone(&appended), &allowed, None, None).unwrap();
    assert_eq!(ok.changed, vec![page.num]);
    assert!(ok.added.is_empty() && ok.freed.is_empty());
    assert_eq!(ok.digest, verify::digest(&appended));
    // Undeclared object: the same bytes are refused against an empty allowed set.
    let error = verify::verify(
        &before,
        Arc::clone(&appended),
        &AllowedChanges::default(),
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(error.details["check"], "outside_allowed");
    assert_eq!(error.details["objects"], json!([page.num]));
    // A full rewrite does not preserve the prefix: refused unless declared.
    let full = Arc::new(pdfcraft_cos::write_full(&staged, &options).unwrap());
    let error = verify::verify(&before, Arc::clone(&full), &allowed, None, None).unwrap_err();
    assert_eq!(error.details["check"], "prefix");
    // Garbage after a valid prefix cannot be reopened as a clean revision.
    let mut garbage = source.as_ref().clone();
    garbage.extend_from_slice(b"\n9 0 obj\n<< /Broken\nstartxref\n12\n%%EOF\n");
    let error = verify::verify(&before, Arc::new(garbage), &allowed, None, None).unwrap_err();
    assert_eq!(error.code, INTEGRITY_FAILED);
}

#[test]
fn compressed_objects_are_compared_when_their_container_changes() {
    use pdfcraft_cos::{ObjRef, SaveOptions, Stream, XrefEntry};
    let original = Document::open(Arc::new(pdf(1))).unwrap();
    let packed = pdfcraft_cos::write_full(&original, &SaveOptions::default()).unwrap();
    let before = Document::open(Arc::new(packed)).unwrap();
    let page = pdfcraft_model::pages(&before)[0].obj;
    let Some(XrefEntry::InStream { stream, .. }) = before.xref_entry(page.num) else {
        panic!("fixture must store the page in an object stream");
    };
    let container = before.try_get(stream).unwrap();
    let Object::Stream(container) = container.as_ref() else {
        panic!("object stream")
    };
    let decoded = container.decoded_strict().unwrap();
    let mut changed = decoded.clone();
    let at = changed.windows(3).position(|v| v == b"200").unwrap();
    changed[at..at + 3].copy_from_slice(b"300");
    let mut dict = container.dict.clone();
    dict.remove(b"Filter");
    dict.remove(b"DecodeParms");
    let mut staged = before.clone();
    staged.set(
        ObjRef::new(stream, before.generation(stream)),
        Object::Stream(Stream::from_raw(dict, changed)),
    );
    let written =
        Arc::new(pdfcraft_cos::write_incremental(&staged, &SaveOptions::default()).unwrap());
    let reopened = Document::open(Arc::clone(&written)).unwrap();
    assert_eq!(before.xref_entry(page.num), reopened.xref_entry(page.num));
    assert_ne!(
        before.try_get(page.num).unwrap(),
        reopened.try_get(page.num).unwrap()
    );
    let allowed = AllowedChanges {
        objects: [stream].into(),
        new_objects: true,
        ..AllowedChanges::default()
    };
    let error = verify::verify(&before, written, &allowed, None, None).unwrap_err();
    assert_eq!(error.details["check"], "outside_allowed");
    assert!(
        error.details["objects"]
            .as_array()
            .unwrap()
            .contains(&json!(page.num))
    );
}

#[test]
fn incomplete_terminal_updates_and_reused_old_xrefs_are_refused() {
    let before = Document::open(Arc::new(pdf(1))).unwrap();
    let page = pdfcraft_model::pages(&before)[0].obj;
    let mut staged = before.clone();
    staged
        .update_dict(page, |d| d.set(b"DfvTestRevision".to_vec(), Object::Int(1)))
        .unwrap();
    let bytes = pdfcraft_cos::write_incremental(
        &staged,
        &pdfcraft_cos::SaveOptions {
            object_streams: false,
            ..Default::default()
        },
    )
    .unwrap();
    let allowed = AllowedChanges {
        objects: [page.num].into(),
        pages: [0].into(),
        ..AllowedChanges::default()
    };
    for cut in 1..32 {
        let mut incomplete = bytes.clone();
        incomplete.truncate(incomplete.len() - cut);
        // Removing only the final newline is still a complete PDF.
        if cut == 1 {
            continue;
        }
        assert!(
            verify::verify(&before, Arc::new(incomplete), &allowed, None, None).is_err(),
            "cut {cut}"
        );
    }
    let mut old = bytes;
    old.extend_from_slice(
        format!(
            "\nstartxref\n{}\n%%EOF\n",
            before.revisions().last().unwrap().xref_offset
        )
        .as_bytes(),
    );
    assert_eq!(
        verify::verify(&before, Arc::new(old), &allowed, None, None)
            .unwrap_err()
            .details["check"],
        "reopen"
    );
}

#[test]
fn a_candidate_cannot_replace_a_newer_or_foreign_verified_state() {
    use crate::transaction::Revisions;
    let bytes = Arc::new(pdf(1));
    let make = || {
        Revisions::new(
            Document::open(Arc::clone(&bytes)).unwrap(),
            verify::digest(&bytes),
            "doc".into(),
        )
        .unwrap()
    };
    let mut revisions = make();
    let command = crate::test_mutation::TestMutation {
        action: "touch".into(),
        page: 0,
    };
    let first = revisions.stage(&command, None).unwrap().unwrap();
    let stale = revisions.stage(&command, None).unwrap().unwrap();
    let foreign = revisions.stage(&command, None).unwrap().unwrap();
    revisions
        .publish(first, &mut |_| Ok(()), None, Some(1), None)
        .unwrap();
    let mut called = false;
    let error = revisions
        .publish(
            stale,
            &mut |_| {
                called = true;
                Ok(())
            },
            None,
            Some(2),
            None,
        )
        .err()
        .unwrap();
    assert_eq!(error.code, STALE_REVISION);
    assert!(!called);
    assert_eq!(revisions.revision(), 1);
    let mut other = make();
    assert_eq!(
        other
            .publish(
                foreign,
                &mut |_| {
                    called = true;
                    Ok(())
                },
                None,
                Some(3),
                None
            )
            .err()
            .unwrap()
            .code,
        STALE_GEOMETRY
    );
    assert!(!called);
    assert_eq!(other.revision(), 0);
}

#[test]
fn a_declared_page_edit_on_a_compressed_source_can_be_verified() {
    let original = Document::open(Arc::new(pdf(1))).unwrap();
    let before = Document::open(Arc::new(
        pdfcraft_cos::write_full(&original, &Default::default()).unwrap(),
    ))
    .unwrap();
    let page = pdfcraft_model::pages(&before)[0].obj;
    let mut staged = before.clone();
    staged
        .update_dict(page, |d| d.set(b"DfvTestRevision".to_vec(), Object::Int(1)))
        .unwrap();
    let bytes = Arc::new(
        pdfcraft_cos::write_incremental(
            &staged,
            &pdfcraft_cos::SaveOptions {
                object_streams: false,
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let allowed = AllowedChanges {
        objects: [page.num].into(),
        pages: [0].into(),
        ..AllowedChanges::default()
    };
    let result = verify::verify(&before, bytes, &allowed, None, None).unwrap();
    assert_eq!(result.changed, vec![page.num]);
}

#[test]
fn native_undo_redo_restore_exact_states_with_monotonic_revisions() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let first = apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let first_bytes = sessions.verified_bytes(&sid).unwrap().0;
    let second = apply(&mut sessions, &sid, 1, "touch_text", 2).unwrap();
    let second_bytes = sessions.verified_bytes(&sid).unwrap().0;
    let state = sessions.state(&sid).unwrap();
    assert_eq!(state["can_undo"], true);
    assert_eq!(state["undo_change_id"], second["change_id"]);
    let undo = sessions
        .restore_history(
            &sid,
            "undo",
            Some(2),
            &params(json!({"change_id":second["change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(undo["revision"], 3);
    assert_eq!(undo["state"]["current_state_id"], first["state_id"]);
    assert_eq!(sessions.verified_bytes(&sid).unwrap().0, first_bytes);
    assert_eq!(undo["state"]["redo_change_id"], second["change_id"]);
    let redo = sessions
        .restore_history(
            &sid,
            "redo",
            Some(3),
            &params(json!({"change_id":second["change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(redo["revision"], 4);
    assert_eq!(redo["state"]["current_state_id"], second["state_id"]);
    assert_eq!(sessions.verified_bytes(&sid).unwrap().0, second_bytes);
    let revert = sessions
        .restore_history(&sid, "revert_to_saved", Some(4), &params(json!({})), None)
        .unwrap();
    assert_eq!(revert["revision"], 5);
    assert_eq!(
        revert["state"]["current_state_id"],
        initial["current_state_id"]
    );
    assert_eq!(revert["state"]["dirty"], false);
    assert_eq!(revert["state"]["can_undo"], false);
    assert_eq!(revert["state"]["can_redo"], false);
    assert_eq!(sessions.verified_bytes(&sid).unwrap().0, fixture.original);
    assert_eq!(
        sessions
            .take_events()
            .iter()
            .map(|e| e["cause"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["edit", "edit", "undo", "redo", "revert"]
    );
    fixture.assert_source_unchanged();
}

#[test]
fn out_of_order_stale_and_cancelled_history_navigation_publish_nothing() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let first = apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let second = apply(&mut sessions, &sid, 1, "touch", 2).unwrap();
    sessions.take_events();
    let before = snapshot(&sessions, &sid);
    for (method, revision, change, code) in [
        ("undo", 2, first["change_id"].clone(), "PROTOCOL_ERROR"),
        ("redo", 2, second["change_id"].clone(), "PROTOCOL_ERROR"),
        ("undo", 0, second["change_id"].clone(), "STALE_REVISION"),
    ] {
        let error = sessions
            .restore_history(
                &sid,
                method,
                Some(revision),
                &params(json!({"change_id":change})),
                None,
            )
            .unwrap_err();
        assert_eq!(error.code, code);
        assert_eq!(snapshot(&sessions, &sid), before);
    }
    let control = ExecutionControl::default();
    control.cancel();
    assert_eq!(
        sessions
            .restore_history(
                &sid,
                "undo",
                Some(2),
                &params(json!({"change_id":second["change_id"]})),
                Some(&control)
            )
            .unwrap_err()
            .code,
        CANCELLED
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    assert!(sessions.take_events().is_empty());
}

#[test]
fn history_byte_limit_refuses_before_publication_and_keeps_the_redo_branch() {
    use crate::history::Direction;
    use crate::transaction::Revisions;
    let bytes = Arc::new(pdf(1));
    let mut revisions = Revisions::new(
        Document::open(Arc::clone(&bytes)).unwrap(),
        verify::digest(&bytes),
        "doc".into(),
    )
    .unwrap();
    let command = crate::test_mutation::TestMutation {
        action: "touch".into(),
        page: 0,
    };
    let candidate = revisions.stage(&command, None).unwrap().unwrap();
    let published = revisions
        .publish(candidate, &mut |_| Ok(()), None, Some(1), None)
        .unwrap();
    let change = published.record.change_id;
    let charged = revisions.history_description()["history_bytes"]
        .as_u64()
        .unwrap();
    assert!(charged > 0);
    revisions
        .restore(Direction::Undo, Some(&change), &mut |_| Ok(()), None)
        .unwrap();
    revisions.set_history_limit(charged);
    let before = revisions.history_description();
    let state = revisions.state().state_id.clone();
    let revision = revisions.revision();
    let candidate = revisions.stage(&command, None).unwrap().unwrap();
    let mut called = false;
    let error = revisions
        .publish(
            candidate,
            &mut |_| {
                called = true;
                Ok(())
            },
            None,
            Some(2),
            None,
        )
        .err()
        .unwrap();
    assert_eq!(error.code, "HISTORY_LIMIT");
    assert!(!called);
    assert_eq!(revisions.history_description(), before);
    assert_eq!(revisions.state().state_id, state);
    assert_eq!(revisions.revision(), revision);
    revisions
        .restore(Direction::Redo, Some(&change), &mut |_| Ok(()), None)
        .unwrap();
    assert_eq!(revisions.history_description()["can_undo"], true);
}

#[test]
fn failed_history_publication_leaves_both_stacks_and_verified_state_intact() {
    use crate::history::Direction;
    use crate::transaction::Revisions;
    let bytes = Arc::new(pdf(1));
    let mut revisions = Revisions::new(
        Document::open(Arc::clone(&bytes)).unwrap(),
        verify::digest(&bytes),
        "doc".into(),
    )
    .unwrap();
    let command = crate::test_mutation::TestMutation {
        action: "touch".into(),
        page: 0,
    };
    let candidate = revisions.stage(&command, None).unwrap().unwrap();
    let published = revisions
        .publish(candidate, &mut |_| Ok(()), None, Some(1), None)
        .unwrap();
    let before = revisions.history_description();
    let id = revisions.state().state_id.clone();
    let saved = Arc::clone(revisions.state().bytes());
    let result = revisions.restore(
        Direction::Undo,
        Some(&published.record.change_id),
        &mut |_| {
            Err(dfv_pdf_protocol::errors::ErrorBody::new(
                REFUSED,
                "Injected publication failure",
            ))
        },
        None,
    );
    assert_eq!(result.unwrap_err().code, REFUSED);
    assert_eq!(revisions.history_description(), before);
    assert_eq!(revisions.state().state_id, id);
    assert_eq!(revisions.state().bytes(), &saved);
    assert_eq!(revisions.revision(), 1);
}

#[test]
fn receipt_saved_checkpoint_uses_issued_exact_state_and_survives_a_new_branch() {
    let fixture = Fixture::new(2);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let a = apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let a_bytes = sessions.verified_bytes(&sid).unwrap().0;
    let path = fixture.dir.join("verified-export.pdf");
    std::fs::write(&path, &a_bytes).unwrap();
    let receipt = sessions
        .register_verified_export(
            &sid,
            path.to_str().unwrap(),
            a["state_id"].as_str().unwrap(),
        )
        .unwrap();
    let b = apply(&mut sessions, &sid, 1, "touch", 2).unwrap();
    let marked = sessions
        .mark_saved(&sid, &params(json!({"receipt":receipt})))
        .unwrap();
    assert_eq!(marked["dirty"], true);
    assert_eq!(marked["revision"], 2);
    assert_eq!(marked["saved_state_id"], a["state_id"]);
    let mut forged = receipt.clone();
    forged["destination"] = json!("forged");
    assert_eq!(
        sessions
            .mark_saved(&sid, &params(json!({"receipt":forged})))
            .unwrap_err()
            .reason,
        "unknown_receipt"
    );
    sessions
        .restore_history(
            &sid,
            "undo",
            Some(2),
            &params(json!({"change_id":b["change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(sessions.state(&sid).unwrap()["dirty"], false);
    sessions
        .restore_history(
            &sid,
            "undo",
            Some(3),
            &params(json!({"change_id":a["change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(sessions.state(&sid).unwrap()["dirty"], true);
    apply(&mut sessions, &sid, 4, "touch_text", 3).unwrap();
    assert_eq!(sessions.state(&sid).unwrap()["can_redo"], false);
    let reverted = sessions
        .restore_history(&sid, "revert_to_saved", Some(5), &params(json!({})), None)
        .unwrap();
    assert_eq!(reverted["state"]["dirty"], false);
    assert_eq!(reverted["state"]["current_state_id"], a["state_id"]);
    assert_eq!(sessions.verified_bytes(&sid).unwrap().0, a_bytes);
    // The destination is an independent persisted export of A; navigation never rewrites it.
    assert_eq!(std::fs::read(path).unwrap(), a_bytes);
    fixture.assert_source_unchanged();
}

#[test]
fn discarded_receipts_and_nonmatching_destinations_cannot_mark_a_state_saved() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let sid = id(&open(&mut sessions, &fixture));
    let a = apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let dest = fixture.dir.join("old-export.pdf");
    std::fs::write(&dest, sessions.verified_bytes(&sid).unwrap().0).unwrap();
    let receipt = sessions
        .register_verified_export(
            &sid,
            dest.to_str().unwrap(),
            a["state_id"].as_str().unwrap(),
        )
        .unwrap();
    sessions
        .restore_history(
            &sid,
            "undo",
            Some(1),
            &params(json!({"change_id":a["change_id"]})),
            None,
        )
        .unwrap();
    apply(&mut sessions, &sid, 2, "add_object", 2).unwrap();
    let before = snapshot(&sessions, &sid);
    assert_eq!(
        sessions
            .mark_saved(&sid, &params(json!({"receipt":receipt})))
            .unwrap_err()
            .reason,
        "state_discarded"
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    let current = before.0["current_state_id"].as_str().unwrap();
    assert_eq!(
        sessions
            .register_verified_export(&sid, dest.to_str().unwrap(), current)
            .unwrap_err()
            .reason,
        "export_mismatch"
    );
}

#[test]
fn long_history_retains_segments_only_and_revert_releases_abandoned_states() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    for n in 0..100 {
        apply(&mut sessions, &sid, n, "touch", n + 1).unwrap();
    }
    let state = sessions.state(&sid).unwrap();
    let saved = sessions.verified_bytes(&sid).unwrap().0;
    assert_eq!(
        state["history_bytes"].as_u64().unwrap(),
        (saved.len() - fixture.original.len()) as u64
    );
    for n in 0..100 {
        let state = sessions.state(&sid).unwrap();
        sessions
            .restore_history(
                &sid,
                "undo",
                Some(100 + n),
                &params(json!({"change_id":state["undo_change_id"]})),
                None,
            )
            .unwrap();
    }
    assert_eq!(sessions.state(&sid).unwrap()["dirty"], false);
    assert_eq!(sessions.state(&sid).unwrap()["can_redo"], true);
    assert_eq!(sessions.verified_bytes(&sid).unwrap().0, fixture.original);
    let reverted = sessions
        .restore_history(&sid, "revert_to_saved", Some(200), &params(json!({})), None)
        .unwrap();
    assert_eq!(reverted["state"]["history_bytes"], 0);
    assert_eq!(reverted["state"]["can_redo"], false);
}

#[test]
fn history_navigation_spends_prepared_tokens_and_invalidates_old_geometry() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let first = apply(&mut sessions, &sid, 0, "touch", 1).unwrap();
    let prepared=sessions.apply_edit(&sid,Some(1),Some(2),&params(json!({"command":{"kind":"test.mutation","action":"touch","page":0,"prepare":true}})),None).unwrap();
    let token = prepared["token"].as_str().unwrap();
    sessions
        .restore_history(
            &sid,
            "undo",
            Some(1),
            &params(json!({"change_id":first["change_id"]})),
            None,
        )
        .unwrap();
    let before = snapshot(&sessions, &sid);
    let error = sessions
        .commit_edit(
            &sid,
            Some(2),
            Some(3),
            &params(json!({"token":token,"geo":prepared["geo"]})),
            None,
        )
        .unwrap_err();
    assert_eq!(error.reason, "preparation_gone");
    assert_eq!(
        sessions.outcome(&sid, OutcomeKey::Token(token)).unwrap(),
        CommitOutcome::NotCommitted(TokenFate::Superseded)
    );
    assert_eq!(snapshot(&sessions, &sid), before);
    assert_ne!(before.0["pages"][0]["geo"], initial["pages"][0]["geo"]);
}

#[cfg(unix)]
#[test]
fn receipt_registration_refuses_a_fifo_without_waiting_for_a_writer() {
    let fixture = Fixture::new(1);
    let mut sessions = Sessions::default();
    let initial = open(&mut sessions, &fixture);
    let sid = id(&initial);
    let fifo = fixture.dir.join("not-an-export.pdf");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let start = std::time::Instant::now();
    let error = sessions
        .register_verified_export(
            &sid,
            fifo.to_str().unwrap(),
            initial["current_state_id"].as_str().unwrap(),
        )
        .unwrap_err();
    assert_eq!(error.reason, "export_mismatch");
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
    assert_eq!(sessions.state(&sid).unwrap(), initial);
}
