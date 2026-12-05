//! Native tag entries in TagLib-style key notation, and their mapping to canonical fields.
//!
//! Each container is flattened into `(key, value)` entries named the way TagLib's
//! `mappings.yaml` names them: Vorbis and APE field names as-is, ID3v2 frame IDs
//! (`TPE1`, `TXXX:ARTISTS`, `TIPL:producer`, `UFID:http://musicbrainz.org`), MP4 atom names
//! (`©alb`, `----:com.apple.iTunes:ARTISTS`). The same functions decide, on write, which
//! existing entries belong to a field being replaced, so read and write can't disagree.

use lofty::ape::ApeTag;
use lofty::id3::v1::{GENRES, Id3v1Tag};
use lofty::id3::v2::{Frame, Id3v2Tag};
use lofty::iff::wav::RiffInfoList;
use lofty::mp4::{Atom, AtomData, AtomIdent, Ilst};
use lofty::ogg::tag::VorbisComments;

use crate::field::{Field, ITUNES_MEAN};
use crate::tags::TagSet;

/// One native entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RawEntry {
    /// The key in TagLib-style notation.
    pub(crate) key: String,
    /// A second key to try. TagLib exposes `TXXX:FOO` and
    /// `----:com.apple.iTunes:FOO` as plain `FOO` too.
    pub(crate) fallback: Option<String>,
    /// One value. Multi-valued entries produce one `RawEntry` per value.
    pub(crate) value: String,
}

impl RawEntry {
    fn new(key: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            fallback: None,
            value: value.into(),
        }
    }

    fn with_fallback(key: String, fallback: &str, value: impl Into<String>) -> Self {
        Self {
            key,
            fallback: Some(fallback.to_owned()),
            value: value.into(),
        }
    }

    /// The canonical field this entry maps to, if any.
    pub(crate) fn field(&self) -> Option<Field> {
        Field::from_key(&self.key).or_else(|| self.fallback.as_deref().and_then(Field::from_key))
    }
}

/// Map entries to canonical fields. Entries with no field come back as `unmapped`.
pub(crate) fn to_tags(entries: Vec<RawEntry>) -> (TagSet, Vec<(String, String)>) {
    let mut tags = TagSet::new();
    let mut unmapped = Vec::new();
    for entry in entries {
        match entry.field() {
            Some(field) => tags.push(field, entry.value),
            None => unmapped.push((entry.key, entry.value)),
        }
    }
    (tags, unmapped)
}

/// Split a NUL-separated multi-value string (ID3v2.4, APE), dropping a trailing empty value.
fn split_nul(value: &str) -> impl Iterator<Item = &str> {
    value.strip_suffix('\0').unwrap_or(value).split('\0')
}

// ---- ID3v2 -------------------------------------------------------------------------------

pub(crate) fn id3v2(tag: &Id3v2Tag) -> Vec<RawEntry> {
    tag.iter().flat_map(id3v2_frame).collect()
}

/// The entries one ID3v2 frame contributes. Frames we don't model (pictures, synced
/// lyrics, private data…) contribute none, which is also what keeps them untouched on write.
pub(crate) fn id3v2_frame(frame: &Frame<'_>) -> Vec<RawEntry> {
    match frame {
        Frame::Text(f) => {
            let id = f.id().as_str();
            split_nul(&f.value)
                .map(|v| {
                    RawEntry::new(
                        id,
                        if id == "TCON" {
                            id3v1_genre(v)
                        } else {
                            v.into()
                        },
                    )
                })
                .collect()
        }
        Frame::UserText(f) => split_nul(&f.content)
            .map(|v| RawEntry::with_fallback(format!("TXXX:{}", f.description), &f.description, v))
            .collect(),
        Frame::Timestamp(f) => vec![RawEntry::new(f.id().as_str(), f.timestamp.to_string())],
        Frame::Comment(f) => {
            let key = if f.description.is_empty() {
                "comment".to_owned()
            } else {
                format!("COMM:{}", f.description)
            };
            vec![RawEntry::new(key, f.content.clone())]
        }
        Frame::UnsynchronizedText(f) => {
            let key = if f.description.is_empty() {
                "lyrics".to_owned()
            } else {
                format!("USLT:{}", f.description)
            };
            vec![RawEntry::new(key, f.content.clone())]
        }
        Frame::UniqueFileIdentifier(f) => vec![RawEntry::new(
            format!("UFID:{}", f.owner),
            String::from_utf8_lossy(&f.identifier),
        )],
        Frame::Url(f) => vec![RawEntry::new(f.id().as_str(), f.url())],
        Frame::KeyValue(f) => f
            .key_value_pairs
            .iter()
            .map(|(role, name)| RawEntry::new(format!("{}:{role}", f.id().as_str()), name.clone()))
            .collect(),
        _ => Vec::new(),
    }
}

/// ID3v2.3 and earlier allow genres as ID3v1 genre numbers: `17` or `(17)`.
fn id3v1_genre(value: &str) -> String {
    let number = value
        .strip_prefix('(')
        .and_then(|v| v.strip_suffix(')'))
        .unwrap_or(value);
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| GENRES.get(n))
        .map_or_else(|| value.to_owned(), |genre| (*genre).to_owned())
}

// ---- ID3v1 -------------------------------------------------------------------------------

pub(crate) fn id3v1(tag: &Id3v1Tag) -> Vec<RawEntry> {
    let mut entries = Vec::new();
    let mut add = |key: &str, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.trim().is_empty()) {
            entries.push(RawEntry::new(key, value));
        }
    };
    add("title", tag.title.clone());
    add("artist", tag.artist.clone());
    add("album", tag.album.clone());
    // The ID3v1 year is the main date, as TagLib and Picard treat it.
    add("date", tag.year.map(|y| y.to_string()));
    add("comment", tag.comment.clone());
    add("track", tag.track_number.map(|n| n.to_string()));
    add(
        "genre",
        tag.genre
            .and_then(|g| GENRES.get(usize::from(g)))
            .map(|g| (*g).to_owned()),
    );
    entries
}

// ---- Vorbis comments, APE, RIFF INFO -----------------------------------------------------

pub(crate) fn vorbis(tag: &VorbisComments) -> Vec<RawEntry> {
    tag.items().map(|(k, v)| RawEntry::new(k, v)).collect()
}

/// APE text items. Binary and locator items (cover art, links) contribute nothing.
pub(crate) fn ape(tag: &ApeTag) -> Vec<RawEntry> {
    tag.into_iter()
        .filter_map(|item| Some((item.key(), item.text_values()?)))
        .flat_map(|(key, values)| values.map(move |v| RawEntry::new(key, v)))
        .collect()
}

/// Whether an APE tag holds anything besides text (cover art, binary data, locators).
pub(crate) fn ape_has_non_text(tag: &ApeTag) -> bool {
    tag.into_iter().any(|item| item.text_values().is_none())
}

pub(crate) fn riff_info(tag: &RiffInfoList) -> Vec<RawEntry> {
    tag.into_iter()
        .map(|(k, v)| RawEntry::new(k.as_str(), v.as_str()))
        .collect()
}

// ---- MP4 ---------------------------------------------------------------------------------

/// The key and fallback key for an MP4 atom.
pub(crate) fn mp4_key(ident: &AtomIdent<'_>) -> (String, Option<String>) {
    match ident {
        // Fourcc bytes are Latin-1: `©` is 0xA9.
        AtomIdent::Fourcc(fourcc) => (fourcc.iter().map(|&b| char::from(b)).collect(), None),
        AtomIdent::Freeform { mean, name } => {
            let fallback = mean
                .eq_ignore_ascii_case(ITUNES_MEAN)
                .then(|| name.to_string());
            (format!("----:{mean}:{name}"), fallback)
        }
    }
}

pub(crate) fn ilst(tag: &Ilst) -> Vec<RawEntry> {
    tag.into_iter().flat_map(mp4_atom).collect()
}

pub(crate) fn mp4_atom(atom: &Atom<'_>) -> Vec<RawEntry> {
    let (key, fallback) = mp4_key(atom.ident());
    let is_pair = matches!(atom.ident(), AtomIdent::Fourcc(f) if f == b"trkn" || f == b"disk");
    atom.data()
        .filter_map(|data| match data {
            AtomData::UTF8(s) | AtomData::UTF16(s) => Some(s.clone()),
            AtomData::SignedInteger(n) => Some(n.to_string()),
            AtomData::UnsignedInteger(n) => Some(n.to_string()),
            AtomData::Bool(b) => Some(if *b { "1" } else { "0" }.to_owned()),
            AtomData::Unknown { data, .. } if is_pair => mp4_number_pair(data),
            AtomData::Unknown { data, .. } => mp4_integer(data),
            AtomData::Picture(_) => None,
        })
        .map(|value| RawEntry {
            key: key.clone(),
            fallback: fallback.clone(),
            value,
        })
        .collect()
}

/// Decode `trkn`/`disk` data: two reserved bytes, a big-endian u16 number, then a u16
/// total. Returned as `n/t`, or `n` when the total is 0.
fn mp4_number_pair(data: &[u8]) -> Option<String> {
    let number = u16::from_be_bytes([*data.get(2)?, *data.get(3)?]);
    let total = match (data.get(4), data.get(5)) {
        (Some(&hi), Some(&lo)) => u16::from_be_bytes([hi, lo]),
        _ => 0,
    };
    Some(if total == 0 {
        number.to_string()
    } else {
        format!("{number}/{total}")
    })
}

/// Decode a big-endian integer of 1–8 bytes (`tmpo` is usually 2, `rtng` 1).
fn mp4_integer(data: &[u8]) -> Option<String> {
    if data.is_empty() || data.len() > 8 {
        return None;
    }
    let value = data.iter().fold(0_u64, |acc, &b| (acc << 8) | u64::from(b));
    Some(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn txxx_falls_back_to_bare_description() {
        let entry = RawEntry::with_fallback("TXXX:ALBUMARTISTS".into(), "ALBUMARTISTS", "x");
        assert_eq!(entry.field(), Some(Field::AlbumArtists));
        let entry = RawEntry::with_fallback("TXXX:Album Artists".into(), "Album Artists", "x");
        assert_eq!(entry.field(), Some(Field::AlbumArtists));
    }

    #[test]
    fn numeric_id3_genres_resolve() {
        assert_eq!(id3v1_genre("17"), "Rock");
        assert_eq!(id3v1_genre("(17)"), "Rock");
        assert_eq!(id3v1_genre("Shoegaze"), "Shoegaze");
        assert_eq!(id3v1_genre("9999"), "9999");
    }

    #[test]
    fn mp4_pairs_and_integers() {
        assert_eq!(
            mp4_number_pair(&[0, 0, 0, 3, 0, 12, 0, 0]).as_deref(),
            Some("3/12")
        );
        assert_eq!(mp4_number_pair(&[0, 0, 0, 3, 0, 0]).as_deref(), Some("3"));
        assert_eq!(mp4_number_pair(&[0, 0]), None);
        assert_eq!(mp4_integer(&[0, 120]).as_deref(), Some("120"));
        assert_eq!(mp4_integer(&[]), None);
    }

    #[test]
    fn mp4_keys_use_navidrome_notation() {
        assert_eq!(mp4_key(&AtomIdent::Fourcc(*b"\xa9day")).0, "©day");
        let (key, fallback) = mp4_key(&AtomIdent::Freeform {
            mean: "com.apple.iTunes".into(),
            name: "ARTISTS".into(),
        });
        assert_eq!(key, "----:com.apple.iTunes:ARTISTS");
        assert_eq!(fallback.as_deref(), Some("ARTISTS"));
    }

    #[test]
    fn unmapped_entries_are_reported() {
        let (tags, unmapped) = to_tags(vec![
            RawEntry::new("TITLE", "Song"),
            RawEntry::new("SOMETHING_ELSE", "x"),
        ]);
        assert_eq!(tags.first(Field::Title), Some("Song"));
        assert_eq!(
            unmapped,
            vec![("SOMETHING_ELSE".to_owned(), "x".to_owned())]
        );
    }
}
