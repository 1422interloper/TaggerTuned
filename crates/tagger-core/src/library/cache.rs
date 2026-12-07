//! Keeping a library's index between runs, so startup doesn't reread every file.
//!
//! The cache is JSON lines: a header, then one line per track. It is only ever an
//! accelerator. Anything unexpected (another format or core version, another root, a
//! damaged line) makes [`Library::load`] fail, and the caller scans from scratch.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::read::threads_for;
use super::{Library, Stamp, Track};
use crate::encoding::{EncodedPath, decode_tags, encode_tags};
use crate::picture::PictureInfo;
use crate::store::{AudioFormat, Container, FileTags};

/// Bumped whenever the shape of a line changes.
/// 2: tracks list their pictures.
/// 3: pictures list their dimensions.
const FORMAT: u32 = 3;
const KIND: &str = "taggertuned-library";

/// Why a cache couldn't be used. In every case, scan instead.
#[derive(Debug)]
#[non_exhaustive]
pub enum CacheError {
    /// The cache couldn't be read (`NotFound` on first run).
    Io(io::Error),
    /// The cache is valid but doesn't apply: another root, or written by another version,
    /// which may read tags differently.
    Stale(String),
    /// The cache is damaged.
    Corrupt {
        /// The line, counted from 1.
        line: usize,
        /// What's wrong.
        message: String,
    },
}

impl fmt::Display for CacheError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "can't read the library cache: {e}"),
            Self::Stale(why) => write!(f, "the library cache is out of date: {why}"),
            Self::Corrupt { line, message } => {
                write!(f, "the library cache is damaged at line {line}: {message}")
            }
        }
    }
}

impl std::error::Error for CacheError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    kind: String,
    format: u32,
    core: String,
    root: EncodedPath,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path_hex: Option<String>,
    size: u64,
    /// Seconds and nanoseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified: Option<(u64, u32)>,
    format: AudioFormat,
    containers: Vec<Container>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Container>,
    tags: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unmapped: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pictures: Vec<PictureInfo>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    partial: bool,
}

impl Entry {
    fn new(track: &Track) -> Self {
        let EncodedPath { path, path_hex } = EncodedPath::new(&track.path);
        let modified = track
            .stamp
            .modified
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| (d.as_secs(), d.subsec_nanos()));
        let tags = &track.tags;
        Self {
            path,
            path_hex,
            size: track.stamp.size,
            modified,
            format: tags.format,
            containers: tags.containers.clone(),
            source: tags.source,
            tags: encode_tags(&tags.tags),
            unmapped: tags.unmapped.clone(),
            pictures: tags.pictures.clone(),
            partial: tags.partial,
        }
    }

    fn decode(self) -> Result<Track, String> {
        let path = EncodedPath {
            path: self.path,
            path_hex: self.path_hex,
        }
        .decode()?;
        let modified = self
            .modified
            .map(|(secs, nanos)| UNIX_EPOCH + Duration::new(secs, nanos));
        Ok(Track {
            path,
            stamp: Stamp {
                modified,
                size: self.size,
            },
            tags: FileTags {
                format: self.format,
                containers: self.containers,
                source: self.source,
                tags: decode_tags(self.tags)?,
                unmapped: self.unmapped,
                pictures: self.pictures,
                partial: self.partial,
            },
        })
    }
}

fn decode_lines(lines: &[(usize, &str)], root: &Path) -> Result<Vec<Track>, CacheError> {
    let corrupt = |line: usize, message: String| CacheError::Corrupt {
        line: line + 1,
        message,
    };
    lines
        .iter()
        .map(|&(i, line)| {
            let entry: Entry = serde_json::from_str(line).map_err(|e| corrupt(i, e.to_string()))?;
            let track = entry.decode().map_err(|m| corrupt(i, m))?;
            // Never let the cache add a file outside the root to what may be edited.
            if !track.path.starts_with(root) || track.path == root {
                return Err(corrupt(
                    i,
                    format!("{} is outside the library", track.path.display()),
                ));
            }
            Ok(track)
        })
        .collect()
}

/// A file name for a root's cache, the same on every run: `library-<hash>.jsonl`, the
/// hash being 64-bit FNV-1a of the root path. Put it in the app's cache directory.
#[must_use]
pub fn cache_file_name(root: &Path) -> String {
    let hash = root
        .as_os_str()
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("library-{hash:016x}.jsonl")
}

impl Library {
    /// Save the tracks to `cache`, replacing it atomically. Its folder is created
    /// private to the user if missing, and the file is readable only by them: it lists
    /// paths and tags.
    ///
    /// Only tracks are saved. Unreadable files, folder errors and cover images are
    /// found again by the next [`Library::rescan`].
    ///
    /// # Errors
    /// Any I/O error. The previous cache, if any, is left in place.
    pub fn save(&self, cache: &Path) -> io::Result<()> {
        let dir = match cache.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        let mut temp_name = cache.file_name().unwrap_or_default().to_owned();
        temp_name.push(format!(".{}.tmp", std::process::id()));
        let temp = dir.join(temp_name);
        let result = self
            .write_cache(&temp)
            .and_then(|()| fs::rename(&temp, cache));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn write_cache(&self, path: &Path) -> io::Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        let mut out = BufWriter::new(file);
        let header = Header {
            kind: KIND.into(),
            format: FORMAT,
            core: crate::VERSION.into(),
            root: EncodedPath::new(&self.root),
        };
        serde_json::to_writer(&mut out, &header)?;
        out.write_all(b"\n")?;
        for track in self.tracks.values() {
            serde_json::to_writer(&mut out, &Entry::new(track))?;
            out.write_all(b"\n")?;
        }
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .sync_all()
    }

    /// Load a library for `root` saved by [`Library::save`]. It's as of when it was saved:
    /// show it straight away, then [`Library::rescan`] to catch up, which rereads only
    /// files that changed since.
    ///
    /// # Errors
    /// [`CacheError`]; whatever the reason, fall back to [`Library::scan`].
    pub fn load(cache: &Path, root: impl Into<PathBuf>) -> Result<Self, CacheError> {
        let root = root.into();
        let text = fs::read_to_string(cache).map_err(CacheError::Io)?;
        let mut lines = text.lines().enumerate();
        let corrupt = |line: usize, message: String| CacheError::Corrupt {
            line: line + 1,
            message,
        };

        let (_, first) = lines.next().ok_or_else(|| corrupt(0, "empty".into()))?;
        let header: Header = serde_json::from_str(first).map_err(|e| corrupt(0, e.to_string()))?;
        if header.kind != KIND || header.format != FORMAT {
            return Err(CacheError::Stale(format!(
                "unknown cache format {} {}",
                header.kind, header.format
            )));
        }
        if header.core != crate::VERSION {
            return Err(CacheError::Stale(format!(
                "written by version {}",
                header.core
            )));
        }
        if header.root.decode().map_err(|m| corrupt(0, m))? != root {
            return Err(CacheError::Stale("saved for another folder".into()));
        }

        // Lines are independent, so decode them in parallel: this is startup time.
        let lines: Vec<(usize, &str)> = lines.collect();
        let chunk = lines.len().div_ceil(threads_for(lines.len())).max(1);
        let root_ref = &root;
        let decoded: Vec<Result<Vec<Track>, CacheError>> = thread::scope(|scope| {
            let workers: Vec<_> = lines
                .chunks(chunk)
                .map(|part| scope.spawn(move || decode_lines(part, root_ref)))
                .collect();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        });
        let mut tracks = BTreeMap::new();
        for part in decoded {
            for track in part? {
                tracks.insert(track.path.clone(), track);
            }
        }
        Ok(Self {
            root,
            tracks,
            ..Self::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_names_are_stable() {
        // FNV-1a test vector: the empty input hashes to the offset basis.
        assert_eq!(
            cache_file_name(Path::new("")),
            "library-cbf29ce484222325.jsonl"
        );
        assert_ne!(
            cache_file_name(Path::new("/music")),
            cache_file_name(Path::new("/music2"))
        );
    }

    #[test]
    fn times_survive_the_round_trip() {
        let modified = Some(UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789));
        let track = Track {
            path: "/m/a.flac".into(),
            stamp: Stamp { modified, size: 42 },
            tags: FileTags {
                format: AudioFormat::Flac,
                containers: vec![Container::Id3v2 { version: 3 }, Container::VorbisComments],
                source: Some(Container::VorbisComments),
                tags: crate::TagSet::new(),
                unmapped: vec![("X".into(), "y".into())],
                pictures: vec![PictureInfo {
                    kind: crate::PictureKind::FrontCover,
                    mime: "image/jpeg".into(),
                    description: String::new(),
                    size: 140_000,
                    dimensions: Some((1200, 1200)),
                }],
                partial: true,
            },
        };
        let line = serde_json::to_string(&Entry::new(&track)).unwrap();
        let back: Entry = serde_json::from_str(&line).unwrap();
        assert_eq!(back.decode().unwrap(), track);
    }
}
