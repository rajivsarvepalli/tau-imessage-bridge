//! Getting attachments into a form the agent can actually open.
//!
//! chat.db stores the path Messages downloaded. Photos arrive as HEIC, which most tools (and
//! Tau's read tool) will not open, so those are converted to JPEG once and cached.

use std::path::Path;

use sha1::{Digest, Sha1};

use crate::exec;

/// Formats `sips` can convert and the reader cannot open directly.
pub const CONVERTIBLE: [&str; 4] = [".heic", ".heif", ".tiff", ".tif"];

/// Formats the agent's read tool handles as-is.
pub const READABLE: [&str; 11] = [
    ".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp", ".txt", ".md", ".json", ".csv", ".pdf",
];

/// Return `[(usable_path, note)]`, preserving the original kind in the note.
///
/// The note travels with the path because the agent sees `- photo (converted from .heic)` and
/// knows the file it is reading is not what was sent.
pub fn prepare(paths: &[String], dest_dir: &str, max_bytes: i64) -> Vec<(String, Option<String>)> {
    if paths.is_empty() {
        return Vec::new();
    }
    let _ = std::fs::create_dir_all(dest_dir);
    let mut out = Vec::new();
    for path in paths {
        let note = describe(path);
        let Ok(meta) = std::fs::metadata(path) else {
            out.push((path.clone(), Some("missing".to_string())));
            continue;
        };
        if !meta.is_file() {
            out.push((path.clone(), Some(note)));
            continue;
        }
        let size = meta.len() as i64;
        if max_bytes > 0 && size > max_bytes {
            out.push((
                path.clone(),
                Some(format!(
                    "{note}, {:.1} MB, too big to open here",
                    size as f64 / 1e6
                )),
            ));
            continue;
        }
        let lowered = path.to_lowercase();
        if !CONVERTIBLE.iter().any(|suffix| lowered.ends_with(suffix)) {
            out.push((path.clone(), Some(note)));
            continue;
        }
        match convert(path, dest_dir) {
            Some(converted) => {
                let from = extension(path);
                out.push((converted, Some(format!("{note} (converted from {from})"))));
            }
            None => out.push((path.clone(), Some(format!("{note}, conversion failed")))),
        }
    }
    out
}

fn convert(path: &str, dest_dir: &str) -> Option<String> {
    let mut hasher = Sha1::new();
    hasher.update(path.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let stem: String = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().chars().take(40).collect())
        .unwrap_or_else(|| "media".to_string());
    let target = Path::new(dest_dir).join(format!("{}-{}.jpg", &hex[..16], stem));
    if target.is_file() && target.metadata().map(|m| m.len() > 0).unwrap_or(false) {
        return Some(target.to_string_lossy().into_owned());
    }
    let argv = vec![
        "/usr/bin/sips".to_string(),
        "-s".into(),
        "format".into(),
        "-s".into(),
        "formatOptions".into(),
        "80".into(),
        path.to_string(),
        "--out".into(),
        target.to_string_lossy().into_owned(),
    ];
    match exec::run(&argv, 60.0, None) {
        Ok(result) if result.ok() && target.is_file() => {
            Some(target.to_string_lossy().into_owned())
        }
        _ => None,
    }
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default()
}

fn describe(path: &str) -> String {
    let bare = extension(path).trim_start_matches('.').to_string();
    format!("{} file", if bare.is_empty() { "file" } else { &bare })
}

/// What kind of thing this is, for the note the agent sees.
pub fn kind(path: &str) -> &'static str {
    let lowered = path.to_lowercase();
    if [".jpg", ".jpeg", ".png", ".gif", ".webp", ".bmp"]
        .iter()
        .any(|suffix| lowered.ends_with(suffix))
    {
        return "image";
    }
    if lowered.ends_with(".pdf") {
        return "pdf";
    }
    if [".txt", ".md", ".json", ".csv"]
        .iter()
        .any(|suffix| lowered.ends_with(suffix))
    {
        return "textish";
    }
    if [".m4a", ".caf", ".mp3"]
        .iter()
        .any(|suffix| lowered.ends_with(suffix))
    {
        return "audio";
    }
    "file"
}
