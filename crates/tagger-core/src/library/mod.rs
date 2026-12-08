//! Library scanning: every audio file under a folder, its tags, and its albums.
//!
//! [`Library::scan`] walks a folder and reads every audio file's tags in parallel.
//! [`Library::rescan`] does it again, rereading only files whose size or modification time
//! changed, and [`Library::refresh`] rereads chosen files, such as those a changeset just
//! wrote. [`Library::albums`] groups the tracks into albums. [`Library::save`] and
//! [`Library::load`] keep the index between runs.
//!
//! The index lives in memory. It's what the GUI searches, what the CLI and checks report
//! on, and what the assistant's tools query.

mod cache;
mod read;
mod walk;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

pub use cache::{CacheError, cache_file_name};
pub use read::ScanProgress;
pub use walk::Stamp;
pub(crate) use walk::{cover_images, is_audio};

use crate::field::Field;
use crate::mbid::Mbid;
use crate::store::{FileTags, TagError, TagStore};

/// One audio file and its tags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// Where it is.
    pub path: PathBuf,
    /// Size and modification time when it was read.
    pub stamp: Stamp,
    /// What was read.
    pub tags: FileTags,
}

/// The audio files under a folder.
#[derive(Debug, Default)]
pub struct Library {
    root: PathBuf,
    tracks: BTreeMap<PathBuf, Track>,
    failures: BTreeMap<PathBuf, (Stamp, TagError)>,
    covers: BTreeMap<PathBuf, Vec<PathBuf>>,
    walk_errors: Vec<(PathBuf, io::Error)>,
}

/// Why a scan produced no library.
#[derive(Debug)]
#[non_exhaustive]
pub enum ScanError {
    /// The root folder couldn't be read.
    Root {
        /// The root.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The progress callback asked to stop. A rescan leaves the library as it was.
    Cancelled,
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root { path, source } => {
                write!(
                    f,
                    "can't read the library folder {}: {source}",
                    path.display()
                )
            }
            Self::Cancelled => f.write_str("the scan was cancelled"),
        }
    }
}

impl std::error::Error for ScanError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Root { source, .. } => Some(source),
            Self::Cancelled => None,
        }
    }
}

/// What a [`Library::rescan`] changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RescanSummary {
    /// Files not in the library before.
    pub added: usize,
    /// Files whose size or modification time changed, so were read again.
    pub changed: usize,
    /// Files that are gone.
    pub removed: usize,
    /// Files kept as they were, without being read.
    pub unchanged: usize,
}

/// What identifies an album.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AlbumKey {
    /// The MusicBrainz release ID (`musicbrainz_albumid`): exact, whatever the other tags
    /// say.
    MusicBrainz(Mbid),
    /// Tracks without a release ID are grouped by their tags, compared exactly as written:
    /// "Abbey Road" and "Abbey road" are different albums, which is worth a check flagging.
    Tags {
        /// The album artist, or the first track artist when there's none.
        artist: String,
        /// The album title; empty when untagged.
        album: String,
        /// The release date as written; empty when untagged.
        release_date: String,
    },
}

/// Tracks grouped by [`AlbumKey`].
#[derive(Debug, Clone)]
pub struct Album<'a> {
    /// What the tracks have in common.
    pub key: AlbumKey,
    /// The tracks, in path order.
    pub tracks: Vec<&'a Track>,
    /// The folders they're in. Players such as Navidrome group by tags alone, so one album
    /// split across folders, or two albums sharing one, is worth a look but isn't wrong.
    pub folders: BTreeSet<&'a Path>,
}

impl AlbumKey {
    /// The key a track's tags give it.
    #[must_use]
    pub fn of(tags: &crate::TagSet) -> Self {
        if let Some(id) = tags.mbids(Field::MusicBrainzAlbumId).into_iter().next() {
            return Self::MusicBrainz(id);
        }
        let first = |field| {
            tags.first(field)
                .map(str::trim)
                .unwrap_or_default()
                .to_owned()
        };
        let mut artist = first(Field::AlbumArtist);
        if artist.is_empty() {
            artist = first(Field::Artist);
        }
        Self::Tags {
            artist,
            album: first(Field::Album),
            release_date: first(Field::ReleaseDate),
        }
    }
}

impl Library {
    /// Find and read every audio file under `root`. See [`Library::scan_with_progress`].
    ///
    /// # Errors
    /// [`ScanError::Root`] if `root` isn't a readable folder.
    pub fn scan(
        root: impl Into<PathBuf>,
        store: &(impl TagStore + Sync),
    ) -> Result<Self, ScanError> {
        Self::scan_with_progress(root, store, |_| ControlFlow::Continue(()))
    }

    /// Find and read every audio file under `root`, calling `progress` after each read.
    /// Returning [`ControlFlow::Break`] cancels the reads still to come; after the last
    /// read there are none, and the scan completes.
    ///
    /// Candidates are picked by extension and their format detected from content. Symbolic
    /// links and names starting with a dot are skipped. Files that can't be read are kept
    /// in [`Library::failures`], and folders that can't be listed in
    /// [`Library::walk_errors`]; neither stops the scan.
    ///
    /// # Errors
    /// [`ScanError::Root`] if `root` isn't a readable folder, [`ScanError::Cancelled`] if
    /// `progress` stopped it.
    pub fn scan_with_progress(
        root: impl Into<PathBuf>,
        store: &(impl TagStore + Sync),
        progress: impl FnMut(ScanProgress<'_>) -> ControlFlow<()>,
    ) -> Result<Self, ScanError> {
        let mut library = Self {
            root: root.into(),
            ..Self::default()
        };
        library.rescan_with_progress(store, progress)?;
        Ok(library)
    }

    /// Scan again. See [`Library::rescan_with_progress`].
    ///
    /// # Errors
    /// As for [`Library::rescan_with_progress`].
    pub fn rescan(&mut self, store: &(impl TagStore + Sync)) -> Result<RescanSummary, ScanError> {
        self.rescan_with_progress(store, |_| ControlFlow::Continue(()))
    }

    /// Walk the root again, reading only files that are new or whose size or modification
    /// time changed. `progress` counts those reads. The library is replaced only when the
    /// rescan completes: on error or cancellation it's left as it was.
    ///
    /// # Errors
    /// [`ScanError::Root`] if the root can no longer be read, [`ScanError::Cancelled`] if
    /// `progress` stopped it.
    pub fn rescan_with_progress(
        &mut self,
        store: &(impl TagStore + Sync),
        progress: impl FnMut(ScanProgress<'_>) -> ControlFlow<()>,
    ) -> Result<RescanSummary, ScanError> {
        let walk = walk::walk(&self.root).map_err(|source| ScanError::Root {
            path: self.root.clone(),
            source,
        })?;
        let before = self.tracks.len() + self.failures.len();
        let mut summary = RescanSummary::default();
        let mut unchanged = Vec::new();
        let mut still_failing = Vec::new();
        let mut to_read = Vec::new();
        for (path, stamp) in walk.audio {
            if self.tracks.get(&path).is_some_and(|t| t.stamp == stamp) {
                unchanged.push(path);
                summary.unchanged += 1;
            } else if self.failures.get(&path).is_some_and(|(s, _)| *s == stamp) {
                // Unchanged, so still unreadable: keep the old error rather than retry.
                still_failing.push(path);
                summary.unchanged += 1;
            } else {
                if self.tracks.contains_key(&path) || self.failures.contains_key(&path) {
                    summary.changed += 1;
                } else {
                    summary.added += 1;
                }
                to_read.push((path, stamp));
            }
        }
        summary.removed = before - summary.unchanged - summary.changed;

        let paths: Vec<PathBuf> = to_read.iter().map(|(p, _)| p.clone()).collect();
        let results = read::read_all(&paths, store, progress).ok_or(ScanError::Cancelled)?;
        // Only now that nothing can fail, move the unchanged entries across.
        let mut tracks = BTreeMap::new();
        for path in unchanged {
            if let Some(track) = self.tracks.remove(&path) {
                tracks.insert(path, track);
            }
        }
        let mut failures = BTreeMap::new();
        for path in still_failing {
            if let Some(failure) = self.failures.remove(&path) {
                failures.insert(path, failure);
            }
        }
        for ((path, stamp), result) in to_read.into_iter().zip(results) {
            match result {
                Ok(tags) => {
                    tracks.insert(path.clone(), Track { path, stamp, tags });
                }
                Err(error) => {
                    failures.insert(path, (stamp, error));
                }
            }
        }
        self.tracks = tracks;
        self.failures = failures;
        self.covers = walk.covers;
        self.walk_errors = walk.errors;
        Ok(summary)
    }

    /// Read these files again, for instance after a changeset wrote them. A file that's
    /// gone is dropped from the library; one outside the root is ignored.
    pub fn refresh<'p>(
        &mut self,
        store: &impl TagStore,
        paths: impl IntoIterator<Item = &'p Path>,
    ) {
        for path in paths {
            if !path.starts_with(&self.root) {
                continue;
            }
            self.tracks.remove(path);
            self.failures.remove(path);
            let stamp = match fs::symlink_metadata(path) {
                Ok(meta) if meta.is_file() => Stamp::of(&meta),
                _ => continue,
            };
            match store.read(path) {
                Ok(tags) => {
                    let path = path.to_owned();
                    self.tracks
                        .insert(path.clone(), Track { path, stamp, tags });
                }
                Err(error) => {
                    self.failures.insert(path.to_owned(), (stamp, error));
                }
            }
        }
    }

    /// The folder this library was scanned from.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Every track that was read, in path order.
    #[must_use]
    pub fn tracks(&self) -> impl ExactSizeIterator<Item = &Track> {
        self.tracks.values()
    }

    /// One track.
    #[must_use]
    pub fn track(&self, path: &Path) -> Option<&Track> {
        self.tracks.get(path)
    }

    /// Number of tracks read.
    #[must_use]
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    /// Whether no track was read.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// Audio files that couldn't be read, with why.
    #[must_use]
    pub fn failures(&self) -> impl ExactSizeIterator<Item = (&Path, &TagError)> {
        self.failures.iter().map(|(p, (_, e))| (p.as_path(), e))
    }

    /// Folders that couldn't be listed, so may hold files the library is missing.
    #[must_use]
    pub fn walk_errors(&self) -> &[(PathBuf, io::Error)] {
        &self.walk_errors
    }

    /// Cover images in a folder (`cover`, `folder` or `front`, as JPEG, PNG or WebP), best
    /// first.
    #[must_use]
    pub fn cover_files(&self, folder: &Path) -> &[PathBuf] {
        self.covers.get(folder).map_or(&[], Vec::as_slice)
    }

    /// The tracks grouped into albums, ordered by key.
    #[must_use]
    pub fn albums(&self) -> Vec<Album<'_>> {
        let mut albums: BTreeMap<AlbumKey, Album<'_>> = BTreeMap::new();
        for track in self.tracks.values() {
            let key = AlbumKey::of(&track.tags.tags);
            let album = albums.entry(key.clone()).or_insert_with(|| Album {
                key,
                tracks: Vec::new(),
                folders: BTreeSet::new(),
            });
            album.tracks.push(track);
            if let Some(folder) = track.path.parent() {
                album.folders.insert(folder);
            }
        }
        albums.into_values().collect()
    }
}
