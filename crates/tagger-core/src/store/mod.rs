//! Reading and writing tags in audio files.
//!
//! [`TagStore`] is the boundary between the tag model and the bytes on disk.
//! [`LoftyStore`] implements it for real files; [`MemoryStore`] holds tags in memory for
//! tests of code built on top.
//!
//! Writes edit the file's existing tag: only the fields named in a [`TagEdits`] change,
//! and every frame, atom or comment we don't model (pictures, lyrics, private frames…) is
//! kept. [`TagStore::write`] edits the file in place; [`TagStore::write_atomic`] edits a
//! copy and renames it into place, so a crash can't leave a half-written file. The
//! changeset layer only ever uses the latter.

mod apply;
mod atomic;
pub(crate) use atomic::write_file;
mod flac;
mod lofty_store;
mod memory;
mod raw;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

pub use lofty_store::LoftyStore;
pub use memory::MemoryStore;

use serde::{Deserialize, Serialize};

use std::collections::BTreeMap;

use crate::field::ITUNES_MEAN;
use crate::picture::{Picture, PictureInfo, PictureKind};
use crate::tags::{CustomKey, InvalidValue, TagEdits, TagKey, TagSet};

/// Reads and writes the tags of audio files.
pub trait TagStore {
    /// Read a file's tags.
    ///
    /// # Errors
    /// [`TagError::Unsupported`] for formats we can't handle, [`TagError::Corrupt`] when the
    /// file can't be parsed, [`TagError::Io`] when it can't be read.
    fn read(&self, path: &Path) -> Result<FileTags, TagError>;

    /// Apply edits to a file's tags, leaving every other field and frame as it was.
    ///
    /// # Errors
    /// [`TagError::InvalidValue`] if an edit doesn't fit its field (nothing is written), and
    /// the same errors as [`TagStore::read`].
    fn write(&self, path: &Path, edits: &TagEdits) -> Result<WriteOutcome, TagError>;

    /// Read a file's embedded pictures, bytes included, in file order: the pictures
    /// [`FileTags::pictures`] lists.
    ///
    /// # Errors
    /// As for [`TagStore::read`].
    fn read_pictures(&self, path: &Path) -> Result<Vec<(PictureKind, Picture)>, TagError>;

    /// Like [`TagStore::write`], but crash-safe: the edits go to a temporary copy beside
    /// the file, which is flushed to disk and renamed over it. After a crash the path holds
    /// either the old file or the new one.
    ///
    /// The file keeps its permission bits, and its modification time too when
    /// `preserve_mtime` is set. Symbolic links are refused ([`Unsupported::Symlink`]).
    ///
    /// # Errors
    /// As for [`TagStore::write`]. Edits are validated before the file is copied.
    fn write_atomic(
        &self,
        path: &Path,
        edits: &TagEdits,
        preserve_mtime: bool,
    ) -> Result<WriteOutcome, TagError> {
        let edits = edits.validated()?;
        atomic::replace(path, preserve_mtime, |temp| self.write(temp, &edits))
    }
}

/// Audio formats we read and write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AudioFormat {
    /// MPEG audio (MP3, MP2, MP1).
    Mpeg,
    /// Raw AAC in an ADTS stream.
    Aac,
    /// MPEG-4 audio: M4A, M4B, ALAC.
    Mp4,
    /// FLAC.
    Flac,
    /// Ogg Vorbis.
    Vorbis,
    /// Ogg Opus.
    Opus,
    /// Ogg Speex.
    Speex,
    /// WAV.
    Wav,
    /// AIFF.
    Aiff,
    /// Monkey's Audio.
    Ape,
    /// WavPack.
    WavPack,
    /// Musepack.
    Musepack,
}

/// A tag container found in a file. A file can carry several.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum Container {
    /// ID3v2, with the version it was stored as. Writes always produce ID3v2.4.
    Id3v2 {
        /// The major version on disk: 2, 3 or 4.
        version: u8,
    },
    /// ID3v1, read as a fallback and never written.
    Id3v1,
    /// APEv2.
    Ape,
    /// Vorbis comments (FLAC, Ogg).
    VorbisComments,
    /// MP4 `ilst` atoms.
    Mp4Ilst,
    /// RIFF INFO chunk in WAV, read as a fallback.
    RiffInfo,
}

/// What [`TagStore::read`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTags {
    /// The detected format (from the file's content, not its extension).
    pub format: AudioFormat,
    /// Every tag container present, in the order TagLib considers them.
    pub containers: Vec<Container>,
    /// The container TagLib-based players such as Navidrome read: the first non-empty one in [`FileTags::containers`].
    /// TagLib doesn't merge containers, so the others are invisible to those players (an ID3v2
    /// tag in a FLAC file with Vorbis comments, a WAV's RIFF INFO when it has ID3v2). `None`
    /// when every container is empty.
    pub source: Option<Container>,
    /// Canonical tags, from [`FileTags::source`] alone: what those players see.
    pub tags: TagSet,
    /// Text entries in [`FileTags::source`] that don't map to any canonical field, as
    /// `(native key, value)`. Not interpreted, and preserved on write; listed for
    /// information and diagnostics.
    pub unmapped: Vec<(String, String)>,
    /// Embedded pictures, from the container the format's pictures live in (FLAC's
    /// picture blocks, Vorbis comments in Ogg, ID3v2, MP4's `covr`, APE). Listed without
    /// their bytes; [`TagStore::read_pictures`] reads those. Pictures of a kind outside
    /// the 21 defined are kept but not listed.
    pub pictures: Vec<PictureInfo>,
    /// Some entries couldn't be parsed (an ID3v2 date frame holding "unknown", say) and
    /// were skipped, so they're missing from `tags` even though TagLib-based players, which read
    /// them as plain text, may show them. Writes to such a file are refused, because
    /// saving would drop the skipped entries.
    pub partial: bool,
}

impl FileTags {
    /// Custom tags: the entries in [`FileTags::unmapped`] that sit in [`FileTags::source`]'s
    /// slot for custom tags (any key in Vorbis comments and APE, `TXXX` in ID3v2,
    /// `----:com.apple.iTunes:` in MP4). Other unmapped entries, such as ID3v2 frames we don't
    /// model, aren't custom tags: they can't be edited, only kept.
    #[must_use]
    pub fn custom(&self) -> BTreeMap<CustomKey, Vec<String>> {
        let mut custom: BTreeMap<CustomKey, Vec<String>> = BTreeMap::new();
        let Some(source) = self.source else {
            return custom;
        };
        for (native, value) in &self.unmapped {
            if let Some(key) = custom_key(source, native) {
                custom.entry(key).or_default().push(value.clone());
            }
        }
        custom
    }

    /// The picture shown as the cover: the first front cover, or failing that the first
    /// picture of kind [`PictureKind::Other`]. Many encoders store the cover untyped, and
    /// the original Tagger showed such a picture as the front cover too.
    #[must_use]
    pub fn cover(&self) -> Option<&PictureInfo> {
        let first = |kind| self.pictures.iter().find(|p| p.kind == kind);
        first(PictureKind::FrontCover).or_else(|| first(PictureKind::Other))
    }

    /// The current values of a field or custom tag; empty if absent.
    #[must_use]
    pub fn values(&self, key: &TagKey) -> Vec<String> {
        match key {
            TagKey::Field(field) => self.tags.get(*field).to_vec(),
            TagKey::Custom(key) => self.custom().remove(key).unwrap_or_default(),
        }
    }
}

/// Check that `format` can hold `pictures` as the pictures of `kind`.
///
/// # Errors
/// [`Unsupported::Pictures`] saying why not.
pub fn picture_support(
    format: AudioFormat,
    kind: PictureKind,
    pictures: &[Picture],
) -> Result<(), Unsupported> {
    let refuse = |reason| Err(Unsupported::Pictures { kind, reason });
    if pictures.is_empty() {
        return Ok(());
    }
    match format {
        AudioFormat::Mp4 if kind != PictureKind::FrontCover => {
            return refuse("MP4 has no picture kinds; it stores front covers only");
        }
        AudioFormat::Ape | AudioFormat::WavPack | AudioFormat::Musepack if pictures.len() > 1 => {
            return refuse("APE tags hold one picture of each kind");
        }
        _ => {}
    }
    if matches!(kind, PictureKind::FileIcon | PictureKind::OtherFileIcon) && pictures.len() > 1 {
        return refuse("a file has at most one icon of each kind");
    }
    Ok(())
}

/// The edits as they will be written to a file holding `current` pictures: ID3v2 allows
/// one picture per description, and tools built on mutagen (Picard, beets) see only one of
/// any two that share one, so a repeated description gets a counter, as Picard does: "",
/// "(1)", "(2)"… or "Booklet", "Booklet (1)"…
pub(crate) fn prepare_pictures(
    format: AudioFormat,
    current: &[(PictureKind, Picture)],
    edits: &TagEdits,
) -> TagEdits {
    if !matches!(write_target(format), Container::Id3v2 { .. }) || edits.pictures().next().is_none()
    {
        return edits.clone();
    }
    let replaced: Vec<PictureKind> = edits.pictures().map(|(kind, _)| kind).collect();
    let mut used: std::collections::HashSet<String> = current
        .iter()
        .filter(|(kind, _)| !replaced.contains(kind))
        .map(|(_, p)| p.description().to_owned())
        .collect();
    let mut out = edits.clone();
    for (kind, pictures) in edits.pictures() {
        let unique = pictures
            .iter()
            .map(|p| {
                let base = p.description();
                let mut description = base.to_owned();
                let mut n = 1;
                while used.contains(&description) {
                    description = if base.is_empty() {
                        format!("({n})")
                    } else {
                        format!("{base} ({n})")
                    };
                    n += 1;
                }
                used.insert(description.clone());
                if description == base {
                    p.clone()
                } else {
                    Picture::from_file(p.mime().to_owned(), description, p.shared_data())
                }
            })
            .collect();
        out.insert_pictures(kind, unique);
    }
    out
}

/// The container a write goes to for each format.
pub(crate) fn write_target(format: AudioFormat) -> Container {
    match format {
        AudioFormat::Mpeg | AudioFormat::Aac | AudioFormat::Wav | AudioFormat::Aiff => {
            Container::Id3v2 { version: 4 }
        }
        AudioFormat::Mp4 => Container::Mp4Ilst,
        AudioFormat::Flac | AudioFormat::Vorbis | AudioFormat::Opus | AudioFormat::Speex => {
            Container::VorbisComments
        }
        AudioFormat::Ape | AudioFormat::WavPack | AudioFormat::Musepack => Container::Ape,
    }
}

/// The custom tag a native key in `container` stands for, if any.
pub(crate) fn custom_key(container: Container, native: &str) -> Option<CustomKey> {
    let name = match container {
        Container::VorbisComments | Container::Ape => native,
        Container::Id3v2 { .. } => native.strip_prefix("TXXX:")?,
        Container::Mp4Ilst => native
            .strip_prefix("----:")?
            .strip_prefix(ITUNES_MEAN)?
            .strip_prefix(':')?,
        Container::Id3v1 | Container::RiffInfo => return None,
    };
    Some(CustomKey::from_file(name))
}

/// The native key a custom tag is written under in `container`: the inverse of
/// [`custom_key`].
pub(crate) fn native_custom_key(container: Container, key: &CustomKey) -> String {
    match container {
        Container::Id3v2 { .. } => format!("TXXX:{key}"),
        Container::Mp4Ilst => format!("----:{ITUNES_MEAN}:{key}"),
        _ => key.as_str().to_owned(),
    }
}

/// Something worth reporting about a successful write.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum WriteNote {
    /// An MP3's APEv2 tag was folded into its ID3v2 tag and removed, as Navidrome advises.
    ApeMigrated {
        /// Canonical fields copied into ID3v2 because ID3v2 lacked them.
        fields: usize,
        /// Unmapped APE items kept as `TXXX` frames.
        extra: usize,
    },
    /// An MP3's APEv2 tag was left in place because it holds binary items (such as cover
    /// art) that can't be carried over without loss.
    ApeKept,
    /// The write went to a different container from the one TagLib-based players were reading (for
    /// example Vorbis comments in a FLAC whose only tags were in ID3v2). Writing would have
    /// hidden the old container's fields, so they were copied across first. The old
    /// container is left in the file, unchanged and now unread.
    CarriedOver {
        /// The container those players read before the write.
        from: Container,
        /// Fields copied into the written container.
        fields: usize,
        /// Fields left behind because their values don't fit the field (an unparseable
        /// date, say); they stay only in the old container.
        skipped: usize,
    },
    /// The new tags didn't fit in the space the file had for them, so the whole file was
    /// rewritten to make room, with `padding` spare bytes so later edits fit without
    /// another rewrite. Most writes only touch the tags.
    Rewritten {
        /// Spare bytes now reserved after the tags.
        padding: usize,
    },
}

/// The result of a successful write.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WriteOutcome {
    /// Things the caller may want to surface to the user.
    pub notes: Vec<WriteNote>,
}

/// Why a format can't be handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unsupported {
    /// Windows Media Audio (ASF). Planned for after v1.
    Wma,
    /// Not an audio format we recognise.
    UnknownFormat,
    /// A symbolic link. Writing would replace the link with a regular file, so it's
    /// refused; edit the file it points to instead.
    Symlink,
    /// A picture change the format can't store.
    Pictures {
        /// The kind of picture.
        kind: PictureKind,
        /// Why.
        reason: &'static str,
    },
}

impl fmt::Display for Unsupported {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Wma => "WMA files are not supported yet",
            Self::UnknownFormat => "not a recognised audio format",
            Self::Symlink => "symbolic links are not written; edit the file they point to",
            Self::Pictures { kind, reason } => return write!(f, "{kind}: {reason}"),
        })
    }
}

/// A failed read or write.
#[derive(Debug)]
#[non_exhaustive]
pub enum TagError {
    /// The file couldn't be opened, read or written.
    Io {
        /// The file.
        path: PathBuf,
        /// The underlying error.
        source: io::Error,
    },
    /// The format isn't supported.
    Unsupported {
        /// The file.
        path: PathBuf,
        /// Why.
        reason: Unsupported,
    },
    /// The file is damaged, or its tags are malformed beyond what can be read safely.
    Corrupt {
        /// The file.
        path: PathBuf,
        /// What the parser reported.
        message: String,
    },
    /// An edit was rejected before anything was written.
    InvalidValue(InvalidValue),
}

impl TagError {
    pub(crate) fn io(path: &Path, source: io::Error) -> Self {
        Self::Io {
            path: path.to_owned(),
            source,
        }
    }

    /// The file has entries lofty couldn't parse ([`FileTags::partial`]), and saving it
    /// would drop them.
    pub(crate) fn partial(path: &Path) -> Self {
        Self::Corrupt {
            path: path.to_owned(),
            message: "some tag entries can't be parsed, and saving would drop them".into(),
        }
    }

    /// Classify a parser error: I/O failures stay I/O errors, except running out of data
    /// (a truncated file), which like any other parse failure means the file is damaged.
    pub(crate) fn from_lofty(path: &Path, error: &(dyn std::error::Error + 'static)) -> Self {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error);
        while let Some(err) = source {
            if let Some(io_err) = err.downcast_ref::<io::Error>()
                && io_err.kind() != io::ErrorKind::UnexpectedEof
            {
                return Self::io(path, io::Error::new(io_err.kind(), error.to_string()));
            }
            source = err.source();
        }
        Self::Corrupt {
            path: path.to_owned(),
            message: error.to_string(),
        }
    }
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "{}: {source}", path.display()),
            Self::Unsupported { path, reason } => write!(f, "{}: {reason}", path.display()),
            Self::Corrupt { path, message } => {
                write!(f, "{}: damaged file or tags: {message}", path.display())
            }
            Self::InvalidValue(invalid) => invalid.fmt(f),
        }
    }
}

impl std::error::Error for TagError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidValue(invalid) => Some(invalid),
            _ => None,
        }
    }
}

impl From<InvalidValue> for TagError {
    fn from(value: InvalidValue) -> Self {
        Self::InvalidValue(value)
    }
}
