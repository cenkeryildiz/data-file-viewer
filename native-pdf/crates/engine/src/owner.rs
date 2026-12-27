//! Conservative ownership checks. Unknown ownership never authorizes deletion.
use std::process::Command;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Life {
    Alive,
    Dead,
    Unknown,
}
pub fn life(pid: u32) -> Life {
    if pid == 0 {
        return Life::Unknown;
    }
    if pid == std::process::id() {
        return Life::Alive;
    }
    #[cfg(unix)]
    {
        match Command::new("/bin/ps")
            .args(["-p", &pid.to_string(), "-o", "pid="])
            .output()
        {
            Ok(out)
                if out.status.success()
                    && String::from_utf8_lossy(&out.stdout)
                        .trim()
                        .parse::<u32>()
                        .ok()
                        == Some(pid) =>
            {
                Life::Alive
            }
            Ok(out)
                if out.status.code() == Some(1)
                    && out.stdout.is_empty()
                    && out.stderr.is_empty() =>
            {
                Life::Dead
            }
            _ => Life::Unknown,
        }
    }
    #[cfg(not(unix))]
    {
        Life::Unknown
    }
}
pub fn recovery_owner(name: &str) -> Option<u32> {
    let tail = name.strip_prefix(".pdfstudio_")?;
    let (pid, tail) = tail.split_once("_recovery_")?;
    if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    pid.parse().ok()
}

const MARKER: &str = "owner.json";
fn work_owner(name: &str) -> Option<(u32, &str)> {
    let tail = name.strip_prefix(".dfv-pdf-")?;
    let (pid, nonce) = tail.split_once('-')?;
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((pid.parse().ok()?, nonce))
}
pub fn write_marker(
    directory: &std::path::Path,
    baseline: &[u8],
    clean: bool,
) -> Result<(), std::io::Error> {
    use std::io::Write;
    let name = directory
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| std::io::Error::other("Private directory has no name"))?;
    let (pid, nonce) =
        work_owner(name).ok_or_else(|| std::io::Error::other("Invalid private directory name"))?;
    let bytes = serde_json::to_vec(
        &serde_json::json!({"format":"dfv-native-private","version":1,"pid":pid,"nonce":nonce,"baseline_length":baseline.len(),"baseline_digest":crate::verify::digest(baseline),"baseline_clean":clean}),
    )
    .map_err(std::io::Error::other)?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(directory.join(MARKER))?;
    file.write_all(&bytes)?;
    file.sync_all()
}
/// Only this native engine's marked private directories from proven-dead owners.
/// Unexpected files, symbolic links, unknown owners and current processes survive.
pub fn sweep_work(root: &std::path::Path) -> usize {
    use std::{fs, io::Read};
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.take(256).flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some((pid, nonce)) = work_owner(&name) else {
            continue;
        };
        if life(pid) != Life::Dead {
            continue;
        }
        let path = entry.path();
        if !entry
            .file_type()
            .is_ok_and(|t| t.is_dir() && !t.is_symlink())
        {
            continue;
        }
        if !fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .is_some_and(|age| age.as_secs() >= 24 * 3600)
        {
            continue;
        }
        let marker = path.join(MARKER);
        if !fs::symlink_metadata(&marker)
            .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink() && m.len() <= 1024)
        {
            continue;
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let Ok(mut file) = options.open(&marker) else {
            continue;
        };
        let mut bytes = Vec::new();
        if (&mut file).take(1025).read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Ok(body) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        if body["format"] != "dfv-native-private"
            || body["version"] != 1
            || body["pid"].as_u64() != Some(u64::from(pid))
            || body["nonce"] != nonce
        {
            continue;
        }
        let Ok(children) = fs::read_dir(&path).map(|e| e.take(4).collect::<Result<Vec<_>, _>>())
        else {
            continue;
        };
        let Ok(children) = children else {
            continue;
        };
        if children.len() > 3
            || children.iter().any(|e| {
                !matches!(
                    e.file_name().to_str(),
                    Some("owner.json" | "working.pdf" | "working.pdf.staged")
                ) || !e.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink())
            })
        {
            continue;
        }
        // An owner being dead never proves that edited bytes can be discarded.
        // Remove only an expired, byte-identical initially clean baseline.
        if body["baseline_clean"] != true {
            continue;
        }
        let Some(length) = body["baseline_length"]
            .as_u64()
            .filter(|n| *n <= crate::capabilities::MAX_SOURCE_BYTES)
        else {
            continue;
        };
        let working = path.join("working.pdf");
        let Ok(file) = options.open(&working) else {
            continue;
        };
        if !file
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == length)
        {
            continue;
        }
        let mut baseline = Vec::new();
        if (&file).take(length + 1).read_to_end(&mut baseline).is_err()
            || baseline.len() as u64 != length
            || crate::verify::digest(&baseline) != body["baseline_digest"]
        {
            continue;
        }
        // Validate the complete directory before removing a single owned file.
        let mut ok = true;
        for child in children {
            if fs::remove_file(child.path()).is_err() {
                ok = false;
                break;
            }
        }
        if ok && fs::remove_dir(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}
