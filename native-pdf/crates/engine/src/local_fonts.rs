//! Local font files as sources for subset extension and fallback face classes. Only metadata is
//! kept (cached for the process); a program is read again when it is chosen. Embedding permission
//! is judged by the font's own OS/2 fsType, as in `pdfcraft_fonts::embedding::validate`.
use skrifa::{FontRef, MetadataProvider, raw::TableProvider, string::StringId};
use std::path::{Path, PathBuf};

const MAX_FILE: u64 = 16 << 20;
const MAX_FILES: usize = 4096;
/// Inside an application the larger files are the East Asian faces, which no Latin text takes and every scan would read.
const MAX_APP_FILE: u64 = 4 << 20;

#[derive(Clone, Debug)]
pub struct Entry {
    pub path: PathBuf,
    pub family: String,
    pub postscript: String,
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
    /// From the panose serif style; `None` when the font does not say.
    pub serif: Option<bool>,
    /// fsType forbids editable embedding (restricted, preview-and-print or bitmap-only).
    pub restricted: bool,
}

/// `DFV_FONT_DIRS` (a PATH-style list, e.g. a TeX Live font folder) first, then the platform's
/// font folders. Unit tests see none, so they never depend on the machine's fonts.
pub fn dirs() -> Vec<PathBuf> {
    if cfg!(test) {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> = std::env::var_os("DFV_FONT_DIRS")
        .map(|v| std::env::split_paths(&v).collect())
        .unwrap_or_default();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    if cfg!(target_os = "macos") {
        out.push("/System/Library/Fonts/Supplemental".into());
        // The faces Office brings along stay inside its apps; the first one installed holds the set.
        out.extend(["Word", "Excel", "PowerPoint"].into_iter()
            .map(|app| PathBuf::from(format!("/Applications/Microsoft {app}.app/Contents/Resources/DFonts")))
            .find(|dir| dir.is_dir()));
        out.push("/Library/Fonts".into());
        out.extend(home.map(|h| h.join("Library/Fonts")));
    } else if cfg!(windows) {
        out.push(
            PathBuf::from(std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into())).join("Fonts"),
        );
    } else {
        out.push("/usr/share/fonts".into());
        out.extend(home.map(|h| h.join(".fonts")));
    }
    out
}

/// The known TeX Live font trees, consulted on demand for the original face.
pub fn tex_font_dirs(relative: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    dirs.extend(std::env::var_os("TEXMFDIST").map(|p| PathBuf::from(p).join(relative)));
    dirs.push(PathBuf::from("/Library/TeX/Root/texmf-dist").join(relative));
    let mut roots = vec![PathBuf::from("/usr/local/texlive")];
    roots.extend(std::env::var_os("HOME").map(|h| PathBuf::from(h).join("texlive-dfv")));
    for root in roots {
        if let Ok(versions) = std::fs::read_dir(root) {
            let mut paths: Vec<_> = versions.flatten().map(|e| e.path()).collect();
            paths.sort_by(|a, b| b.cmp(a));
            dirs.extend(
                paths
                    .into_iter()
                    .take(16)
                    .map(|p| p.join("texmf-dist").join(relative)),
            );
        }
    }
    dirs
}

/// Look up a CFF OpenType original by its exact PostScript name without indexing TeX Live.
pub fn tex_otf(name: &str) -> Option<Vec<u8>> {
    if std::env::var_os("DFV_FONT_DIRS").is_some()
        || name.is_empty()
        || name.len() > 80
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let file = format!("{}.otf", name.to_ascii_lowercase());
    for root in tex_font_dirs("fonts/opentype/public") {
        let Ok(families) = std::fs::read_dir(root) else {
            continue;
        };
        for family in families.flatten().take(256) {
            let path = family.path().join(&file);
            let Ok(meta) = path.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_FILE {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            if entry(&path, &bytes).is_some_and(|e| e.postscript == name) {
                return Some(bytes);
            }
        }
    }
    None
}

/// The process-wide catalogue of `dirs()`.
pub fn system() -> &'static [Entry] {
    static CATALOGUE: std::sync::OnceLock<Vec<Entry>> = std::sync::OnceLock::new();
    CATALOGUE.get_or_init(|| scan(&dirs()))
}

pub fn scan(dirs: &[PathBuf]) -> Vec<Entry> {
    let mut out = Vec::new();
    let mut seen = 0usize;
    for dir in dirs {
        walk(dir, 0, &mut seen, &mut out);
    }
    // Faces inside an application come last: whoever takes the first of several keeps the system's.
    out.sort_by(|a, b| (a.path.starts_with("/Applications"), &a.path).cmp(&(b.path.starts_with("/Applications"), &b.path)));
    out
}

fn walk(dir: &Path, depth: usize, seen: &mut usize, out: &mut Vec<Entry>) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    for item in read.flatten() {
        let path = item.path();
        let Ok(meta) = item.metadata() else { continue };
        if meta.is_dir() {
            if depth < 3 {
                walk(&path, depth + 1, seen, out);
            }
            continue;
        }
        let font = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
        let limit = if path.starts_with("/Applications") { MAX_APP_FILE } else { MAX_FILE };
        if !font || meta.len() > limit || *seen >= MAX_FILES {
            continue;
        }
        *seen += 1;
        if let Some(entry) = std::fs::read(&path).ok().and_then(|b| entry(&path, &b)) {
            out.push(entry);
        }
    }
}

fn entry(path: &Path, bytes: &[u8]) -> Option<Entry> {
    let font = FontRef::new(bytes).ok()?;
    let name = |id| {
        font.localized_strings(id)
            .find(|s| s.language() == Some("en"))
            .or_else(|| font.localized_strings(id).next())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty() && s.len() <= 128)
    };
    let family = name(StringId::FAMILY_NAME)?;
    let postscript = name(StringId::POSTSCRIPT_NAME).unwrap_or_else(|| family.replace(' ', ""));
    let os2 = font.os2().ok();
    let selection = os2.as_ref().map_or(0, |t| t.fs_selection().bits());
    let mac = font.head().ok().map_or(0, |h| h.mac_style().bits());
    let panose = os2
        .as_ref()
        .map(|t| t.panose_10().to_vec())
        .unwrap_or_default();
    Some(Entry {
        path: path.to_owned(),
        family,
        postscript,
        bold: mac & 1 != 0 || selection & 0x20 != 0,
        italic: mac & 2 != 0 || selection & 0x01 != 0 || selection & 0x200 != 0,
        mono: font.post().is_ok_and(|p| p.is_fixed_pitch() != 0),
        serif: match panose.as_slice() {
            [2, 2..=10, ..] => Some(true),
            [2, 11..=15, ..] => Some(false),
            _ => None,
        },
        restricted: !editable(&font),
    })
}

/// Whether the font may be embedded in a document that goes on being edited: by its fsType, or by the GUST Font License it
/// names (Latin Modern, TeX Gyre), which allows any use while the files' fsType also sets the preview-only bit.
pub(crate) fn editable(font: &FontRef) -> bool {
    let free = || {
        [StringId::COPYRIGHT_NOTICE, StringId::LICENSE_DESCRIPTION]
            .into_iter()
            .flat_map(|id| font.localized_strings(id))
            .any(|s| s.to_string().to_ascii_uppercase().contains("GUST FONT LICENSE"))
    };
    !font.os2().is_ok_and(|t| t.fs_type() & (0x0002 | 0x0004 | 0x0200) != 0) || free()
}

/// Bytes of `entry`, only when they still parse as the font the catalogue described.
pub fn read(entry: &Entry) -> Option<Vec<u8>> {
    let bytes = std::fs::read(&entry.path).ok()?;
    (bytes.len() as u64 <= MAX_FILE && FontRef::new(&bytes).is_ok()).then_some(bytes)
}

/// Mean advance of `chars` in em, `None` when the program lacks one of them.
pub fn mean_advance(bytes: &[u8], chars: &[char]) -> Option<f64> {
    use skrifa::instance::{LocationRef, Size};
    let font = FontRef::new(bytes).ok()?;
    let upm = f64::from(font.head().ok()?.units_per_em());
    let metrics = font.glyph_metrics(Size::unscaled(), LocationRef::default());
    let charmap = font.charmap();
    let mut total = 0.;
    for c in chars {
        let gid = charmap.map(*c)?;
        total += f64::from(metrics.advance_width(gid)?) / upm;
    }
    (!chars.is_empty()).then(|| total / chars.len() as f64)
}
