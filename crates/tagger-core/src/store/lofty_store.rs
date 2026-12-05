//! [`TagStore`] over real files, using lofty's concrete per-format types.
//!
//! lofty also offers a format-agnostic `Tag`, but its own key set can't represent every
//! field here and folds aliases its own way. Entries are mapped by [`super::raw`] instead,
//! so reading and writing share one key table ([`crate::Field`]), and lofty is used for the
//! byte-level work.
//!
//! Writes always go through the whole concrete file (`MpegFile`, `FlacFile`, …), never a
//! bare tag: saving a lone Vorbis comment block into a FLAC file, for one, drops every
//! embedded picture.

use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use lofty::aac::AacFile;
use lofty::ape::{ApeFile, ApeTag};
use lofty::config::{ParseOptions, ParsingMode, WriteOptions};
use lofty::file::{AudioFile, FileType};
use lofty::flac::FlacFile;
use lofty::id3::v1::Id3v1Tag;
use lofty::id3::v2::{Frame, Id3v2Tag, Id3v2Version};
use lofty::iff::aiff::AiffFile;
use lofty::iff::wav::{RiffInfoList, WavFile};
use lofty::mp4::{Ilst, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::musepack::MpcFile;
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::ogg::{OpusFile, SpeexFile, VorbisFile};
use lofty::probe::Probe;
use lofty::tag::{ItemValue, TagExt, TagType};
use lofty::wavpack::WavPackFile;

use super::flac;
use super::raw::{self, RawEntry};
use super::{
    AudioFormat, Container, FileTags, TagError, TagStore, Unsupported, WriteNote, WriteOutcome,
    apply, picture_support, prepare_pictures, write_target,
};
use crate::picture::{Picture, PictureInfo, PictureKind};
use crate::tags::{TagEdits, TagSet};

/// Reads and writes tags in files on disk.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoftyStore;

impl LoftyStore {
    /// A new store.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

/// The first 16 bytes of every ASF (WMA/WMV) file: the ASF header object GUID.
const ASF_HEADER_GUID: [u8; 16] = [
    0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE, 0x6C,
];

/// Open a file and identify its format from its content.
fn open(path: &Path) -> Result<(AudioFormat, BufReader<File>), TagError> {
    let file = File::open(path).map_err(|e| TagError::io(path, e))?;
    let probe = Probe::new(BufReader::new(file))
        .guess_file_type()
        .map_err(|e| TagError::io(path, e))?;
    let file_type = probe.file_type();
    let mut reader = probe.into_inner();

    let format = match file_type {
        Some(FileType::Mpeg) => AudioFormat::Mpeg,
        Some(FileType::Aac) => AudioFormat::Aac,
        Some(FileType::Mp4) => AudioFormat::Mp4,
        Some(FileType::Flac) => AudioFormat::Flac,
        Some(FileType::Vorbis) => AudioFormat::Vorbis,
        Some(FileType::Opus) => AudioFormat::Opus,
        Some(FileType::Speex) => AudioFormat::Speex,
        Some(FileType::Wav) => AudioFormat::Wav,
        Some(FileType::Aiff) => AudioFormat::Aiff,
        Some(FileType::Ape) => AudioFormat::Ape,
        Some(FileType::WavPack) => AudioFormat::WavPack,
        Some(FileType::Mpc) => AudioFormat::Musepack,
        _ => {
            reader
                .seek(SeekFrom::Start(0))
                .map_err(|e| TagError::io(path, e))?;
            let mut header = [0_u8; 16];
            let is_asf = reader.read_exact(&mut header).is_ok() && header == ASF_HEADER_GUID;
            let reason = if is_asf {
                Unsupported::Wma
            } else {
                Unsupported::UnknownFormat
            };
            return Err(TagError::Unsupported {
                path: path.to_owned(),
                reason,
            });
        }
    };
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| TagError::io(path, e))?;
    Ok((format, reader))
}

/// Containers found in a file, in TagLib's priority order, each flattened to raw entries.
#[derive(Default)]
struct Sources(Vec<Found>);

struct Found {
    container: Container,
    entries: Vec<RawEntry>,
    /// Whether TagLib would treat this container as holding tags. Emptiness follows
    /// TagLib's rules, not ours: an ID3v2 tag with nothing but a picture still counts,
    /// and hides the containers after it.
    non_empty: bool,
    /// Whether TagLib reads this container at all for the format.
    read_by_taglib: bool,
}

impl Sources {
    fn push(&mut self, container: Container, entries: Vec<RawEntry>, non_empty: bool) {
        self.0.push(Found {
            container,
            entries,
            non_empty,
            read_by_taglib: true,
        });
    }
    fn id3v2(&mut self, tag: Option<&Id3v2Tag>) {
        if let Some(tag) = tag {
            let version = match tag.original_version() {
                Id3v2Version::V2 => 2,
                Id3v2Version::V3 => 3,
                Id3v2Version::V4 => 4,
            };
            self.push(
                Container::Id3v2 { version },
                raw::id3v2(tag),
                !tag.is_empty(),
            );
        }
    }
    /// An ID3v2 tag that TagLib skips over without reading (in APE and Musepack files).
    fn id3v2_unread(&mut self, tag: Option<&Id3v2Tag>) {
        self.id3v2(tag);
        if tag.is_some()
            && let Some(found) = self.0.last_mut()
        {
            found.read_by_taglib = false;
        }
    }
    fn id3v1(&mut self, tag: Option<&Id3v1Tag>) {
        if let Some(tag) = tag {
            self.push(Container::Id3v1, raw::id3v1(tag), !tag.is_empty());
        }
    }
    fn ape(&mut self, tag: Option<&ApeTag>) {
        if let Some(tag) = tag {
            self.push(Container::Ape, raw::ape(tag), !tag.is_empty());
        }
    }
    fn vorbis(&mut self, tag: Option<&VorbisComments>) {
        if let Some(tag) = tag {
            // Pictures in a FLAC file live outside the comment block, and TagLib keeps
            // Ogg pictures out of the field list, so only fields decide emptiness.
            let non_empty = tag.items().next().is_some();
            self.push(Container::VorbisComments, raw::vorbis(tag), non_empty);
        }
    }
    fn riff_info(&mut self, tag: Option<&RiffInfoList>) {
        if let Some(tag) = tag {
            self.push(Container::RiffInfo, raw::riff_info(tag), !tag.is_empty());
        }
    }

    /// What TagLib-based players (Navidrome among them) see: TagLib takes every field from the first non-empty container it
    /// reads and ignores the rest, with no merging.
    fn into_file_tags(self, format: AudioFormat) -> FileTags {
        let mut file = FileTags {
            format,
            containers: Vec::with_capacity(self.0.len()),
            source: None,
            tags: TagSet::new(),
            unmapped: Vec::new(),
            pictures: Vec::new(),
            partial: false,
        };
        for found in self.0 {
            file.containers.push(found.container);
            if file.source.is_none() && found.read_by_taglib && found.non_empty {
                let (mut tags, unmapped) = raw::to_tags(found.entries);
                tags.split_number_pairs();
                file.source = Some(found.container);
                file.tags = tags;
                file.unmapped = unmapped;
            }
        }
        file
    }
}

fn same_container(a: Container, b: Container) -> bool {
    std::mem::discriminant(&a) == std::mem::discriminant(&b)
}

fn read_options(cover_art: bool) -> ParseOptions {
    ParseOptions::new().read_cover_art(cover_art)
}

/// Run a lofty call, classifying its error.
fn lofty_op<T, E>(path: &Path, result: Result<T, E>) -> Result<T, TagError>
where
    E: std::error::Error + 'static,
{
    result.map_err(|e| TagError::from_lofty(path, &e))
}

/// How much of a file's pictures to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pictures {
    /// Enough to list them in [`FileTags::pictures`].
    Listed,
    /// Their bytes too.
    Full,
}

type Embedded = Vec<(PictureKind, Picture)>;

/// Read with a given lofty parsing mode: the tags, and the pictures in the container the
/// format keeps them in (empty when only listing a FLAC file's).
fn read_with(
    path: &Path,
    mode: ParsingMode,
    want: Pictures,
) -> Result<(FileTags, Embedded), TagError> {
    let (format, mut reader) = open(path)?;
    // A FLAC file's picture blocks are read by our own code, which can list them without
    // reading the images. In other formats the pictures sit among the tags.
    let opts = read_options(format != AudioFormat::Flac).parsing_mode(mode);
    let r = &mut reader;
    let mut sources = Sources::default();
    let mut found = Embedded::new();
    match format {
        AudioFormat::Mpeg => {
            let f = lofty_op(path, MpegFile::read_from(r, opts))?;
            sources.id3v2(f.id3v2());
            sources.ape(f.ape());
            sources.id3v1(f.id3v1());
            found = id3_pictures(f.id3v2());
        }
        AudioFormat::Aac => {
            let f = lofty_op(path, AacFile::read_from(r, opts))?;
            sources.id3v2(f.id3v2());
            sources.id3v1(f.id3v1());
            found = id3_pictures(f.id3v2());
        }
        AudioFormat::Mp4 => {
            let f = lofty_op(path, Mp4File::read_from(r, opts))?;
            if let Some(tag) = f.ilst() {
                sources.push(Container::Mp4Ilst, raw::ilst(tag), !tag.is_empty());
                found = mp4_pictures(tag);
            }
        }
        AudioFormat::Flac => {
            let f = lofty_op(path, FlacFile::read_from(r, opts))?;
            sources.vorbis(f.vorbis_comments());
            sources.id3v2(f.id3v2());
        }
        AudioFormat::Vorbis => {
            let f = lofty_op(path, VorbisFile::read_from(r, opts))?;
            sources.vorbis(Some(f.vorbis_comments()));
            found = ogg_pictures(f.vorbis_comments());
        }
        AudioFormat::Opus => {
            let f = lofty_op(path, OpusFile::read_from(r, opts))?;
            sources.vorbis(Some(f.vorbis_comments()));
            found = ogg_pictures(f.vorbis_comments());
        }
        AudioFormat::Speex => {
            let f = lofty_op(path, SpeexFile::read_from(r, opts))?;
            sources.vorbis(Some(f.vorbis_comments()));
            found = ogg_pictures(f.vorbis_comments());
        }
        AudioFormat::Wav => {
            let f = lofty_op(path, WavFile::read_from(r, opts))?;
            sources.id3v2(f.id3v2());
            sources.riff_info(f.riff_info());
            found = id3_pictures(f.id3v2());
        }
        AudioFormat::Aiff => {
            let f = lofty_op(path, AiffFile::read_from(r, opts))?;
            sources.id3v2(f.id3v2());
            found = id3_pictures(f.id3v2());
        }
        AudioFormat::Ape => {
            let f = lofty_op(path, ApeFile::read_from(r, opts))?;
            sources.ape(f.ape());
            sources.id3v2_unread(f.id3v2());
            sources.id3v1(f.id3v1());
            found = ape_pictures(f.ape());
        }
        AudioFormat::WavPack => {
            let f = lofty_op(path, WavPackFile::read_from(r, opts))?;
            sources.ape(f.ape());
            sources.id3v1(f.id3v1());
            found = ape_pictures(f.ape());
        }
        AudioFormat::Musepack => {
            let f = lofty_op(path, MpcFile::read_from(r, opts))?;
            sources.ape(f.ape());
            sources.id3v2_unread(f.id3v2());
            sources.id3v1(f.id3v1());
            found = ape_pictures(f.ape());
        }
    }
    drop(reader);
    let mut file = sources.into_file_tags(format);
    if format == AudioFormat::Flac {
        match want {
            Pictures::Listed => file.pictures = flac::picture_infos(path),
            Pictures::Full => found = flac::pictures(path)?,
        }
    }
    if file.pictures.is_empty() {
        file.pictures = found
            .iter()
            .map(|(kind, p)| PictureInfo {
                kind: *kind,
                mime: p.mime().to_owned(),
                description: p.description().to_owned(),
                size: p.data().len() as u64,
            })
            .collect();
    }
    Ok((file, found))
}

/// Read, falling back to skipping malformed frames: lofty's default mode rejects the whole
/// file over one (an ID3v2 date frame holding "unknown", say), and this way the file can
/// still be listed and its problems reported.
fn read_lenient(path: &Path, want: Pictures) -> Result<(FileTags, Embedded), TagError> {
    match read_with(path, ParsingMode::BestAttempt, want) {
        Err(err @ TagError::Corrupt { .. }) => match read_with(path, ParsingMode::Relaxed, want) {
            Ok((mut file, found)) => {
                file.partial = true;
                Ok((file, found))
            }
            Err(_) => Err(err),
        },
        result => result,
    }
}

fn id3_pictures(tag: Option<&Id3v2Tag>) -> Embedded {
    tag.into_iter()
        .flat_map(|tag| tag.iter())
        .filter_map(|frame| match frame {
            Frame::Picture(f) => apply::from_lofty(&f.picture),
            _ => None,
        })
        .collect()
}

fn ogg_pictures(tag: &VorbisComments) -> Embedded {
    tag.pictures()
        .iter()
        .filter_map(|(p, _)| apply::from_lofty(p))
        .collect()
}

/// `covr` pictures have no kind or description; they're read as front covers.
fn mp4_pictures(tag: &Ilst) -> Embedded {
    tag.pictures()
        .into_iter()
        .flatten()
        .map(|p| {
            let mime = p.mime_type().map(|m| m.as_str().to_owned());
            let picture =
                Picture::from_file(mime.unwrap_or_default(), String::new(), p.data().into());
            (PictureKind::FrontCover, picture)
        })
        .collect()
}

/// Binary items under a picture key, holding `description NUL image`.
fn ape_pictures(tag: Option<&ApeTag>) -> Embedded {
    tag.into_iter()
        .flatten()
        .filter_map(|item| {
            let kind = apply::ape_picture_kind(item.key())?;
            let ItemValue::Binary(bytes) = item.value() else {
                return None;
            };
            let split = bytes.iter().position(|&b| b == 0)?;
            let data = &bytes[split + 1..];
            let description = String::from_utf8_lossy(&bytes[..split]).into_owned();
            let mime = crate::picture::sniff_mime(data).unwrap_or_default();
            Some((
                kind,
                Picture::from_file(mime.to_owned(), description, data.into()),
            ))
        })
        .collect()
}

impl TagStore for LoftyStore {
    fn read(&self, path: &Path) -> Result<FileTags, TagError> {
        read_lenient(path, Pictures::Listed).map(|(file, _)| file)
    }

    fn read_pictures(&self, path: &Path) -> Result<Vec<(PictureKind, Picture)>, TagError> {
        read_lenient(path, Pictures::Full).map(|(_, found)| found)
    }

    fn write(&self, path: &Path, edits: &TagEdits) -> Result<WriteOutcome, TagError> {
        let mut edits = edits.validated()?;
        let current = self.read(path)?;
        if current.partial {
            return Err(TagError::partial(path));
        }
        let mut outcome = WriteOutcome::default();
        // Writing to a container TagLib isn't reading would make it the first non-empty
        // one and hide everything else, so bring the visible fields along. An MP3's APE tag
        // is handled by the fuller migration in `write_mpeg` instead.
        if let Some(from) = current.source
            && !same_container(from, write_target(current.format))
            && !(current.format == AudioFormat::Mpeg && from == Container::Ape)
        {
            let (fields, skipped) = edits.carry_over(&current.tags);
            outcome.notes.push(WriteNote::CarriedOver {
                from,
                fields,
                skipped,
            });
        }
        edits.widen_number_pairs(&current.tags);
        for (kind, pictures) in edits.pictures() {
            picture_support(current.format, kind, pictures).map_err(|reason| {
                TagError::Unsupported {
                    path: path.to_owned(),
                    reason,
                }
            })?;
        }
        if edits.pictures().next().is_some() {
            edits = prepare_pictures(current.format, &self.read_pictures(path)?, &edits);
        }
        let e = &edits;

        let (format, reader) = open(path)?;
        match format {
            AudioFormat::Mpeg => write_mpeg(path, reader, e, &mut outcome)?,
            AudioFormat::Aac => edit(path, reader, |f: &mut AacFile| {
                let tag = id3v2_edited(f.remove_id3v2(), e)?;
                f.set_id3v2(tag);
                Ok(())
            })?,
            AudioFormat::Wav => edit(path, reader, |f: &mut WavFile| {
                let tag = id3v2_edited(f.remove_id3v2(), e)?;
                f.set_id3v2(tag);
                Ok(())
            })?,
            AudioFormat::Aiff => edit(path, reader, |f: &mut AiffFile| {
                let tag = id3v2_edited(f.remove_id3v2(), e)?;
                f.set_id3v2(tag);
                Ok(())
            })?,
            AudioFormat::Mp4 => edit(path, reader, |f: &mut Mp4File| {
                let mut tag = f.remove_ilst().unwrap_or_default();
                apply::ilst(&mut tag, e)?;
                f.set_ilst(tag);
                Ok(())
            })?,
            AudioFormat::Flac => {
                // Our own writer: lofty would move all the audio whenever the comment block
                // changes size. Any ID3v2 tag in front of the stream is left as it was.
                drop(reader);
                if flac::write(path, e)? == flac::Written::Rewritten {
                    outcome.notes.push(WriteNote::Rewritten {
                        padding: flac::NEW_PADDING,
                    });
                }
            }
            AudioFormat::Vorbis => edit(path, reader, |f: &mut VorbisFile| {
                apply::vorbis(f.vorbis_comments_mut(), e);
                Ok(())
            })?,
            AudioFormat::Opus => edit(path, reader, |f: &mut OpusFile| {
                apply::vorbis(f.vorbis_comments_mut(), e);
                Ok(())
            })?,
            AudioFormat::Speex => edit(path, reader, |f: &mut SpeexFile| {
                apply::vorbis(f.vorbis_comments_mut(), e);
                Ok(())
            })?,
            AudioFormat::Ape => edit(path, reader, |f: &mut ApeFile| {
                let tag = ape_edited(f.remove_ape(), e)?;
                f.set_ape(tag);
                Ok(())
            })?,
            AudioFormat::WavPack => edit(path, reader, |f: &mut WavPackFile| {
                let tag = ape_edited(f.remove_ape(), e)?;
                f.set_ape(tag);
                Ok(())
            })?,
            AudioFormat::Musepack => edit(path, reader, |f: &mut MpcFile| {
                let tag = ape_edited(f.remove_ape(), e)?;
                f.set_ape(tag);
                Ok(())
            })?,
        }
        Ok(outcome)
    }
}

/// Read the whole concrete file (pictures included, or saving would drop them), let
/// `change` edit its tags, then save it back over the same path.
fn edit<F: AudioFile>(
    path: &Path,
    mut reader: BufReader<File>,
    change: impl FnOnce(&mut F) -> Result<(), TagError>,
) -> Result<(), TagError> {
    let mut file = lofty_op(path, F::read_from(&mut reader, read_options(true)))?;
    change(&mut file)?;
    drop(reader);
    lofty_op(path, file.save_to_path(path, WriteOptions::default()))
}

/// Apply edits to an ID3v2 tag, creating it if the file had none.
fn id3v2_edited(tag: Option<Id3v2Tag>, edits: &TagEdits) -> Result<Id3v2Tag, TagError> {
    let mut tag = tag.unwrap_or_default();
    apply::id3v2(&mut tag, edits)?;
    Ok(tag)
}

/// Apply edits to an APEv2 tag, creating it if the file had none.
fn ape_edited(tag: Option<ApeTag>, edits: &TagEdits) -> Result<ApeTag, TagError> {
    let mut tag = tag.unwrap_or_default();
    apply::ape(&mut tag, edits)?;
    Ok(tag)
}

/// MP3: edit ID3v2 (written as v2.4), fold any APEv2 tag into it, then remove the APE tag.
fn write_mpeg(
    path: &Path,
    reader: BufReader<File>,
    edits: &TagEdits,
    outcome: &mut WriteOutcome,
) -> Result<(), TagError> {
    let mut strip_ape = false;
    edit(path, reader, |f: &mut MpegFile| {
        let mut id3 = f.remove_id3v2().unwrap_or_default();
        if let Some(ape) = f.remove_ape() {
            strip_ape = migrate_ape(&ape, &mut id3, edits, outcome)?;
            if !strip_ape {
                f.set_ape(ape);
            }
        }
        apply::id3v2(&mut id3, edits)?;
        f.set_id3v2(id3);
        Ok(())
    })?;
    // Saving rewrites the tags the file still holds but leaves a removed one on disk.
    if strip_ape {
        lofty_op(
            path,
            TagType::Ape.remove_from_path(path, WriteOptions::default()),
        )?;
    }
    Ok(())
}

/// Fold an MP3's APEv2 tag into its ID3v2 tag before the APE tag is removed.
///
/// Navidrome advises against MP3s carrying both. Fields the ID3v2 tag lacks (and that this
/// write doesn't set) are copied over; APE items that map to no field are kept as `TXXX`
/// frames. Returns whether the APE tag can now be removed: not if it holds binary items
/// such as cover art, which can't be carried over without loss.
fn migrate_ape(
    ape: &ApeTag,
    id3: &mut Id3v2Tag,
    edits: &TagEdits,
    outcome: &mut WriteOutcome,
) -> Result<bool, TagError> {
    if raw::ape_has_non_text(ape) {
        outcome.notes.push(WriteNote::ApeKept);
        return Ok(false);
    }

    let (id3_tags, _) = raw::to_tags(raw::id3v2(id3));
    let (mut ape_tags, unmapped) = raw::to_tags(raw::ape(ape));
    ape_tags.split_number_pairs();

    let mut carried = TagEdits::new();
    let mut fields = 0;
    let mut extras: Vec<(String, Vec<String>)> = Vec::new();
    for (field, values) in ape_tags.iter() {
        if id3_tags.contains(field) || edits.get(field).is_some() {
            continue;
        }
        let single = TagEdits::new().set(field, values.iter().cloned());
        match single.validated() {
            Ok(valid) => {
                for (f, v) in valid.iter() {
                    carried.insert(f, v.to_vec());
                }
                fields += 1;
            }
            // A value that doesn't fit the field (an unparseable date, say) is kept under
            // its original APE key rather than dropped.
            Err(_) => extras.push((field.spec().vorbis.to_owned(), values.to_vec())),
        }
    }
    for (key, value) in unmapped {
        match extras
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        {
            Some((_, values)) => values.push(value),
            None => extras.push((key, vec![value])),
        }
    }

    // Widen against the merged view, so carrying over only a total keeps ID3v2's number.
    let mut merged = id3_tags;
    merged.fill_from(ape_tags);
    carried.widen_number_pairs(&merged);
    apply::id3v2(id3, &carried)?;
    for (key, values) in &extras {
        apply::id3v2_keep_extra(id3, key, values);
    }
    outcome.notes.push(WriteNote::ApeMigrated {
        fields,
        extra: extras.len(),
    });
    Ok(true)
}
