use crate::export::{self, Protection};
use crate::session::Sessions;
use dfv_pdf_protocol::ExecutionControl;
use serde_json::{Map, Value, json};
use std::path::PathBuf;

struct Fixture {
    dir: PathBuf,
    source: PathBuf,
    bytes: Vec<u8>,
}
impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "dfv-export-test-{}",
            crate::transaction::random_hex(16).unwrap()
        ));
        std::fs::create_dir(&dir).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let source = dir.join("source.pdf");
        let bytes = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../dfv-pdf/tests/fixtures/three_pages.pdf"
        ))
        .to_vec();
        std::fs::write(&source, &bytes).unwrap();
        Self { dir, source, bytes }
    }
    fn open(&self, sessions: &mut Sessions) -> Value {
        sessions
            .open(&params(json!({"source_path":self.source})))
            .unwrap()
    }
    fn protection(&self) -> Protection {
        Protection {
            paths: vec![self.source.clone()],
            identities: vec![export::FileIdentity::of(
                &std::fs::metadata(&self.source).unwrap(),
            )],
        }
    }
    fn files(&self) -> Vec<PathBuf> {
        let mut paths: Vec<_> = std::fs::read_dir(&self.dir)
            .unwrap()
            .map(|p| p.unwrap().path())
            .collect();
        paths.sort();
        paths
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        assert_eq!(std::fs::read(&self.source).unwrap(), self.bytes);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
fn params(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}
fn rotate(sessions: &mut Sessions, state: &Value) -> Value {
    sessions.apply_edit(state["session_id"].as_str().unwrap(),state["revision"].as_u64(),None,&params(json!({"command":{"kind":"page.rotate","pages":[0],"degrees":90,"layout":state["layout"]}})),None).unwrap();
    sessions
        .state(state["session_id"].as_str().unwrap())
        .unwrap()
}

#[test]
fn ordinary_export_receipt_drives_save_undo_redo_without_rewriting_source() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    let changed = rotate(&mut sessions, &initial);
    let destination = fixture.dir.join("saved.pdf");
    let result = sessions
        .export_verified(
            id,
            Some(1),
            &params(json!({"destination":destination})),
            None,
        )
        .unwrap();
    let exported = std::fs::read(&destination).unwrap();
    assert_eq!(exported, sessions.verified_bytes(id).unwrap().0);
    assert_eq!(sessions.state(id).unwrap(), changed);
    assert_eq!(result["receipt"]["state_id"], changed["current_state_id"]);
    assert_eq!(
        sessions
            .mark_saved(id, &params(json!({"receipt":result["receipt"]})))
            .unwrap()["dirty"],
        false
    );
    let undone = sessions
        .restore_history(
            id,
            "undo",
            Some(1),
            &params(json!({"change_id":changed["undo_change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(undone["state"]["dirty"], true);
    let redone = sessions
        .restore_history(
            id,
            "redo",
            Some(2),
            &params(json!({"change_id":changed["undo_change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(redone["state"]["dirty"], false);
    assert_eq!(std::fs::read(&destination).unwrap(), exported);
    assert_eq!(
        sessions
            .take_events()
            .iter()
            .map(|e| e["cause"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["edit", "saved", "undo", "redo"]
    );
}

#[test]
fn a_smaller_copy_export_carries_a_receipt_that_marks_the_state_saved() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    let a = rotate(&mut sessions, &initial);
    let result = sessions
        .export_verified(id, Some(1), &params(json!({"compact":true})), None)
        .unwrap();
    let receipt = &result["receipt"];
    assert_eq!(result["compact"], true);
    assert_eq!(receipt["compact"], true);
    assert_eq!(receipt["state_id"], a["current_state_id"]);
    let written = std::fs::read(result["path"].as_str().unwrap()).unwrap();
    assert_eq!(receipt["file_length"], written.len());
    assert_eq!(receipt["file_digest"], crate::verify::digest(&written));
    assert_eq!(result["length"], written.len());
    let marked = sessions
        .mark_saved(id, &params(json!({"receipt":receipt})))
        .unwrap();
    assert_eq!(marked["dirty"], false);
    assert_eq!(marked["saved_state_id"], a["current_state_id"]);
}

#[test]
fn a_delayed_real_export_receipt_marks_its_state_and_not_a_later_edit() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    let a = rotate(&mut sessions, &initial);
    let result = sessions
        .export_verified(id, Some(1), &params(json!({})), None)
        .unwrap();
    assert_eq!(
        PathBuf::from(result["path"].as_str().unwrap()),
        fixture.dir.join("edited_source.pdf")
    );
    let b = rotate(&mut sessions, &a);
    let marked = sessions
        .mark_saved(id, &params(json!({"receipt":result["receipt"]})))
        .unwrap();
    assert_eq!(marked["dirty"], true);
    assert_eq!(marked["saved_state_id"], a["current_state_id"]);
    let undone = sessions
        .restore_history(
            id,
            "undo",
            Some(2),
            &params(json!({"change_id":b["undo_change_id"]})),
            None,
        )
        .unwrap();
    assert_eq!(undone["state"]["dirty"], false);
}

#[test]
fn export_refuses_stale_revision_compaction_and_owned_paths_before_staging() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    for (revision, parameters, reason) in [
        (1, json!({}), "stale_revision"),
        (0, json!({"compact":"yes"}), "compact_argument"),
        (
            0,
            json!({"destination":fixture.source}),
            "protected_destination",
        ),
        (
            0,
            json!({"destination":fixture.dir}),
            "export_destination_type",
        ),
    ] {
        assert_eq!(
            sessions
                .export_verified(id, Some(revision), &params(parameters), None)
                .unwrap_err()
                .reason,
            reason
        );
        assert_eq!(sessions.state(id).unwrap(), initial);
        assert_eq!(
            fixture.files().as_slice(),
            std::slice::from_ref(&fixture.source)
        );
    }
    let control = ExecutionControl::default();
    control.cancel();
    assert_eq!(
        sessions
            .export_verified(id, Some(0), &params(json!({})), Some(&control))
            .unwrap_err()
            .code,
        "CANCELLED"
    );
    assert_eq!(
        fixture.files().as_slice(),
        std::slice::from_ref(&fixture.source)
    );
}

#[test]
fn export_protects_every_live_source_and_the_original_inode_after_rename() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    let _other = other.open(&mut sessions);
    assert_eq!(
        sessions
            .export_verified(
                id,
                Some(0),
                &params(json!({"destination":other.source})),
                None
            )
            .unwrap_err()
            .reason,
        "protected_destination"
    );
    let alias = fixture.dir.join("source-hardlink.pdf");
    std::fs::hard_link(&fixture.source, &alias).unwrap();
    assert_eq!(
        sessions
            .export_verified(id, Some(0), &params(json!({"destination":alias})), None)
            .unwrap_err()
            .reason,
        "protected_destination"
    );
    let original = fixture.dir.join("original-renamed.pdf");
    std::fs::rename(&fixture.source, &original).unwrap();
    std::fs::write(&fixture.source, &fixture.bytes).unwrap();
    assert_eq!(
        sessions
            .export_verified(id, Some(0), &params(json!({"destination":alias})), None)
            .unwrap_err()
            .reason,
        "protected_destination"
    );
    assert_eq!(std::fs::read(original).unwrap(), fixture.bytes);
}

#[test]
fn receipt_retention_is_bounded_and_old_receipts_cannot_mark_saved() {
    let fixture = Fixture::new();
    let mut sessions = Sessions::default();
    let initial = fixture.open(&mut sessions);
    let id = initial["session_id"].as_str().unwrap();
    let mut first = Value::Null;
    let mut last = Value::Null;
    for n in 0..65 {
        let result = sessions
            .export_verified(id, Some(0), &params(json!({})), None)
            .unwrap();
        if n == 0 {
            first = result["receipt"].clone();
        }
        last = result["receipt"].clone();
    }
    assert_eq!(
        sessions
            .mark_saved(id, &params(json!({"receipt":first})))
            .unwrap_err()
            .reason,
        "unknown_receipt"
    );
    assert_eq!(
        sessions
            .mark_saved(id, &params(json!({"receipt":last})))
            .unwrap()["dirty"],
        false
    );
    assert_eq!(fixture.files().len(), 2);
}

#[test]
fn prepublication_cancellation_corruption_and_destination_replacement_preserve_the_old_file() {
    let fixture = Fixture::new();
    let target = fixture.dir.join("out.pdf");
    std::fs::write(&target, b"previous export").unwrap();
    let digest = crate::verify::digest(&fixture.bytes);
    let protection = fixture.protection();
    let cancelled = ExecutionControl::default();
    let error = export::publish_impl(
        &target,
        &fixture.bytes,
        &digest,
        &protection,
        Some(&cancelled),
        &mut |_, _| {
            cancelled.cancel();
            Ok(())
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.code, "CANCELLED");
    assert_eq!(std::fs::read(&target).unwrap(), b"previous export");
    let error = export::publish_impl(
        &target,
        &fixture.bytes,
        &digest,
        &protection,
        None,
        &mut |_, staged| {
            std::fs::write(staged, b"truncated").unwrap();
            Ok(())
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.reason, "export_state_mismatch");
    assert_eq!(std::fs::read(&target).unwrap(), b"previous export");
    let error = export::publish_impl(
        &target,
        &fixture.bytes,
        &digest,
        &protection,
        None,
        &mut |_, _| {
            std::fs::write(&target, b"external replacement").unwrap();
            Ok(())
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.reason, "export_destination_changed");
    assert_eq!(std::fs::read(&target).unwrap(), b"external replacement");
    assert_eq!(fixture.files().len(), 2);
}

#[test]
fn protected_directories_and_hardlinks_to_their_members_cannot_be_export_targets() {
    let fixture = Fixture::new();
    let owned = fixture.dir.join("owned-work");
    std::fs::create_dir(&owned).unwrap();
    let member = owned.join("working.pdf");
    std::fs::write(&member, b"private").unwrap();
    let alias = fixture.dir.join("outside-alias.pdf");
    std::fs::hard_link(&member, &alias).unwrap();
    let protection = Protection {
        paths: vec![owned.clone()],
        identities: vec![],
    };
    assert_eq!(
        protection.check(&owned.join("new.pdf")).unwrap_err().reason,
        "protected_destination"
    );
    assert_eq!(
        protection.check(&alias).unwrap_err().reason,
        "protected_destination"
    );
    assert_eq!(std::fs::read(&member).unwrap(), b"private");
}

#[test]
fn postpublication_cancellation_keeps_success_and_replacement_tampering_is_unconfirmed() {
    let fixture = Fixture::new();
    let target = fixture.dir.join("published.pdf");
    let digest = crate::verify::digest(&fixture.bytes);
    let control = ExecutionControl::default();
    export::publish_impl(
        &target,
        &fixture.bytes,
        &digest,
        &fixture.protection(),
        Some(&control),
        &mut |stage, _| {
            if stage == "published" {
                control.cancel();
            }
            Ok(())
        },
    )
    .ok()
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), fixture.bytes);
    let error = export::publish_impl(
        &target,
        &fixture.bytes,
        &digest,
        &fixture.protection(),
        None,
        &mut |stage, path| {
            if stage == "published" {
                std::fs::write(path, b"external change after replacement").unwrap();
            }
            Ok(())
        },
    )
    .err()
    .unwrap();
    assert_eq!(error.reason, "export_outcome_unconfirmed");
    assert_eq!(error.details["outcome"], "unconfirmed");
    assert_eq!(
        std::fs::read(target).unwrap(),
        b"external change after replacement"
    );
}

#[cfg(unix)]
#[test]
fn symlink_targets_and_fifo_readback_refuse_without_blocking() {
    let fixture = Fixture::new();
    let link = fixture.dir.join("link.pdf");
    std::os::unix::fs::symlink(&fixture.source, &link).unwrap();
    assert_eq!(
        export::destination(&fixture.source, link.to_str())
            .unwrap_err()
            .reason,
        "export_symlink"
    );
    let fifo = fixture.dir.join("fifo.pdf");
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let start = std::time::Instant::now();
    assert_eq!(
        export::verify_file(&fifo, 0, "").unwrap_err().reason,
        "export_state_mismatch"
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn a_non_utf8_resolved_path_refuses_before_receipt_serialization() {
    use std::os::unix::ffi::OsStringExt;
    // APFS rejects these names at creation; exercise the protocol boundary
    // directly for filesystems where a UTF-8 symlink can resolve to this path.
    let path = PathBuf::from(std::ffi::OsString::from_vec(
        b"/folder-\xff/output.pdf".to_vec(),
    ));
    assert_eq!(
        export::ensure_wire_path(&path).unwrap_err().reason,
        "export_path_encoding"
    );
    assert!(export::ensure_wire_path(std::path::Path::new("/çalışma σ/output.pdf")).is_ok());
}
