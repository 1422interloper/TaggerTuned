//! Finding candidate audio files under a library root.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Extensions of files worth reading. The format is then detected from each file's
/// content, so a FLAC file named `.mp3` is still read as FLAC. WMA is listed so it shows
/// up as unsupported rather than silently missing.
const AUDIO_EXTENSIONS: &[&str] = &[
    "flac", "wav", "mp3", "mp2", "m4a", "m4b", "mp4", "aac", "ogg", "oga", "opus", "spx", "aif",
    "aiff", "aifc", "ape", "wv", "mpc", "wma",
];

/// Folder images players use as album art, in the order most of them prefer.
const COVER_STEMS: &[&str] = &["cover", "folder", "front"];
const COVER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];

/// When a file last changed, as far as rescans care: if neither differs, its tags are
/// assumed unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stamp {
    /// Modification time, if the filesystem reports one.
    pub modified: Option<SystemTime>,
    /// Size in bytes.
    pub size: u64,
}

impl Stamp {
    pub(crate) fn of(meta: &fs::Metadata) -> Self {
        Self {
            modified: meta.modified().ok(),
            size: meta.len(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct Walk {
    pub(super) audio: Vec<(PathBuf, Stamp)>,
    pub(super) covers: BTreeMap<PathBuf, Vec<PathBuf>>,
    pub(super) errors: Vec<(PathBuf, io::Error)>,
}

/// Walk `root` depth-first, in name order.
///
/// Symbolic links are skipped, never followed, so the walk can't leave the root or loop.
/// Names starting with a dot are skipped too: hidden folders, macOS `._` resource forks,
/// and our own temporary files. A folder that can't be read is recorded and skipped.
pub(super) fn walk(root: &Path) -> io::Result<Walk> {
    if !fs::metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "the library root isn't a folder",
        ));
    }
    let mut walk = Walk::default();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let mut entries = match read_dir_sorted(&dir) {
            Ok(entries) => entries,
            Err(error) => {
                walk.errors.push((dir, error));
                continue;
            }
        };
        let mut covers = Vec::new();
        // Reversed so subfolders pop off the stack in name order.
        let mut subdirs = Vec::new();
        for (path, meta) in entries.drain(..) {
            let file_type = meta.file_type();
            if file_type.is_dir() {
                subdirs.push(path);
            } else if file_type.is_file() {
                if has_extension(&path, AUDIO_EXTENSIONS) {
                    walk.audio.push((path, Stamp::of(&meta)));
                } else if is_cover(&path) {
                    covers.push(path);
                }
            }
        }
        if !covers.is_empty() {
            covers.sort_by_key(|p| cover_rank(p));
            walk.covers.insert(dir, covers);
        }
        pending.extend(subdirs.into_iter().rev());
    }
    Ok(walk)
}

/// The folder images in `dir` that players use as album art, the one they show first
/// first: cover, then folder, then front. Only regular files count, not symbolic links.
pub(crate) fn cover_images(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut covers: Vec<PathBuf> = read_dir_sorted(dir)?
        .into_iter()
        .filter(|(path, meta)| meta.file_type().is_file() && is_cover(path))
        .map(|(path, _)| path)
        .collect();
    covers.sort_by_key(|p| cover_rank(p));
    Ok(covers)
}

fn read_dir_sorted(dir: &Path) -> io::Result<Vec<(PathBuf, fs::Metadata)>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().starts_with(b".") {
            continue;
        }
        // `DirEntry::metadata` doesn't follow symlinks, so a link reports as a link.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            // Deleted since the listing: not an error worth reporting.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        entries.push((entry.path(), meta));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

/// Whether a file's extension marks it as audio worth reading.
pub(crate) fn is_audio(path: &Path) -> bool {
    has_extension(path, AUDIO_EXTENSIONS)
}

fn has_extension(path: &Path, list: &[&str]) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| list.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

fn cover_rank(path: &Path) -> usize {
    let stem = path.file_stem().and_then(OsStr::to_str).unwrap_or_default();
    COVER_STEMS
        .iter()
        .position(|s| stem.eq_ignore_ascii_case(s))
        .unwrap_or(COVER_STEMS.len())
}

fn is_cover(path: &Path) -> bool {
    has_extension(path, COVER_EXTENSIONS) && cover_rank(path) < COVER_STEMS.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_and_covers() {
        assert!(has_extension(Path::new("a/b.FLAC"), AUDIO_EXTENSIONS));
        assert!(!has_extension(Path::new("a/b.cue"), AUDIO_EXTENSIONS));
        assert!(!has_extension(Path::new("a/flac"), AUDIO_EXTENSIONS));
        assert!(is_cover(Path::new("Folder.JPG")));
        assert!(!is_cover(Path::new("back.jpg")));
        let mut covers = [PathBuf::from("front.png"), PathBuf::from("cover.jpg")];
        covers.sort_by_key(|p| cover_rank(p));
        assert_eq!(covers[0], Path::new("cover.jpg"));
    }
}
