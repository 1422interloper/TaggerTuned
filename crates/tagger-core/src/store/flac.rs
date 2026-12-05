//! Writing FLAC tags without moving the audio.
//!
//! A FLAC file is `fLaC`, then metadata blocks, then audio. Encoders leave a PADDING block
//! so tags can grow without moving the audio, but lofty keeps padding as it is and shifts
//! every byte of audio whenever the Vorbis comment block changes size. This writer reuses
//! the space instead: each run of adjacent comment and padding blocks is free space, and the
//! new comment block goes into the first run it fits, the rest of the run becoming padding.
//! If it moved, its old run becomes padding. Only bytes that differ are written. Usually
//! that is a few hundred bytes; with [`super::atomic`] on a copy-on-write filesystem the
//! whole crash-safe write then costs about that much.
//!
//! Only when nothing fits is the metadata rewritten, with [`NEW_PADDING`] bytes of padding
//! so the next edits fit, and the audio shifted once.
//!
//! Everything else is kept byte for byte: an ID3v2 tag in front of the stream, STREAMINFO,
//! seek tables, pictures, cue sheets, the comment block's vendor string, and comments we
//! don't model, even ones that aren't valid UTF-8.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use lofty::io::FileLike;

use super::TagError;
use crate::field::Field;
use crate::tags::TagEdits;

const STREAMINFO: u8 = 0;
const PADDING: u8 = 1;
const VORBIS_COMMENT: u8 = 4;
/// Block type 127 is forbidden: it would make a header look like a frame sync code.
const INVALID: u8 = 127;
const HEADER: usize = 4;
const MAX_CONTENT: usize = (1 << 24) - 1;

/// Padding given to a file whose metadata had to be rewritten, so later edits fit. The
/// same as libFLAC's default.
pub(super) const NEW_PADDING: usize = 8192;

/// How a write went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Written {
    /// The comments were already as asked; nothing was written.
    Unchanged,
    /// The new comments fit in the existing space. `bytes` were written.
    InPlace { bytes: usize },
    /// They didn't: the metadata was rewritten and the audio moved.
    Rewritten,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    ty: u8,
    /// Where its header starts.
    offset: u64,
    /// Its content length, without the header.
    len: usize,
}

impl Block {
    fn size(&self) -> u64 {
        (HEADER + self.len) as u64
    }

    fn end(&self) -> u64 {
        self.offset + self.size()
    }
}

/// The metadata blocks, in file order. The first starts right after `fLaC`; the audio
/// starts where the last ends.
#[derive(Debug)]
struct Layout {
    blocks: Vec<Block>,
}

impl Layout {
    fn start(&self) -> u64 {
        self.blocks[0].offset
    }

    fn audio_start(&self) -> u64 {
        self.blocks.last().map_or(0, Block::end)
    }
}

/// Apply `edits` to the Vorbis comments of the FLAC file at `path`, in place.
pub(super) fn write(path: &Path, edits: &TagEdits) -> Result<Written, TagError> {
    let corrupt = |message: &str| TagError::Corrupt {
        path: path.to_owned(),
        message: message.to_owned(),
    };
    let io_err = |e| TagError::io(path, e);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_err)?;
    let layout = read_layout(&mut file).map_err(|e| match e {
        LayoutError::Io(e) => io_err(e),
        LayoutError::Corrupt(m) => corrupt(m),
    })?;

    let mut comment_blocks = layout
        .blocks
        .iter()
        .enumerate()
        .filter(|(_, b)| b.ty == VORBIS_COMMENT);
    let old_index = comment_blocks.next().map(|(i, _)| i);
    if comment_blocks.next().is_some() {
        // Players differ on which one they read; don't guess.
        return Err(corrupt("the file has more than one Vorbis comment block"));
    }
    let old = match old_index {
        Some(i) => {
            let block = layout.blocks[i];
            let content =
                read_at(&mut file, block.offset + HEADER as u64, block.len).map_err(io_err)?;
            Some(Comments::parse(&content).map_err(corrupt)?)
        }
        None => None,
    };

    let mut comments = old.clone().unwrap_or_default();
    comments.edit(edits);
    let unchanged = match &old {
        Some(old) => *old == comments,
        None => comments.entries.is_empty(),
    };
    if unchanged {
        return Ok(Written::Unchanged);
    }
    let content = comments.encode();
    if content.len() > MAX_CONTENT {
        return Err(TagError::io(
            path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the tags exceed FLAC's 16 MiB block limit",
            ),
        ));
    }

    let written = if let Some(writes) = plan_in_place(&layout, old_index, &content) {
        let mut bytes = 0;
        for (offset, new) in writes {
            bytes += write_changes(&mut file, offset, &new).map_err(io_err)?;
        }
        Written::InPlace { bytes }
    } else {
        rewrite(&mut file, &layout, old_index, &content).map_err(io_err)?;
        Written::Rewritten
    };
    file.sync_data().map_err(io_err)?;
    Ok(written)
}

// ---- Layout ------------------------------------------------------------------------------

enum LayoutError {
    Io(io::Error),
    Corrupt(&'static str),
}

impl From<io::Error> for LayoutError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::UnexpectedEof {
            Self::Corrupt("the metadata ends early")
        } else {
            Self::Io(e)
        }
    }
}

fn read_layout(file: &mut File) -> Result<Layout, LayoutError> {
    let file_len = file.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    let mut head = [0_u8; 10];
    file.read_exact(&mut head)?;
    let mut start = 0;
    if &head[..3] == b"ID3" {
        // An ID3v2 tag in front of the stream: skip it, keep it as it is.
        if head[6..10].iter().any(|b| b & 0x80 != 0) {
            return Err(LayoutError::Corrupt("the ID3v2 tag size is malformed"));
        }
        let size = head[6..10]
            .iter()
            .fold(0_u64, |n, &b| (n << 7) | u64::from(b));
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        start = 10 + size + footer;
    }
    file.seek(SeekFrom::Start(start))?;
    let mut marker = [0_u8; 4];
    file.read_exact(&mut marker)?;
    if &marker != b"fLaC" {
        return Err(LayoutError::Corrupt("no FLAC stream marker"));
    }

    let mut blocks = Vec::new();
    let mut offset = start + 4;
    loop {
        let mut header = [0_u8; HEADER];
        file.read_exact(&mut header)?;
        let ty = header[0] & 0x7f;
        let last = header[0] & 0x80 != 0;
        let len =
            (usize::from(header[1]) << 16) | (usize::from(header[2]) << 8) | usize::from(header[3]);
        if ty == INVALID {
            return Err(LayoutError::Corrupt("invalid metadata block type"));
        }
        if blocks.is_empty() && ty != STREAMINFO {
            return Err(LayoutError::Corrupt(
                "the first metadata block isn't STREAMINFO",
            ));
        }
        let block = Block { ty, offset, len };
        if block.end() > file_len {
            return Err(LayoutError::Corrupt(
                "a metadata block runs past the end of the file",
            ));
        }
        blocks.push(block);
        offset = block.end();
        if last {
            break;
        }
        file.seek(SeekFrom::Start(offset))?;
    }
    Ok(Layout { blocks })
}

// ---- Planning ----------------------------------------------------------------------------

/// A maximal run of adjacent comment and padding blocks: space we may rearrange.
#[derive(Debug, Clone, Copy)]
struct Run {
    first: usize,
    last: usize,
    start: u64,
    end: u64,
    /// Holds the stream's last metadata block, so what we write there must end with the
    /// last-block flag.
    is_final: bool,
}

impl Run {
    fn size(&self) -> u64 {
        self.end - self.start
    }

    fn contains(&self, index: usize) -> bool {
        (self.first..=self.last).contains(&index)
    }

    /// Whether a comment block of `content_len` fits, leaving no space or enough for a
    /// padding header (a gap of 1–3 bytes can't be described).
    fn fits(&self, content_len: usize) -> bool {
        let need = (HEADER + content_len) as u64;
        self.size() == need || self.size() >= need + HEADER as u64
    }
}

fn runs(layout: &Layout) -> Vec<Run> {
    let free = |b: &Block| b.ty == VORBIS_COMMENT || b.ty == PADDING;
    let final_index = layout.blocks.len() - 1;
    let mut runs: Vec<Run> = Vec::new();
    for (i, block) in layout.blocks.iter().enumerate() {
        if !free(block) {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.last + 1 == i => {
                run.last = i;
                run.end = block.end();
            }
            _ => runs.push(Run {
                first: i,
                last: i,
                start: block.offset,
                end: block.end(),
                is_final: false,
            }),
        }
    }
    for run in &mut runs {
        run.is_final = run.last == final_index;
    }
    runs
}

/// The writes that put the new comment block into existing space, or `None` if it fits
/// nowhere. Prefers the run that already holds the comments.
fn plan_in_place(
    layout: &Layout,
    old_index: Option<usize>,
    content: &[u8],
) -> Option<Vec<(u64, Vec<u8>)>> {
    let runs = runs(layout);
    let home = old_index.and_then(|i| runs.iter().copied().find(|r| r.contains(i)));
    let target = home
        .filter(|r| r.fits(content.len()))
        .or_else(|| runs.iter().copied().find(|r| r.fits(content.len())))?;

    let mut writes = Vec::new();
    let mut bytes = Vec::with_capacity(usize::try_from(target.size()).ok()?);
    let leftover = usize::try_from(target.size()).ok()? - HEADER - content.len();
    push_block(
        &mut bytes,
        VORBIS_COMMENT,
        target.is_final && leftover == 0,
        content,
    );
    if leftover > 0 {
        push_padding(&mut bytes, target.is_final, leftover - HEADER);
    }
    writes.push((target.start, bytes));
    if let Some(home) = home.filter(|h| h.start != target.start) {
        let mut bytes = Vec::new();
        push_padding(
            &mut bytes,
            home.is_final,
            usize::try_from(home.size()).ok()? - HEADER,
        );
        writes.push((home.start, bytes));
    }
    Some(writes)
}

fn push_block(out: &mut Vec<u8>, ty: u8, last: bool, content: &[u8]) {
    push_header(out, ty, last, content.len());
    out.extend_from_slice(content);
}

fn push_padding(out: &mut Vec<u8>, last: bool, len: usize) {
    push_header(out, PADDING, last, len);
    out.resize(out.len() + len, 0);
}

fn push_header(out: &mut Vec<u8>, ty: u8, last: bool, len: usize) {
    debug_assert!(len <= MAX_CONTENT);
    out.push(ty | if last { 0x80 } else { 0 });
    out.extend_from_slice(&u32::try_from(len).unwrap_or(u32::MAX).to_be_bytes()[1..]);
}

// ---- Writing -----------------------------------------------------------------------------

fn read_at(file: &mut File, offset: u64, len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0; len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut buf)?;
    Ok(buf)
}

/// Write `new` at `offset`, skipping the unchanged bytes at either end. Returns how many
/// bytes were written.
fn write_changes(file: &mut File, offset: u64, new: &[u8]) -> io::Result<usize> {
    let old = read_at(file, offset, new.len())?;
    let Some(first) = old.iter().zip(new).position(|(a, b)| a != b) else {
        return Ok(0);
    };
    let last = new.len()
        - old
            .iter()
            .zip(new)
            .rev()
            .position(|(a, b)| a != b)
            .unwrap_or(0);
    file.seek(SeekFrom::Start(offset + first as u64))?;
    file.write_all(&new[first..last])?;
    Ok(last - first)
}

/// Rebuild the metadata: every block but padding as it was, the new comments in place of
/// the old (or after STREAMINFO), then fresh padding. Shifts the audio.
fn rewrite(
    file: &mut File,
    layout: &Layout,
    old_index: Option<usize>,
    content: &[u8],
) -> io::Result<()> {
    let start = layout.start();
    let old = read_at(
        file,
        start,
        usize::try_from(layout.audio_start() - start).unwrap_or(usize::MAX),
    )?;
    let mut region = Vec::with_capacity(old.len() + content.len() + NEW_PADDING);
    for (i, block) in layout.blocks.iter().enumerate() {
        match block.ty {
            PADDING => {}
            VORBIS_COMMENT => push_block(&mut region, VORBIS_COMMENT, false, content),
            _ => {
                let at = usize::try_from(block.offset - start).unwrap_or(usize::MAX);
                let raw = &old[at..at + HEADER + block.len];
                region.push(raw[0] & 0x7f);
                region.extend_from_slice(&raw[1..]);
            }
        }
        if i == 0 && old_index.is_none() {
            push_block(&mut region, VORBIS_COMMENT, false, content);
        }
    }
    push_padding(&mut region, true, NEW_PADDING);
    file.splice(start..layout.audio_start(), &region)?;
    file.flush()
}

// ---- Vorbis comments ---------------------------------------------------------------------

/// A Vorbis comment block, kept as bytes: entries are `KEY=value`, not necessarily UTF-8.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Comments {
    vendor: Vec<u8>,
    entries: Vec<Vec<u8>>,
}

impl Comments {
    fn parse(data: &[u8]) -> Result<Self, &'static str> {
        let mut cursor = Cursor(data);
        let parsed = (|| {
            let vendor = cursor.bytes()?.to_vec();
            let count = cursor.length()?;
            // Each entry takes at least its 4-byte length: a bigger count is a lie.
            if count > data.len() / 4 {
                return None;
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                entries.push(cursor.bytes()?.to_vec());
            }
            Some(Self { vendor, entries })
        })();
        parsed.ok_or("the Vorbis comment block is malformed")
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let len = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes();
        out.extend_from_slice(&len(self.vendor.len()));
        out.extend_from_slice(&self.vendor);
        out.extend_from_slice(&len(self.entries.len()));
        for entry in &self.entries {
            out.extend_from_slice(&len(entry.len()));
            out.extend_from_slice(entry);
        }
        out
    }

    /// For each edited field: drop every entry under any of its keys, then append the new
    /// values under its Vorbis key. Other entries keep their order and bytes.
    fn edit(&mut self, edits: &TagEdits) {
        for (field, values) in edits.iter() {
            self.entries
                .retain(|entry| entry_field(entry) != Some(field));
            for value in values {
                let mut entry = field.spec().vorbis.as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
                self.entries.push(entry);
            }
        }
        for (key, values) in edits.custom() {
            self.entries.retain(|entry| {
                !(entry.contains(&b'=')
                    && entry_key(entry).eq_ignore_ascii_case(key.as_str().as_bytes()))
            });
            for value in values {
                let mut entry = key.as_str().as_bytes().to_vec();
                entry.push(b'=');
                entry.extend_from_slice(value.as_bytes());
                self.entries.push(entry);
            }
        }
    }
}

/// Reads little-endian length-prefixed fields.
struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Some(head)
    }

    fn length(&mut self) -> Option<usize> {
        let bytes = <[u8; 4]>::try_from(self.take(4)?).ok()?;
        usize::try_from(u32::from_le_bytes(bytes)).ok()
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let len = self.length()?;
        self.take(len)
    }
}

/// The key of a `KEY=value` entry; the whole entry if it has no `=`.
fn entry_key(entry: &[u8]) -> &[u8] {
    entry
        .iter()
        .position(|&b| b == b'=')
        .map_or(entry, |i| &entry[..i])
}

fn entry_field(entry: &[u8]) -> Option<Field> {
    if !entry.contains(&b'=') {
        return None;
    }
    Field::from_key(std::str::from_utf8(entry_key(entry)).ok()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic FLAC file: blocks as (type, content), then `audio`.
    fn flac(prefix: &[u8], blocks: &[(u8, Vec<u8>)], audio: &[u8]) -> Vec<u8> {
        let mut out = prefix.to_vec();
        out.extend_from_slice(b"fLaC");
        for (i, (ty, content)) in blocks.iter().enumerate() {
            push_block(&mut out, *ty, i == blocks.len() - 1, content);
        }
        out.extend_from_slice(audio);
        out
    }

    fn comments(entries: &[&str]) -> Vec<u8> {
        Comments {
            vendor: b"reference libFLAC 1.4.3".to_vec(),
            entries: entries.iter().map(|e| e.as_bytes().to_vec()).collect(),
        }
        .encode()
    }

    const AUDIO: &[u8] = b"\xff\xf8audio frames that must never move or change";

    struct Fixture {
        path: std::path::PathBuf,
    }

    impl Fixture {
        fn new(bytes: &[u8]) -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static N: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "tagger-core-flac-{}-{}.flac",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, bytes).unwrap();
            Self { path }
        }

        fn bytes(&self) -> Vec<u8> {
            std::fs::read(&self.path).unwrap()
        }

        /// Block types in order, the comment entries, and the audio offset, checking the
        /// structure is valid (exactly one last flag, on the final block).
        fn inspect(&self) -> (Vec<u8>, Vec<String>, u64) {
            let mut file = File::open(&self.path).unwrap();
            let layout = read_layout(&mut file).ok().expect("valid layout");
            let bytes = self.bytes();
            for (i, b) in layout.blocks.iter().enumerate() {
                let last = bytes[usize::try_from(b.offset).unwrap()] & 0x80 != 0;
                assert_eq!(last, i == layout.blocks.len() - 1, "last flag on block {i}");
            }
            let entries = layout
                .blocks
                .iter()
                .find(|b| b.ty == VORBIS_COMMENT)
                .map(|b| {
                    let at = usize::try_from(b.offset).unwrap() + HEADER;
                    Comments::parse(&bytes[at..at + b.len])
                        .unwrap()
                        .entries
                        .into_iter()
                        .map(|e| String::from_utf8_lossy(&e).into_owned())
                        .collect()
                })
                .unwrap_or_default();
            let types = layout.blocks.iter().map(|b| b.ty).collect();
            (types, entries, layout.audio_start())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn set(field: Field, value: &str) -> TagEdits {
        TagEdits::new().set(field, [value]).validated().unwrap()
    }

    const PICTURE: u8 = 6;
    const SEEKTABLE: u8 = 3;

    #[test]
    fn same_size_edit_touches_only_the_changed_bytes() {
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&["TITLE=abc"])),
                (PADDING, vec![0; 100]),
            ],
            AUDIO,
        ));
        let before = f.bytes();
        assert_eq!(
            write(&f.path, &set(Field::Title, "xyz")).unwrap(),
            Written::InPlace { bytes: 3 }
        );
        let after = f.bytes();
        assert_eq!(after.len(), before.len());
        assert!(after.ends_with(AUDIO));
        assert_eq!(f.inspect().1, ["TITLE=xyz"]);
    }

    #[test]
    fn growth_takes_space_from_adjacent_padding() {
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&["TITLE=a"])),
                (PADDING, vec![0; 100]),
            ],
            AUDIO,
        ));
        let len = f.bytes().len();
        let (_, _, audio) = f.inspect();
        assert!(matches!(
            write(&f.path, &set(Field::Album, "An album")).unwrap(),
            Written::InPlace { .. }
        ));
        let (types, entries, audio_after) = f.inspect();
        assert_eq!(types, [STREAMINFO, VORBIS_COMMENT, PADDING]);
        assert_eq!(entries, ["TITLE=a", "ALBUM=An album"]);
        assert_eq!(
            (audio_after, f.bytes().len()),
            (audio, len),
            "audio didn't move"
        );
    }

    /// The common layout: a picture between the comments and the padding. The comments move
    /// into the padding and the picture isn't rewritten.
    #[test]
    fn comments_move_past_a_picture_into_padding() {
        let picture: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (SEEKTABLE, vec![2; 18]),
                (VORBIS_COMMENT, comments(&["TITLE=a"])),
                (PICTURE, picture.clone()),
                (PADDING, vec![0; 1000]),
            ],
            AUDIO,
        ));
        let (_, _, audio) = f.inspect();
        let Written::InPlace { bytes } = write(&f.path, &set(Field::Album, "An album")).unwrap()
        else {
            panic!("expected an in-place write");
        };
        assert!(
            bytes < 200,
            "wrote {bytes} bytes; the picture must not be rewritten"
        );
        let (types, entries, audio_after) = f.inspect();
        assert_eq!(
            types,
            [
                STREAMINFO,
                SEEKTABLE,
                PADDING,
                PICTURE,
                VORBIS_COMMENT,
                PADDING
            ]
        );
        assert_eq!(entries, ["TITLE=a", "ALBUM=An album"]);
        assert_eq!(audio_after, audio);
        let bytes = f.bytes();
        assert!(bytes.windows(picture.len()).any(|w| w == picture));
        assert!(bytes.ends_with(AUDIO));

        // A later, smaller edit stays where the comments now are.
        write(&f.path, &set(Field::Album, "B")).unwrap();
        assert_eq!(f.inspect().1, ["TITLE=a", "ALBUM=B"]);
        assert_eq!(f.inspect().2, audio);
    }

    #[test]
    fn without_room_the_metadata_is_rewritten_with_padding() {
        let picture = vec![7; 300];
        let prefix = b"ID3\x04\x00\x00\x00\x00\x00\x05hello";
        let f = Fixture::new(&flac(
            prefix,
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&["TITLE=a"])),
                (PICTURE, picture.clone()),
            ],
            AUDIO,
        ));
        assert_eq!(
            write(&f.path, &set(Field::Album, "An album")).unwrap(),
            Written::Rewritten
        );
        let (types, entries, _) = f.inspect();
        assert_eq!(types, [STREAMINFO, VORBIS_COMMENT, PICTURE, PADDING]);
        assert_eq!(entries, ["TITLE=a", "ALBUM=An album"]);
        let bytes = f.bytes();
        assert!(bytes.starts_with(prefix), "the ID3v2 tag is kept");
        assert!(bytes.ends_with(AUDIO));
        assert!(bytes.windows(picture.len()).any(|w| w == picture));

        // The next edit fits.
        assert!(matches!(
            write(&f.path, &set(Field::Genre, "Rock")).unwrap(),
            Written::InPlace { .. }
        ));
    }

    /// Shrinking by 1–3 bytes can't leave a gap a padding header would fit in.
    #[test]
    fn a_gap_too_small_for_padding_forces_a_rewrite() {
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&["TITLE=abcd"])),
            ],
            AUDIO,
        ));
        assert_eq!(
            write(&f.path, &set(Field::Title, "ab")).unwrap(),
            Written::Rewritten
        );
        assert_eq!(f.inspect().0, [STREAMINFO, VORBIS_COMMENT, PADDING]);
        assert!(f.bytes().ends_with(AUDIO));
    }

    #[test]
    fn a_new_comment_block_goes_into_padding() {
        let f = Fixture::new(&flac(
            b"",
            &[(STREAMINFO, vec![1; 34]), (PADDING, vec![0; 200])],
            AUDIO,
        ));
        assert!(matches!(
            write(&f.path, &set(Field::Title, "t")).unwrap(),
            Written::InPlace { .. }
        ));
        let (types, entries, _) = f.inspect();
        assert_eq!(types, [STREAMINFO, VORBIS_COMMENT, PADDING]);
        assert_eq!(entries, ["TITLE=t"]);
    }

    #[test]
    fn other_entries_and_the_vendor_survive_byte_for_byte() {
        let mut raw =
            Comments::parse(&comments(&["TITLE=a", "X-CUSTOM=keep", "title=alias"])).unwrap();
        raw.entries.push(b"BADUTF8=\xff\xfe".to_vec());
        raw.entries.push(b"no equals sign".to_vec());
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, raw.encode()),
                (PADDING, vec![0; 100]),
            ],
            AUDIO,
        ));
        write(&f.path, &set(Field::Title, "new")).unwrap();
        let bytes = f.bytes();
        let layout = read_layout(&mut File::open(&f.path).unwrap()).ok().unwrap();
        let block = layout.blocks[1];
        let at = usize::try_from(block.offset).unwrap() + HEADER;
        let after = Comments::parse(&bytes[at..at + block.len]).unwrap();
        assert_eq!(after.vendor, b"reference libFLAC 1.4.3");
        assert_eq!(
            after.entries,
            [
                b"X-CUSTOM=keep".to_vec(),
                b"BADUTF8=\xff\xfe".to_vec(),
                b"no equals sign".to_vec(),
                b"TITLE=new".to_vec(),
            ]
        );
    }

    #[test]
    fn no_op_edits_write_nothing() {
        let f = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&["TITLE=a"])),
            ],
            AUDIO,
        ));
        assert_eq!(
            write(&f.path, &set(Field::Title, "a")).unwrap(),
            Written::Unchanged
        );
        let empty = Fixture::new(&flac(b"", &[(STREAMINFO, vec![1; 34])], AUDIO));
        let remove = TagEdits::new().remove(Field::Title).validated().unwrap();
        assert_eq!(write(&empty.path, &remove).unwrap(), Written::Unchanged);
    }

    #[test]
    fn malformed_files_are_refused_untouched() {
        let two = Fixture::new(&flac(
            b"",
            &[
                (STREAMINFO, vec![1; 34]),
                (VORBIS_COMMENT, comments(&[])),
                (VORBIS_COMMENT, comments(&[])),
            ],
            AUDIO,
        ));
        let before = two.bytes();
        assert!(matches!(
            write(&two.path, &set(Field::Title, "t")),
            Err(TagError::Corrupt { .. })
        ));
        assert_eq!(two.bytes(), before);

        let mut truncated = flac(
            b"",
            &[(STREAMINFO, vec![1; 34]), (PADDING, vec![0; 100])],
            b"",
        );
        truncated.truncate(60);
        let truncated = Fixture::new(&truncated);
        assert!(matches!(
            write(&truncated.path, &set(Field::Title, "t")),
            Err(TagError::Corrupt { .. })
        ));
    }
}
