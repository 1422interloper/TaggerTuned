//! Applying validated edits to each tag container.
//!
//! For every edited field: first remove every existing entry that reads as that field
//! (including legacy aliases such as `TXXX:Album Artists`), then write the values under the
//! field's single preferred key. Entries that map to no edited field are never touched.
//! The removal test is [`raw`]'s read mapping, so read and write always agree on what an
//! entry means.

use std::borrow::Cow;

use lofty::TextEncoding;
use lofty::ape::{ApeItem, ApeTag};
use lofty::id3::v2::{
    CommentFrame, ExtendedTextFrame, Frame, FrameId, Id3v2Tag, KeyValueFrame, TextInformationFrame,
    TimestampFrame, UniqueFileIdentifierFrame, UnsynchronizedTextFrame, UrlLinkFrame,
};
use lofty::mp4::{Atom, AtomData, AtomIdent, DataType, Ilst};
use lofty::ogg::tag::VorbisComments;
use lofty::tag::ItemValue;
use lofty::tag::items::{Timestamp, UNKNOWN_LANGUAGE};

use super::raw;
use crate::field::{Field, ITUNES_MEAN, Id3Key, MUSICBRAINZ_UFID_OWNER, Mp4Key, Part};
use crate::tags::{InvalidValue, NUMBER_PAIRS, TagEdits};

// ---- Vorbis comments ---------------------------------------------------------------------

pub(crate) fn vorbis(tag: &mut VorbisComments, edits: &TagEdits) {
    for (field, values) in edits.iter() {
        let keys: Vec<String> = tag
            .items()
            .filter(|(k, _)| Field::from_key(k) == Some(field))
            .map(|(k, _)| k.to_owned())
            .collect();
        for key in keys {
            tag.remove(&key).for_each(drop);
        }
        for value in values {
            tag.push(field.spec().vorbis.to_owned(), value.clone());
        }
    }
    for (key, values) in edits.custom() {
        let keys: Vec<String> = tag
            .items()
            .filter(|(k, _)| k.eq_ignore_ascii_case(key.as_str()))
            .map(|(k, _)| k.to_owned())
            .collect();
        for k in keys {
            tag.remove(&k).for_each(drop);
        }
        for value in values {
            tag.push(key.as_str().to_owned(), value.clone());
        }
    }
}

// ---- APEv2 -------------------------------------------------------------------------------

pub(crate) fn ape(tag: &mut ApeTag, edits: &TagEdits) -> Result<(), InvalidValue> {
    for (field, values) in edits.iter() {
        let keys: Vec<String> = (&*tag)
            .into_iter()
            .filter(|item| Field::from_key(item.key()) == Some(field))
            .map(|item| item.key().to_owned())
            .collect();
        for key in keys {
            tag.remove(&key);
        }
        if values.is_empty() {
            continue;
        }
        // APE keeps multiple values in one item, NUL-separated.
        let joined = values.join("\0");
        let item = ApeItem::new(
            field.spec().vorbis.to_owned(),
            ItemValue::Text(joined.clone()),
        )
        .map_err(|e| InvalidValue {
            key: field.into(),
            value: joined,
            reason: e.to_string(),
        })?;
        tag.insert(item);
    }
    for (key, values) in edits.custom() {
        let existing: Vec<String> = (&*tag)
            .into_iter()
            .filter(|item| item.key().eq_ignore_ascii_case(key.as_str()))
            .map(|item| item.key().to_owned())
            .collect();
        for k in existing {
            tag.remove(&k);
        }
        if values.is_empty() {
            continue;
        }
        let joined = values.join("\0");
        let item = ApeItem::new(key.as_str().to_owned(), ItemValue::Text(joined.clone())).map_err(
            |e| InvalidValue {
                key: key.clone().into(),
                value: joined,
                reason: e.to_string(),
            },
        )?;
        tag.insert(item);
    }
    Ok(())
}

// ---- ID3v2 -------------------------------------------------------------------------------

const UTF8: TextEncoding = TextEncoding::UTF8;

fn frame_id(id: &'static str) -> FrameId<'static> {
    FrameId::Valid(Cow::Borrowed(id))
}

/// Remove every entry belonging to `field`. Involved-people frames (`TIPL`) hold several
/// roles, so only the matching pairs are removed from them.
fn id3_remove(tag: &mut Id3v2Tag, field: Field) {
    tag.retain_mut(|frame| {
        if let Frame::KeyValue(f) = frame {
            let id = f.id().as_str().to_owned();
            let pairs: Vec<_> = f
                .key_value_pairs
                .iter()
                .filter(|(role, _)| Field::from_key(&format!("{id}:{role}")) != Some(field))
                .cloned()
                .collect();
            let keep = !pairs.is_empty();
            f.key_value_pairs = Cow::Owned(pairs);
            return keep;
        }
        raw::id3v2_frame(frame)
            .iter()
            .all(|e| e.field() != Some(field))
    });
}

pub(crate) fn id3v2(tag: &mut Id3v2Tag, edits: &TagEdits) -> Result<(), InvalidValue> {
    for (field, values) in edits.iter() {
        if matches!(field.spec().id3, Id3Key::Pair(..)) {
            continue; // written together below
        }
        id3_remove(tag, field);
        if values.is_empty() {
            continue;
        }
        let joined = values.join("\0");
        let frame = match field.spec().id3 {
            Id3Key::Text(id) => Frame::Text(TextInformationFrame::new(frame_id(id), UTF8, joined)),
            Id3Key::Txxx(desc) => Frame::UserText(ExtendedTextFrame::new(UTF8, desc, joined)),
            Id3Key::Date(id) => {
                // Validated as a PartialDate already, which lofty's timestamp accepts.
                let timestamp: Timestamp = values[0].parse().map_err(|_| InvalidValue {
                    key: field.into(),
                    value: values[0].clone(),
                    reason: "not a valid ID3v2 timestamp".to_owned(),
                })?;
                Frame::Timestamp(TimestampFrame::new(frame_id(id), UTF8, timestamp))
            }
            Id3Key::Tipl(role) => {
                id3_add_people(tag, role, values);
                continue;
            }
            Id3Key::Ufid => Frame::UniqueFileIdentifier(UniqueFileIdentifierFrame::new(
                MUSICBRAINZ_UFID_OWNER,
                values[0].clone().into_bytes(),
            )),
            Id3Key::Comment => Frame::Comment(CommentFrame::new(
                UTF8,
                UNKNOWN_LANGUAGE,
                "",
                values[0].clone(),
            )),
            Id3Key::Lyrics => Frame::UnsynchronizedText(UnsynchronizedTextFrame::new(
                UTF8,
                UNKNOWN_LANGUAGE,
                "",
                values[0].clone(),
            )),
            Id3Key::Url(id) => Frame::Url(UrlLinkFrame::new(frame_id(id), values[0].clone())),
            Id3Key::Pair(..) => unreachable!("skipped above"),
        };
        tag.insert(frame);
    }

    for (key, values) in edits.custom() {
        tag.retain(|frame| {
            !matches!(frame, Frame::UserText(f) if f.description.eq_ignore_ascii_case(key.as_str()))
        });
        if !values.is_empty() {
            let frame = ExtendedTextFrame::new(UTF8, key.as_str().to_owned(), values.join("\0"));
            tag.insert(Frame::UserText(frame));
        }
    }

    for (number, total) in NUMBER_PAIRS {
        let (Some(n), Some(t)) = (edits.get(number), edits.get(total)) else {
            continue; // edits are widened so both halves are present, or neither
        };
        let Id3Key::Pair(id, _) = number.spec().id3 else {
            unreachable!()
        };
        id3_remove(tag, number);
        id3_remove(tag, total);
        if let Some(value) = pair_text(n.first(), t.first()) {
            tag.insert(Frame::Text(TextInformationFrame::new(
                frame_id(id),
                UTF8,
                value,
            )));
        }
    }
    Ok(())
}

/// Add `(role, name)` pairs to the `TIPL` frame, creating it if needed.
fn id3_add_people(tag: &mut Id3v2Tag, role: &'static str, names: &[String]) {
    let new_pairs = names
        .iter()
        .map(|n| (Cow::Borrowed(role), Cow::Owned(n.clone())));
    let mut existing = None;
    tag.retain(|frame| {
        if let Frame::KeyValue(f) = frame
            && f.id().as_str() == "TIPL"
            && existing.is_none()
        {
            existing = Some(f.clone());
            return false;
        }
        true
    });
    let mut frame = existing.unwrap_or_else(|| KeyValueFrame::new(frame_id("TIPL"), UTF8, vec![]));
    let mut pairs = frame.key_value_pairs.into_owned();
    pairs.extend(new_pairs);
    frame.key_value_pairs = Cow::Owned(pairs);
    tag.insert(Frame::KeyValue(frame));
}

/// `n/t`, `n`, or `0/t` when only the total is known.
fn pair_text(number: Option<&String>, total: Option<&String>) -> Option<String> {
    match (number, total) {
        (Some(n), Some(t)) => Some(format!("{n}/{t}")),
        (Some(n), None) => Some(n.clone()),
        (None, Some(t)) => Some(format!("0/{t}")),
        (None, None) => None,
    }
}

/// Add a `TXXX` frame for an APE item that maps to no canonical field, so migrating an
/// MP3's APE tag into ID3v2 loses nothing. An existing frame with that description wins.
pub(crate) fn id3v2_keep_extra(tag: &mut Id3v2Tag, description: &str, values: &[String]) {
    if tag.get_user_text(description).is_none() {
        let frame = ExtendedTextFrame::new(UTF8, description.to_owned(), values.join("\0"));
        tag.insert(Frame::UserText(frame));
    }
}

// ---- MP4 ---------------------------------------------------------------------------------

fn mp4_remove(tag: &mut Ilst, field: Field) {
    tag.retain(|atom| raw::mp4_atom(atom).iter().all(|e| e.field() != Some(field)));
}

pub(crate) fn ilst(tag: &mut Ilst, edits: &TagEdits) -> Result<(), InvalidValue> {
    for (field, values) in edits.iter() {
        if matches!(field.spec().mp4, Mp4Key::Pair(..)) {
            continue;
        }
        mp4_remove(tag, field);
        if values.is_empty() {
            continue;
        }
        let atom = match field.spec().mp4 {
            Mp4Key::Text(fourcc) => text_atom(AtomIdent::Fourcc(fourcc), values),
            Mp4Key::Freeform(name) => text_atom(
                AtomIdent::Freeform {
                    mean: Cow::Borrowed(ITUNES_MEAN),
                    name: Cow::Borrowed(name),
                },
                values,
            ),
            Mp4Key::Flag(fourcc) => Some(Atom::new(
                AtomIdent::Fourcc(fourcc),
                AtomData::Bool(values[0] == "1"),
            )),
            Mp4Key::Int(fourcc) => {
                let number: u16 = values[0].trim().parse().map_err(|_| InvalidValue {
                    key: field.into(),
                    value: values[0].clone(),
                    reason: "MP4 stores this field as a number".to_owned(),
                })?;
                // iTunes writes `tmpo` as a 16-bit big-endian integer. Spelled out rather
                // than using AtomData::SignedInteger, which would shrink it to one byte.
                let data = if fourcc == *b"rtng" {
                    vec![u8::try_from(number).unwrap_or(u8::MAX)]
                } else {
                    number.to_be_bytes().to_vec()
                };
                Some(Atom::new(
                    AtomIdent::Fourcc(fourcc),
                    AtomData::Unknown {
                        code: DataType::BeSignedInteger,
                        data,
                    },
                ))
            }
            Mp4Key::Pair(..) => unreachable!("skipped above"),
        };
        if let Some(atom) = atom {
            tag.insert(atom);
        }
    }

    for (number, total) in NUMBER_PAIRS {
        let (Some(n), Some(t)) = (edits.get(number), edits.get(total)) else {
            continue;
        };
        let Mp4Key::Pair(fourcc, Part::Number) = number.spec().mp4 else {
            unreachable!()
        };
        mp4_remove(tag, number);
        mp4_remove(tag, total);
        let parse = |field: Field, v: Option<&String>| -> Result<u16, InvalidValue> {
            v.map_or(Ok(0), |s| {
                s.parse().map_err(|_| InvalidValue {
                    key: field.into(),
                    value: s.clone(),
                    reason: "MP4 stores track and disc numbers up to 65535".to_owned(),
                })
            })
        };
        let (n, t) = (parse(number, n.first())?, parse(total, t.first())?);
        if n == 0 && t == 0 {
            continue;
        }
        let [n_hi, n_lo] = n.to_be_bytes();
        let [t_hi, t_lo] = t.to_be_bytes();
        let mut data = vec![0, 0, n_hi, n_lo, t_hi, t_lo];
        if fourcc == *b"trkn" {
            data.extend([0, 0]); // iTunes pads trkn to 8 bytes
        }
        tag.insert(Atom::new(
            AtomIdent::Fourcc(fourcc),
            AtomData::Unknown {
                code: DataType::Reserved,
                data,
            },
        ));
    }
    for (key, values) in edits.custom() {
        tag.retain(|atom| {
            !matches!(atom.ident(), AtomIdent::Freeform { mean, name }
                if mean == ITUNES_MEAN && name.eq_ignore_ascii_case(key.as_str()))
        });
        let ident = AtomIdent::Freeform {
            mean: Cow::Borrowed(ITUNES_MEAN),
            name: Cow::Owned(key.as_str().to_owned()),
        };
        if let Some(atom) = text_atom(ident, values) {
            tag.insert(atom);
        }
    }
    Ok(())
}

fn text_atom(ident: AtomIdent<'static>, values: &[String]) -> Option<Atom<'static>> {
    Atom::from_collection(ident, values.iter().cloned().map(AtomData::UTF8).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::raw::to_tags;

    #[test]
    fn id3_edit_replaces_legacy_aliases_and_keeps_other_frames() {
        let mut tag = Id3v2Tag::new();
        tag.insert(Frame::UserText(ExtendedTextFrame::new(
            UTF8,
            "Album Artists",
            "Old",
        )));
        tag.insert(Frame::UserText(ExtendedTextFrame::new(
            UTF8, "CUSTOM", "keep me",
        )));
        let edits = TagEdits::new()
            .set(Field::AlbumArtists, ["A", "B"])
            .validated()
            .unwrap();
        id3v2(&mut tag, &edits).unwrap();

        let (tags, unmapped) = to_tags(raw::id3v2(&tag));
        assert_eq!(tags.get(Field::AlbumArtists), ["A", "B"]);
        assert_eq!(tag.get_user_text("Album Artists"), None);
        assert!(unmapped.contains(&("TXXX:CUSTOM".to_owned(), "keep me".to_owned())));
    }

    #[test]
    fn id3_people_roles_are_edited_independently() {
        let mut tag = Id3v2Tag::new();
        let edits = TagEdits::new()
            .set(Field::Producer, ["P"])
            .set(Field::Engineer, ["E1", "E2"])
            .validated()
            .unwrap();
        id3v2(&mut tag, &edits).unwrap();
        let edits = TagEdits::new().remove(Field::Producer).validated().unwrap();
        id3v2(&mut tag, &edits).unwrap();

        let (tags, _) = to_tags(raw::id3v2(&tag));
        assert!(!tags.contains(Field::Producer));
        assert_eq!(tags.get(Field::Engineer), ["E1", "E2"]);
    }

    #[test]
    fn id3_number_pairs_combine() {
        let mut tag = Id3v2Tag::new();
        let edits = TagEdits::new()
            .set(Field::Track, ["3"])
            .set(Field::TrackTotal, ["12"])
            .validated()
            .unwrap();
        id3v2(&mut tag, &edits).unwrap();
        assert_eq!(tag.get_text(&frame_id("TRCK")), Some("3/12"));
    }

    #[test]
    fn vorbis_edit_removes_every_alias() {
        let mut tag = VorbisComments::new();
        tag.push("DATE".into(), "2001".into());
        tag.push("year".into(), "1999".into());
        tag.push("Comment".into(), "keep".into());
        let edits = TagEdits::new()
            .set(Field::Date, ["2002-05"])
            .validated()
            .unwrap();
        vorbis(&mut tag, &edits);

        let (tags, _) = to_tags(raw::vorbis(&tag));
        assert_eq!(tags.get(Field::Date), ["2002-05"]);
        assert_eq!(tags.get(Field::Comment), ["keep"]);
    }

    #[test]
    fn mp4_pairs_and_freeform() {
        let mut tag = Ilst::new();
        let edits = TagEdits::new()
            .set(Field::Disc, ["1"])
            .set(Field::DiscTotal, ["2"])
            .set(Field::Artists, ["A", "B"])
            .set(Field::Bpm, ["128"])
            .validated()
            .unwrap();
        ilst(&mut tag, &edits).unwrap();
        let (mut tags, _) = to_tags(raw::ilst(&tag));
        tags.split_number_pairs();
        assert_eq!(tags.number(Field::Disc), Some(1));
        assert_eq!(tags.number(Field::DiscTotal), Some(2));
        assert_eq!(tags.get(Field::Artists), ["A", "B"]);
        assert_eq!(tags.number(Field::Bpm), Some(128));
    }
}
