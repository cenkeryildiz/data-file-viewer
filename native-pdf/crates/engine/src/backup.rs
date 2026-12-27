//! Bounded, self-contained PDF Studio v2 backup manifests. Artifacts precede the
//! manifest and directory publication; unknown/corrupt records are never swept.
use blake2::{Blake2b, Digest, digest::consts::U32};
use dfv_pdf_protocol::errors::{ErrorBody, REFUSED, UNAVAILABLE};
use pdfcraft_cos::Document;
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
pub const MAX_STATES: usize = 4096;
const MAX_MANIFEST: u64 = 16 << 20;
const MAX_ARTIFACTS: u64 = (512 + 64) << 20;
pub struct Snapshot {
    pub states: Vec<Value>,
    pub artifacts: HashMap<String, Arc<Vec<u8>>>,
    pub cursor: Value,
}
pub struct Loaded {
    pub path: PathBuf,
    pub body: Value,
    pub history: crate::history::History,
    pub current: Arc<Vec<u8>>,
}
pub fn refused(reason: &'static str, msg: &str) -> ErrorBody {
    ErrorBody::new(REFUSED, msg).reason(reason)
}
fn io(e: std::io::Error) -> ErrorBody {
    ErrorBody::new(UNAVAILABLE, format!("Backup storage failed: {e}")).reason(
        if e.raw_os_error() == Some(28) {
            "disk_full"
        } else {
            "write_failed"
        },
    )
}
pub fn hash(bytes: &[u8]) -> String {
    Blake2b::<U32>::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}
fn name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "manifest.json"
        && s.as_bytes()[0] != b'.'
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
fn string<'a>(body: &'a Value, key: &str) -> Result<&'a str, ErrorBody> {
    body[key]
        .as_str()
        .ok_or_else(|| refused("corrupt_manifest", "A backup string is missing."))
}
fn need(ok: bool, reason: &'static str) -> Result<(), ErrorBody> {
    if ok {
        Ok(())
    } else {
        Err(refused(
            reason,
            "The backup manifest is malformed or exceeds this build's bounds.",
        ))
    }
}
fn plain_dir(path: &Path) -> Result<PathBuf, ErrorBody> {
    need(path.is_absolute(), "not_a_backup")?;
    let meta = fs::symlink_metadata(path).map_err(io)?;
    need(meta.is_dir() && !meta.file_type().is_symlink(), "symlink")?;
    Ok(path.to_path_buf())
}
fn plain_read(path: &Path, limit: u64) -> Result<Vec<u8>, ErrorBody> {
    let meta = fs::symlink_metadata(path).map_err(io)?;
    need(
        meta.is_file() && !meta.file_type().is_symlink() && meta.len() <= limit,
        "symlink",
    )?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(io)?;
    let before = file.metadata().map_err(io)?;
    need(before.is_file() && before.len() <= limit, "limit")?;
    let mut bytes = Vec::new();
    (&file)
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(io)?;
    let after = file.metadata().map_err(io)?;
    need(
        bytes.len() as u64 == before.len()
            && before.len() == after.len()
            && before.modified().ok() == after.modified().ok(),
        "hash_mismatch",
    )?;
    Ok(bytes)
}
pub fn read_manifest(path: &Path) -> Result<(PathBuf, Value), ErrorBody> {
    let path = plain_dir(path)?;
    let bytes = plain_read(&path.join("manifest.json"), MAX_MANIFEST)?;
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| {
        refused(
            "corrupt_manifest",
            "The backup manifest is incomplete JSON.",
        )
    })?;
    validate(&body)?;
    Ok((path, body))
}
pub fn validate(body: &Value) -> Result<(), ErrorBody> {
    need(body["format"] == "pdfstudio-backup", "not_a_backup")?;
    need(
        body["version"] == 1 || body["version"] == 2,
        "unsupported_version",
    )?;
    need(
        body["hash"] == "blake2b-256"
            && matches!(body["kind"].as_str(), Some("backup" | "recovery")),
        "corrupt_manifest",
    )?;
    need(
        id(string(body, "backup_id")?) && body["created"].as_f64().is_some_and(f64::is_finite),
        "corrupt_manifest",
    )?;
    let source = &body["source"];
    need(
        Path::new(string(source, "path")?).is_absolute()
            && source["length"].as_u64().is_some()
            && digest_string(&source["digest"])
            && source["info"].is_object()
            && body["settings"].is_object(),
        "corrupt_manifest",
    )?;
    let states = body["states"]
        .as_array()
        .ok_or_else(|| refused("corrupt_manifest", "No states."))?;
    let arts = body["artifacts"]
        .as_array()
        .ok_or_else(|| refused("corrupt_manifest", "No artifacts."))?;
    need(
        !states.is_empty() && states.len() <= MAX_STATES && states.len() == arts.len(),
        "limit",
    )?;
    let mut sizes = HashMap::new();
    let mut total = 0u64;
    for a in arts {
        let n = string(a, "name")?;
        let len = a["length"].as_u64().unwrap_or(0);
        need(name(n), "path_escape")?;
        need(
            len > 0 && len <= MAX_ARTIFACTS && sizes.insert(n, len).is_none(),
            "limit",
        )?;
        total = total
            .checked_add(len)
            .ok_or_else(|| refused("limit", "Artifact total overflow."))?;
    }
    need(total <= MAX_ARTIFACTS, "limit")?;
    let mut by = HashMap::new();
    let mut used = HashSet::new();
    for s in states {
        let sid = string(s, "state_id")?;
        let artifact = string(s, "artifact")?;
        need(
            id(sid)
                && by.insert(sid, s).is_none()
                && used.insert(artifact)
                && sizes.contains_key(artifact)
                && digest_string(&s["digest"])
                && s["pages"].as_u64().is_some_and(|n| n > 0 && n <= 10_000)
                && s["length"]
                    .as_u64()
                    .is_some_and(|n| n > 0 && n <= MAX_ARTIFACTS)
                && s["ops"].is_array(),
            "invalid_history",
        )?;
    }
    for s in states {
        let sid = string(s, "state_id")?;
        let length = s["length"].as_u64().unwrap_or(0);
        let size = sizes[string(s, "artifact")?];
        if s["kind"] == "segment" {
            let base = by
                .get(string(s, "base")?)
                .ok_or_else(|| refused("invalid_history", "Unknown segment base."))?;
            need(
                length.checked_sub(base["length"].as_u64().unwrap_or(u64::MAX)) == Some(size),
                "invalid_history",
            )?;
        } else {
            need(
                matches!(s["kind"].as_str(), Some("baseline" | "snapshot"))
                    && s["base"].is_null()
                    && length == size,
                "invalid_history",
            )?;
        }
        if body["version"] == 1
            && let Some(parent) = s["parent"].as_str()
        {
            let previous = by
                .get(parent)
                .and_then(|p| p["ops"].as_array())
                .ok_or_else(|| refused("invalid_history", "Missing v1 parent operations."))?;
            need(
                s["ops"]
                    .as_array()
                    .is_some_and(|ops| ops.starts_with(previous)),
                "invalid_history",
            )?;
        }
        for field in ["base", "parent"] {
            let mut seen = HashSet::new();
            let mut at = Some(sid);
            while let Some(key) = at {
                need(seen.insert(key), "invalid_history")?;
                let row = by
                    .get(key)
                    .ok_or_else(|| refused("invalid_history", "Unknown history parent."))?;
                at = if row[field].is_null() {
                    None
                } else {
                    Some(string(row, field)?)
                };
            }
        }
    }
    let c = &body["cursor"];
    need(id(string(c, "initial")?), "invalid_history")?;
    for key in ["current", "saved"] {
        need(by.contains_key(string(c, key)?), "invalid_history")?;
    }
    let undo = c["undo"]
        .as_array()
        .ok_or_else(|| refused("invalid_history", "No undo stack."))?;
    let redo = c["redo"]
        .as_array()
        .ok_or_else(|| refused("invalid_history", "No redo stack."))?;
    need(undo.len() + redo.len() <= MAX_STATES, "limit")?;
    let mut ids = HashSet::new();
    for row in undo.iter().chain(redo) {
        need(
            id(string(row, "change_id")?)
                && ids.insert(string(row, "change_id")?)
                && string(row, "label")?.chars().count() <= 256
                && row.get("fonts").is_none_or(|v| {
                    v.as_array()
                        .is_some_and(|f| f.iter().all(|n| n.as_u64().is_some()))
                })
                && by.contains_key(string(row, "before_state_id")?)
                && by.contains_key(string(row, "after_state_id")?)
                && row["pages"]
                    .as_array()
                    .is_some_and(|p| p.iter().all(|v| v.as_u64().is_some()))
                && row["layout_changed"].is_boolean(),
            "invalid_history",
        )?;
    }
    for pair in undo.windows(2) {
        need(
            pair[0]["after_state_id"] == pair[1]["before_state_id"],
            "invalid_history",
        )?;
    }
    for pair in redo.windows(2) {
        need(
            pair[0]["before_state_id"] == pair[1]["after_state_id"],
            "invalid_history",
        )?;
    }
    need(
        undo.last()
            .is_none_or(|x| x["after_state_id"] == c["current"])
            && redo
                .last()
                .is_none_or(|x| x["before_state_id"] == c["current"])
            && body["dirty"].as_bool() == Some(c["current"] != c["saved"]),
        "invalid_history",
    )?;
    Ok(())
}
fn digest_string(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
pub fn rebuild(
    body: &Value,
    artifacts: &HashMap<String, Arc<Vec<u8>>>,
    id: &str,
) -> Result<Arc<Vec<u8>>, ErrorBody> {
    let states = body["states"]
        .as_array()
        .ok_or_else(|| refused("invalid_history", "No states."))?;
    let by: HashMap<_, _> = states
        .iter()
        .filter_map(|s| s["state_id"].as_str().map(|id| (id, s)))
        .collect();
    let mut chain = Vec::new();
    let mut at = id;
    let mut seen = HashSet::new();
    loop {
        need(seen.insert(at), "invalid_history")?;
        let s = by
            .get(at)
            .ok_or_else(|| refused("invalid_history", "Missing state."))?;
        chain.push(*s);
        if s["kind"] != "segment" {
            break;
        }
        at = string(s, "base")?;
    }
    let target = by[id];
    let length = target["length"].as_u64().unwrap_or(0) as usize;
    let mut bytes = Vec::new();
    bytes
        .try_reserve(length)
        .map_err(|_| refused("limit", "Cannot allocate restored state."))?;
    for s in chain.into_iter().rev() {
        bytes.extend_from_slice(
            artifacts
                .get(string(s, "artifact")?)
                .ok_or_else(|| refused("hash_mismatch", "Missing artifact."))?,
        );
    }
    need(
        bytes.len() == length && hash(&bytes) == target["digest"],
        "hash_mismatch",
    )?;
    Ok(Arc::new(bytes))
}
pub fn load(path: &Path) -> Result<Loaded, ErrorBody> {
    let (path, body) = read_manifest(path)?;
    let mut artifacts = HashMap::new();
    for a in body["artifacts"].as_array().unwrap() {
        let n = string(a, "name")?;
        let len = a["length"].as_u64().unwrap();
        let bytes = plain_read(&path.join(n), len)?;
        need(bytes.len() as u64 == len, "hash_mismatch")?;
        artifacts.insert(n.to_owned(), Arc::new(bytes));
    }
    // Check every stored state, including abandoned branches retained for saved state.
    for s in body["states"].as_array().unwrap() {
        let bytes = rebuild(&body, &artifacts, string(s, "state_id")?)?;
        let doc = Document::open(bytes)
            .map_err(|_| refused("restore_refused", "A stored PDF state cannot reopen."))?;
        need(
            doc.security().is_none()
                && doc.repair_log().is_empty()
                && pdfcraft_model::pages(&doc).len() as u64 == s["pages"].as_u64().unwrap(),
            "restore_refused",
        )?;
    }
    let history = crate::history::History::from_backup(&body, &artifacts)?;
    let current = history.current_bytes()?;
    Ok(Loaded {
        path,
        body,
        history,
        current,
    })
}
fn sync_dir(path: &Path) -> Result<(), ErrorBody> {
    File::open(path).and_then(|f| f.sync_all()).map_err(io)
}
fn write_file(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let mut opt = OpenOptions::new();
    opt.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opt.mode(0o600);
    }
    let mut f = opt.open(path).map_err(io)?;
    f.write_all(bytes).and_then(|_| f.sync_all()).map_err(io)?;
    need(
        plain_read(path, bytes.len() as u64)? == bytes,
        "hash_mismatch",
    )
}
// Fault hooks exist only in the explicit test build; production ignores all test env.
#[cfg(any(test, feature = "test-mutations"))]
fn write_attempt() -> usize {
    static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}
#[cfg(not(any(test, feature = "test-mutations")))]
fn write_attempt() -> usize {
    0
}
fn checkpoint(stage: &str, attempt: usize) -> Result<(), ErrorBody> {
    #[cfg(any(test, feature = "test-mutations"))]
    {
        let after = std::env::var("DFV_TEST_BACKUP_AFTER")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        if attempt >= after
            && let Ok(fault) = std::env::var("DFV_TEST_BACKUP_FAULT")
        {
            if fault == format!("pause:{stage}") {
                eprintln!("D49_TEST checkpoint {stage}");
                std::thread::sleep(std::time::Duration::from_secs(15));
            }
            if fault == format!("fail:{stage}") {
                return Err(io(std::io::Error::other(
                    "Injected backup publication failure",
                )));
            }
            if fault == format!("disk_full:{stage}") {
                return Err(io(std::io::Error::from_raw_os_error(28)));
            }
            if fault == format!("read_only:{stage}") {
                return Err(io(std::io::Error::from_raw_os_error(13)));
            }
        }
    }
    #[cfg(not(any(test, feature = "test-mutations")))]
    let _ = (stage, attempt);
    Ok(())
}
fn staging_marker(snapshot: &Snapshot, nonce: &str) -> Value {
    json!({"format":"dfv-native-backup-staging","version":1,"pid":std::process::id(),"nonce":nonce,"artifacts":snapshot.artifacts.keys().collect::<Vec<_>>()})
}
pub fn write(
    root: &Path,
    body: &Value,
    snapshot: &Snapshot,
    recovery: bool,
) -> Result<PathBuf, ErrorBody> {
    validate(body)?;
    fs::create_dir_all(root).map_err(io)?;
    let root = fs::canonicalize(root).map_err(io)?;
    let nonce = crate::transaction::random_hex(12)?;
    let partial = root.join(format!(".pdfstudio_{}_partial_{nonce}", std::process::id()));
    let final_path = root.join(if recovery {
        format!(".pdfstudio_{}_recovery_{nonce}", std::process::id())
    } else {
        string(body, "backup_id")?.to_owned()
    });
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(&partial).map_err(io)?;
    let attempt = write_attempt();
    let result = (|| {
        write_file(
            &partial.join("owner.json"),
            &serde_json::to_vec(&staging_marker(snapshot, &nonce))
                .map_err(|_| refused("unserialisable", "Cannot encode staging ownership."))?,
        )?;
        sync_dir(&partial)?;
        checkpoint("before_artifacts", attempt)?;
        for (name, bytes) in &snapshot.artifacts {
            checkpoint("before_artifact_write", attempt)?;
            write_file(&partial.join(name), bytes)?;
            checkpoint("after_artifact_flush", attempt)?;
        }
        let bytes = serde_json::to_vec(body)
            .map_err(|_| refused("unserialisable", "Cannot encode the backup manifest."))?;
        need(bytes.len() as u64 <= MAX_MANIFEST, "limit")?;
        checkpoint("before_manifest_write", attempt)?;
        write_file(&partial.join("manifest.json"), &bytes)?;
        checkpoint("after_manifest_flush", attempt)?;
        fs::remove_file(partial.join("owner.json")).map_err(io)?;
        sync_dir(&partial)?;
        checkpoint("before_rename", attempt)?;
        fs::rename(&partial, &final_path).map_err(io)?;
        checkpoint("after_rename", attempt)?;
        sync_dir(&root)?;
        checkpoint("after_parent_flush", attempt)?;
        Ok(final_path.clone())
    })();
    if result.is_err() {
        let _ = remove_owned_partial(&partial, snapshot);
    }
    result
}
fn remove_owned_partial(path: &Path, snapshot: &Snapshot) -> Result<(), ErrorBody> {
    for n in snapshot
        .artifacts
        .keys()
        .chain(std::iter::once(&"manifest.json".to_owned()))
    {
        let _ = fs::remove_file(path.join(n));
    }
    let _ = fs::remove_file(path.join("owner.json"));
    fs::remove_dir(path).map_err(io)
}
pub fn manifest(
    snapshot: &Snapshot,
    source: Value,
    session: &str,
    revision: u64,
    recovery: bool,
    cause: &str,
) -> Value {
    json!({"format":"pdfstudio-backup","version":2,"kind":if recovery{"recovery"}else{"backup"},"backup_id":format!("bk_{}",crate::transaction::random_hex(12).unwrap_or_else(|_|format!("{}",std::process::id()))),"created":SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64(),"hash":"blake2b-256","owner":{"pid":std::process::id(),"session_id":session,"revision":revision},"source":source,"settings":{"options":{}},"artifacts":snapshot.artifacts.iter().map(|(name,b)|json!({"name":name,"length":b.len()})).collect::<Vec<_>>(),"states":snapshot.states,"cursor":snapshot.cursor,"dirty":snapshot.cursor["current"]!=snapshot.cursor["saved"],"cause":cause})
}
fn owned_files(path: &Path, body: &Value) -> Result<Vec<PathBuf>, ErrorBody> {
    let mut names: HashSet<_> = body["artifacts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["name"].as_str().map(str::to_owned))
        .chain(std::iter::once("manifest.json".to_owned()))
        .collect();
    let mut files = Vec::new();
    for entry in fs::read_dir(path).map_err(io)? {
        let entry = entry.map_err(io)?;
        need(
            names.remove(&entry.file_name().to_string_lossy().into_owned())
                && entry.file_type().map_err(io)?.is_file(),
            "not_a_backup",
        )?;
        files.push(entry.path());
    }
    need(names.is_empty(), "not_a_backup")?;
    Ok(files)
}

pub fn stored_bytes(path: &Path, body: &Value) -> Result<u64, ErrorBody> {
    owned_files(path, body)?.iter().try_fold(0u64, |total, file| {
        total
            .checked_add(fs::symlink_metadata(file).map_err(io)?.len())
            .ok_or_else(|| refused("limit", "Backup size overflow."))
    })
}

pub fn manifest_fingerprint(body: &Value) -> String {
    hash(body.to_string().as_bytes())
}

pub fn delete_obsolete(path: &Path, backup_id: &str, approved: &Value) -> Result<bool, ErrorBody> {
    let (path, body) = read_manifest(path)?;
    let pid = crate::owner::recovery_owner(
        path.file_name().unwrap_or_default().to_str().unwrap_or(""),
    )
    .ok_or_else(|| refused("not_a_backup", "Unknown recovery owner."))?;
    need(
        body["kind"] == "recovery"
            && body["dirty"] == true
            && body["cursor"]["current"] != body["cursor"]["saved"]
            && body["owner"]["pid"].as_u64() == Some(u64::from(pid))
            && crate::owner::life(pid) == crate::owner::Life::Dead,
        "owner_alive",
    )?;
    need(
        body["created"] == approved["created"]
            && approved["fingerprint"] == manifest_fingerprint(&body)
            && approved["bytes"].as_u64() == Some(stored_bytes(&path, &body)?),
        "backup_changed",
    )?;
    // Corrupt recoveries remain available for repair rather than being mistaken for obsolete data.
    load(&path)?;
    delete(&path, backup_id)
}

pub fn delete(path: &Path, backup_id: &str) -> Result<bool, ErrorBody> {
    if !path.exists() {
        return Ok(false);
    }
    let (path, body) = read_manifest(path)?;
    need(body["backup_id"] == backup_id, "not_a_backup")?;
    if body["kind"] == "recovery" {
        let pid = crate::owner::recovery_owner(
            path.file_name().unwrap_or_default().to_str().unwrap_or(""),
        )
        .ok_or_else(|| refused("not_a_backup", "Unknown recovery owner."))?;
        need(
            pid == std::process::id() || crate::owner::life(pid) == crate::owner::Life::Dead,
            "owner_alive",
        )?;
    }
    // Refuse unexpected files instead of recursively removing a directory tree.
    for file in owned_files(&path, &body)? {
        fs::remove_file(file).map_err(io)?;
    }
    fs::remove_dir(&path).map_err(io)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent)?;
    }
    Ok(true)
}
pub fn source_status(source: &Value) -> &'static str {
    let path = Path::new(source["path"].as_str().unwrap_or(""));
    match plain_read(path, MAX_ARTIFACTS) {
        Ok(b)
            if b.len() as u64 == source["length"].as_u64().unwrap_or(u64::MAX)
                && hash(&b) == source["digest"] =>
        {
            "unchanged"
        }
        Ok(_) => "changed",
        Err(_) => {
            if path.exists() {
                "changed"
            } else {
                "missing"
            }
        }
    }
}

/// Reclaim only expired owned staging without any manifest. A complete, corrupt,
/// unknown or live record is retained even when its directory has a partial name.
pub fn sweep_partials(root: &Path) -> usize {
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.take(256).flatten() {
        let filename = entry.file_name();
        let filename = filename.to_string_lossy();
        let Some(tail) = filename.strip_prefix(".pdfstudio_") else {
            continue;
        };
        let Some((pid, nonce)) = tail.split_once("_partial_") else {
            continue;
        };
        let Ok(pid) = pid.parse::<u32>() else {
            continue;
        };
        if nonce.len() != 24
            || !nonce.bytes().all(|b| b.is_ascii_hexdigit())
            || crate::owner::life(pid) != crate::owner::Life::Dead
        {
            continue;
        }
        let path = entry.path();
        if !entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
            || fs::symlink_metadata(path.join("manifest.json")).is_ok()
        {
            continue;
        }
        if !fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age.as_secs() >= 24 * 3600)
        {
            continue;
        }
        let Ok(bytes) = plain_read(&path.join("owner.json"), 1 << 20) else {
            continue;
        };
        let Ok(marker) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if marker["format"] != "dfv-native-backup-staging"
            || marker["version"] != 1
            || marker["pid"].as_u64() != Some(u64::from(pid))
            || marker["nonce"] != nonce
        {
            continue;
        }
        let Some(names) = marker["artifacts"]
            .as_array()
            .filter(|v| !v.is_empty() && v.len() <= MAX_STATES)
        else {
            continue;
        };
        let mut allowed = HashSet::from(["owner.json".to_owned()]);
        let mut good = true;
        for n in names {
            let Some(n) = n.as_str().filter(|n| name(n) && *n != "owner.json") else {
                good = false;
                break;
            };
            if !allowed.insert(n.to_owned()) {
                good = false;
                break;
            }
        }
        if !good {
            continue;
        }
        let Ok(children) =
            fs::read_dir(&path).and_then(|e| e.take(MAX_STATES + 2).collect::<Result<Vec<_>, _>>())
        else {
            continue;
        };
        if children.len() > allowed.len()
            || children.iter().any(|e| {
                !allowed.contains(&e.file_name().to_string_lossy().into_owned())
                    || !e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink())
            })
        {
            continue;
        }
        // This manifest-less set is staged copies, never an acknowledged backup.
        for child in children {
            if fs::remove_file(child.path()).is_err() {
                good = false;
                break;
            }
        }
        if good && fs::remove_dir(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}
