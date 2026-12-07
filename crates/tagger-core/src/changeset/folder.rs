//! Folder images: the `cover.jpg` beside an album's tracks, which players and servers
//! (Navidrome among them) show when a track has no embedded cover, or prefer to it.
//!
//! A proposal names a folder, not a file. The preview picks the file: the image players
//! already show from that folder (`cover.*`, then `folder.*`, then `front.*`), overwritten
//! under its own name so two images never compete; failing that, a new `cover.jpg`. The
//! picture is converted to suit the name (a `.jpg` gets JPEG).
//!
//! Applying goes through the journal like a tag write: the file's old content is saved in
//! the picture store first, the new content replaces it atomically, and undo puts the old
//! bytes back, or deletes a cover the batch created.

use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::Source;
use crate::artwork::{ArtError, for_extension};
use crate::library::cover_images;
use crate::picture::{Picture, PictureRef, sniff_mime};
use crate::store::TagError;

/// The name of a new folder image.
pub(super) const NEW_COVER: &str = "cover.jpg";

/// The largest existing folder image we'll replace: its bytes are kept for undo.
const MAX_BACKUP: u64 = 64 * 1024 * 1024;

/// A proposed folder image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderChange {
    /// The new image; `None` removes the file (only undo proposes that).
    pub picture: Option<Picture>,
    /// The image file to write, when undo restores a particular one; `None` lets the
    /// preview choose (see the module docs).
    pub(super) file: Option<PathBuf>,
    /// Who proposed it.
    pub source: Source,
}

/// A folder image as the preview found it, and what applying would make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDiff {
    /// The album folder.
    pub folder: PathBuf,
    /// The image file to write or remove.
    pub file: PathBuf,
    /// What the file holds now; `None` if it doesn't exist yet.
    pub before: Option<PictureRef>,
    /// What it will hold, already in the file's format; `None` removes it.
    pub after: Option<Picture>,
    /// Who proposed it.
    pub source: Source,
}

/// What the preview found for one folder.
#[derive(Debug)]
#[non_exhaustive]
pub enum FolderPreview {
    /// The folder image would change.
    Changes(FolderDiff),
    /// The folder image already holds this picture.
    Unchanged(PathBuf),
    /// The folder image can't be written.
    Failed {
        /// The album folder.
        folder: PathBuf,
        /// Why.
        error: FolderError,
    },
}

impl FolderPreview {
    /// The album folder.
    #[must_use]
    pub fn folder(&self) -> &Path {
        match self {
            Self::Changes(diff) => &diff.folder,
            Self::Unchanged(folder) | Self::Failed { folder, .. } => folder,
        }
    }
}

/// Why a folder image can't be written.
#[derive(Debug)]
#[non_exhaustive]
pub enum FolderError {
    /// The folder or the image file couldn't be read or written.
    Io {
        /// The folder or file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The picture couldn't be decoded, or converted for the file.
    Art {
        /// The image file.
        path: PathBuf,
        /// Why.
        error: ArtError,
    },
    /// The existing image is too large to keep a copy of for undo.
    TooLarge {
        /// The image file.
        path: PathBuf,
        /// Its size in bytes.
        size: u64,
    },
}

impl fmt::Display for FolderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Art { path, error } => write!(f, "{}: {error}", path.display()),
            Self::TooLarge { path, size } => write!(
                f,
                "{}: too large to keep for undo ({size} bytes)",
                path.display()
            ),
        }
    }
}

impl std::error::Error for FolderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Art { error, .. } => Some(error),
            Self::TooLarge { .. } => None,
        }
    }
}

impl FolderError {
    /// As a [`TagError`], for reports that list files and folder images together.
    pub(super) fn into_tag_error(self) -> TagError {
        match self {
            Self::Io { path, source } => TagError::io(&path, source),
            Self::Art { ref path, .. } | Self::TooLarge { ref path, .. } => {
                let path = path.clone();
                TagError::io(&path, io::Error::other(self.to_string()))
            }
        }
    }
}

fn io_error(path: &Path) -> impl FnOnce(io::Error) -> FolderError {
    let path = path.to_owned();
    move |source| FolderError::Io { path, source }
}

/// What an image file holds now: `None` if it doesn't exist.
pub(super) fn current(file: &Path) -> Result<Option<Picture>, FolderError> {
    let meta = match fs::symlink_metadata(file) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(file)(e)),
    };
    if !meta.is_file() {
        let e = io::Error::new(io::ErrorKind::InvalidInput, "not a regular file");
        return Err(io_error(file)(e));
    }
    if meta.len() > MAX_BACKUP {
        return Err(FolderError::TooLarge {
            path: file.to_owned(),
            size: meta.len(),
        });
    }
    let data = fs::read(file).map_err(io_error(file))?;
    let mime = sniff_mime(&data).unwrap_or_default().to_owned();
    Ok(Some(Picture::from_file(mime, String::new(), data.into())))
}

/// Compare a proposal with the folder as it is now.
pub(super) fn preview(folder: &Path, change: &FolderChange) -> FolderPreview {
    match diff(folder, change) {
        Ok(Some(diff)) => FolderPreview::Changes(diff),
        Ok(None) => FolderPreview::Unchanged(folder.to_owned()),
        Err(error) => FolderPreview::Failed {
            folder: folder.to_owned(),
            error,
        },
    }
}

fn diff(folder: &Path, change: &FolderChange) -> Result<Option<FolderDiff>, FolderError> {
    let file = match &change.file {
        Some(file) => file.clone(),
        None => cover_images(folder)
            .map_err(io_error(folder))?
            .into_iter()
            .next()
            .unwrap_or_else(|| folder.join(NEW_COVER)),
    };
    let after = match (&change.picture, &change.file) {
        // Undo restores exact bytes.
        (Some(picture), Some(_)) => Some(picture.clone()),
        (Some(picture), None) => {
            let extension = file.extension().and_then(OsStr::to_str).unwrap_or_default();
            let converted =
                for_extension(picture, extension).map_err(|error| FolderError::Art {
                    path: file.clone(),
                    error,
                })?;
            Some(converted)
        }
        (None, _) => None,
    };
    let before = current(&file)?.map(|p| p.to_ref());
    let unchanged = match (&before, &after) {
        (Some(b), Some(a)) => b.hash == a.hash() && b.size == a.data().len() as u64,
        (None, None) => true,
        _ => false,
    };
    Ok((!unchanged).then(|| FolderDiff {
        folder: folder.to_owned(),
        file,
        before,
        after,
        source: change.source,
    }))
}

/// Whether the file still holds what the preview saw (comparing content, not the MIME
/// type or description a [`PictureRef`] also carries).
pub(super) fn matches(now: Option<&Picture>, seen: Option<&PictureRef>) -> bool {
    match (now, seen) {
        (Some(now), Some(seen)) => now.hash() == seen.hash && now.data().len() as u64 == seen.size,
        (None, None) => true,
        _ => false,
    }
}

/// Make the file hold `after`, or remove it.
pub(super) fn write(file: &Path, after: Option<&Picture>) -> io::Result<()> {
    match after {
        Some(picture) => crate::store::write_file(file, picture.data()),
        None => match fs::remove_file(file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        },
    }
}
