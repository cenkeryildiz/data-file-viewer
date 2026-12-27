//! Ordinary export copies the verified bytes verbatim. It never reserializes or
//! marks history clean. Every owned identity is guarded again before publication.
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INTEGRITY_FAILED, INVALID_ARGUMENT, REFUSED};
use serde_json::json;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const MAX_PROTECTED_ENTRIES: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileIdentity {
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}
impl FileIdentity {
    pub fn record(&self) -> serde_json::Value {
        #[cfg(unix)]
        {
            json!({"device":self.device.to_string(),"inode":self.inode.to_string()})
        }
        #[cfg(not(unix))]
        {
            serde_json::Value::Null
        }
    }
    pub fn from_record(value: &serde_json::Value) -> Option<Self> {
        #[cfg(unix)]
        {
            Some(Self {
                device: value.get("device")?.as_str()?.parse().ok()?,
                inode: value.get("inode")?.as_str()?.parse().ok()?,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = value;
            None
        }
    }
    pub fn of(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                device: metadata.dev(),
                inode: metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            Self {}
        }
    }
}

pub struct Protection {
    /// Files and session-owned directories, never the shared system-temp root.
    pub paths: Vec<PathBuf>,
    /// Original open-file identities survive source renames and replacements.
    pub identities: Vec<FileIdentity>,
}
impl Protection {
    pub fn check(&self, target: &Path) -> Result<(), ErrorBody> {
        #[cfg(not(unix))]
        return Err(ErrorBody::new(
            REFUSED,
            "Export identity protection is not qualified on this platform.",
        )
        .reason("export_platform_unqualified"));
        #[cfg(unix)]
        {
            let target_metadata = optional_metadata(target)?;
            let identity = target_metadata.as_ref().map(FileIdentity::of);
            if identity
                .as_ref()
                .is_some_and(|id| self.identities.contains(id))
            {
                return Err(protected());
            }
            let mut scanned = 0;
            for path in &self.paths {
                if target == path {
                    return Err(protected());
                }
                let metadata = optional_metadata(path)?;
                if let Some(metadata) = metadata {
                    let real = fs::canonicalize(path).map_err(access)?;
                    if target == real || (metadata.is_dir() && target.starts_with(&real)) {
                        return Err(protected());
                    }
                    // Case/normalization aliases of owned directories must also
                    // be rejected when the prospective leaf does not exist yet.
                    if metadata.is_dir() {
                        let id = FileIdentity::of(&metadata);
                        for ancestor in target.ancestors() {
                            if optional_metadata(ancestor)?
                                .as_ref()
                                .is_some_and(|m| FileIdentity::of(m) == id)
                            {
                                return Err(protected());
                            }
                        }
                    }
                    if identity
                        .as_ref()
                        .is_some_and(|id| *id == FileIdentity::of(&metadata))
                    {
                        return Err(protected());
                    }
                    if metadata.is_dir()
                        && let Some(id) = &identity
                    {
                        check_tree(&real, id, &mut scanned)?;
                    }
                }
            }
            Ok(())
        }
    }
}

fn check_tree(root: &Path, target: &FileIdentity, scanned: &mut usize) -> Result<(), ErrorBody> {
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    while let Some((folder, depth)) = pending.pop() {
        if depth > 64 {
            return Err(protection_limit());
        }
        for item in fs::read_dir(&folder).map_err(access)? {
            *scanned += 1;
            if *scanned > MAX_PROTECTED_ENTRIES {
                return Err(protection_limit());
            }
            let path = item.map_err(access)?.path();
            let metadata = fs::symlink_metadata(&path).map_err(access)?;
            if metadata.is_dir() {
                pending.push((path, depth + 1));
            } else if let Some(metadata) = optional_metadata(&path)?
                && FileIdentity::of(&metadata) == *target
            {
                return Err(protected());
            }
        }
    }
    Ok(())
}
fn protection_limit() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "The protected storage cannot be fully checked within the export scan budget.",
    )
    .reason("export_protection_limit")
}
fn protected() -> ErrorBody {
    ErrorBody::new(REFUSED, "That destination belongs to an open document, private working copy or registered backup. Choose another name.").reason("protected_destination")
}
fn access(_error: std::io::Error) -> ErrorBody {
    ErrorBody::new(
        INVALID_ARGUMENT,
        "The export destination or its protected storage could not be accessed.",
    )
    .reason("export_access_failed")
}
fn optional_metadata(path: &Path) -> Result<Option<Metadata>, ErrorBody> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(access(error)),
    }
}

pub fn destination(source: &Path, requested: Option<&str>) -> Result<PathBuf, ErrorBody> {
    let target = match requested.map(str::trim).filter(|s| !s.is_empty()) {
        Some(text) => {
            if text == "~" || text.starts_with("~/") {
                let home = std::env::var_os("HOME").ok_or_else(|| {
                    ErrorBody::new(INVALID_ARGUMENT, "The home directory is unavailable.")
                })?;
                PathBuf::from(home).join(text.strip_prefix("~/").unwrap_or(""))
            } else {
                PathBuf::from(text)
            }
        }
        None => {
            let name = source
                .file_name()
                .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "The source has no file name."))?;
            let mut output = std::ffi::OsString::from("edited_");
            output.push(name);
            if source.extension().is_none() {
                output.push(".pdf");
            }
            source.with_file_name(output)
        }
    };
    let absolute = if target.is_absolute() {
        target
    } else {
        std::env::current_dir().map_err(access)?.join(target)
    };
    let name = absolute
        .file_name()
        .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "Give a file name for the export."))?;
    let parent =
        fs::canonicalize(absolute.parent().ok_or_else(|| {
            ErrorBody::new(INVALID_ARGUMENT, "The export has no parent directory.")
        })?)
        .map_err(access)?;
    if !fs::metadata(&parent).map_err(access)?.is_dir() {
        return Err(access(std::io::Error::other("parent is not directory")));
    }
    let resolved = parent.join(name);
    ensure_wire_path(&resolved)?;
    if fs::symlink_metadata(&resolved).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(
            ErrorBody::new(REFUSED, "Choose a destination that is not a symbolic link.")
                .reason("export_symlink"),
        );
    }
    Ok(resolved)
}

pub(crate) fn ensure_wire_path(path: &Path) -> Result<(), ErrorBody> {
    if path.to_str().is_none() {
        return Err(ErrorBody::new(
            INVALID_ARGUMENT,
            "The resolved destination cannot be represented in the worker's UTF-8 protocol.",
        )
        .reason("export_path_encoding"));
    }
    Ok(())
}

/// A stable identity and content/metadata epoch for the leaf at preflight.
struct DestinationState(Option<Metadata>);
impl DestinationState {
    fn read(path: &Path) -> Result<Self, ErrorBody> {
        let metadata = optional_metadata(path)?;
        if metadata.as_ref().is_some_and(|m| !m.is_file()) {
            return Err(ErrorBody::new(
                INVALID_ARGUMENT,
                "The export destination is not a regular file.",
            )
            .reason("export_destination_type"));
        }
        Ok(Self(metadata))
    }
    fn matches(&self, path: &Path) -> Result<bool, ErrorBody> {
        let current = Self::read(path)?;
        Ok(match (&self.0, &current.0) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                let same = FileIdentity::of(a) == FileIdentity::of(b)
                    && a.len() == b.len()
                    && a.modified().ok() == b.modified().ok();
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    same && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
                }
                #[cfg(not(unix))]
                {
                    same
                }
            }
            _ => false,
        })
    }
}

struct Staging {
    path: PathBuf,
    identity: FileIdentity,
}
impl Drop for Staging {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| FileIdentity::of(&m) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}
pub struct Published {
    pub note: Option<String>,
}

fn open_read(path: &Path) -> Result<File, ErrorBody> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    options.open(path).map_err(access)
}

/// Re-read a bounded regular file through a held descriptor and verify the name
/// still identifies that descriptor. A FIFO never blocks the native lane.
pub fn verify_file(path: &Path, length: usize, digest: &str) -> Result<(), ErrorBody> {
    use sha2::{Digest, Sha256};
    let mut file = open_read(path)?;
    let before = file.metadata().map_err(access)?;
    if !before.is_file() || before.len() != length as u64 {
        return Err(mismatch());
    }
    let mut hash = Sha256::new();
    let mut total = 0usize;
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer).map_err(access)?;
        if count == 0 {
            break;
        }
        total = total.saturating_add(count);
        if total > length {
            return Err(mismatch());
        }
        hash.update(&buffer[..count]);
    }
    let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    let after = file.metadata().map_err(access)?;
    let named = fs::metadata(path).map_err(access)?;
    if total != length
        || actual != digest
        || FileIdentity::of(&after) != FileIdentity::of(&named)
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
    {
        return Err(mismatch());
    }
    Ok(())
}
fn mismatch() -> ErrorBody {
    ErrorBody::new(
        INTEGRITY_FAILED,
        "The file does not match the last verified state; nothing proven safe can be exported.",
    )
    .reason("export_state_mismatch")
}
fn unconfirmed(path: &Path) -> ErrorBody {
    ErrorBody::new(INTEGRITY_FAILED, "Export publication could not be confirmed. Inspect the destination before exporting again.")
        .reason("export_outcome_unconfirmed").detail("path", json!(path)).detail("outcome", json!("unconfirmed"))
}
fn changed() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "The destination changed while the export was staged; it was left untouched.",
    )
    .reason("export_destination_changed")
}

pub fn publish(
    target: &Path,
    bytes: &[u8],
    digest: &str,
    protection: &Protection,
    control: Option<&ExecutionControl>,
) -> Result<Published, ErrorBody> {
    publish_impl(target, bytes, digest, protection, control, &mut |_, _| {
        Ok(())
    })
}

pub(crate) fn publish_impl(
    target: &Path,
    bytes: &[u8],
    digest: &str,
    protection: &Protection,
    control: Option<&ExecutionControl>,
    hook: &mut dyn FnMut(&str, &Path) -> Result<(), ErrorBody>,
) -> Result<Published, ErrorBody> {
    protection.check(target)?;
    if let Some(control) = control {
        control.check()?;
    }
    if crate::verify::digest(bytes) != digest {
        return Err(mismatch());
    }
    let parent = target
        .parent()
        .ok_or_else(|| ErrorBody::new(INVALID_ARGUMENT, "The export destination has no parent."))?;
    let parent_identity = FileIdentity::of(&fs::metadata(parent).map_err(access)?);
    let initial = DestinationState::read(target)?;
    let staging_path = parent.join(format!(
        ".dfv-export-{}.tmp",
        crate::transaction::random_hex(16)?
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staging_path).map_err(access)?;
    let staging = Staging {
        path: staging_path,
        identity: FileIdentity::of(&file.metadata().map_err(access)?),
    };
    for chunk in bytes.chunks(65536) {
        if let Some(control) = control {
            control.check()?;
        }
        file.write_all(chunk).map_err(access)?;
    }
    file.sync_all().map_err(access)?;
    hook("staged", &staging.path)?;
    verify_file(&staging.path, bytes.len(), digest)?;
    protection.check(target)?;
    if FileIdentity::of(&fs::metadata(parent).map_err(access)?) != parent_identity
        || !initial.matches(target)?
    {
        return Err(changed());
    }
    if let Some(control) = control {
        control.check()?;
    }
    // From replacement onward cancellation cannot turn publication into failure.
    let mut note = None;
    if fs::rename(&staging.path, target).is_err() {
        if protection.check(target).is_err() || verify_file(target, bytes.len(), digest).is_err() {
            return Err(unconfirmed(target));
        }
        note = Some("Replacement reported an error, but the destination was independently checked and contains the verified copy.".to_owned());
    }
    if hook("published", target).is_err() {
        return Err(unconfirmed(target));
    }
    // A replaced/tampered destination must never acquire an authenticated receipt.
    if protection.check(target).is_err() || verify_file(target, bytes.len(), digest).is_err() {
        return Err(unconfirmed(target));
    }
    if File::open(parent)
        .and_then(|directory| directory.sync_all())
        .is_err()
    {
        let warning =
            "The verified copy was written, but directory durability could not be confirmed.";
        note = Some(note.map_or_else(
            || warning.to_owned(),
            |previous| format!("{previous} {warning}"),
        ));
    }
    Ok(Published { note })
}
