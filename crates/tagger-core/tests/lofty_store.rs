//! Round-trip tests of `LoftyStore` against real (silent, generated) files of every format.
//! Regenerate the fixtures with `tests/fixtures/generate.sh`.

mod common;

use std::fs;
use std::path::Path;

use common::{Scratch, png};
use lofty::ape::{ApeItem, ApeTag};
use lofty::config::WriteOptions;
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use lofty::id3::v2::{
    BinaryFrame, ExtendedTextFrame, Frame, FrameId, Id3v2Tag, TextInformationFrame,
};
use lofty::iff::wav::RiffInfoList;
use lofty::mp4::{AtomIdent, Mp4File};
use lofty::mpeg::MpegFile;
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::picture::{Picture, PictureInformation, PictureType};
use lofty::tag::{ItemValue, TagExt};
use lofty::{TextEncoding, config::ParseOptions};
use tagger_core::store::{
    AudioFormat, Container, LoftyStore, TagError, TagStore, Unsupported, WriteNote,
};
use tagger_core::{CustomKey, Field, PictureInfo, PictureKind, TagEdits};

type Image = tagger_core::Picture;

/// A 1×1 transparent PNG.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

const RELEASE: &str = "5b11f4ce-a62d-471e-81fc-a69a8278c7da";
const RECORDING: &str = "8f3471b5-7e6a-48da-86a9-c1c07a0f47ae";
const ARTIST_A: &str = "0383dadf-2a4e-4d10-a46a-e9e041da8eb3";
const ARTIST_B: &str = "a74b1b7f-71a5-4011-9441-d0b5e4122711";

const FIXTURES: &[(&str, AudioFormat)] = &[
    ("silence.mp3", AudioFormat::Mpeg),
    ("silence.flac", AudioFormat::Flac),
    ("silence.ogg", AudioFormat::Vorbis),
    ("silence.opus", AudioFormat::Opus),
    ("silence.spx", AudioFormat::Speex),
    ("silence.m4a", AudioFormat::Mp4),
    ("silence.wav", AudioFormat::Wav),
    ("silence.aiff", AudioFormat::Aiff),
    ("silence.wv", AudioFormat::WavPack),
];

/// A Navidrome-style tag set touching every kind of field and every native key shape.
fn full_edit() -> TagEdits {
    TagEdits::new()
        .set(Field::Title, ["Song (feat. B)"])
        .set(Field::Artist, ["A feat. B"])
        .set(Field::Artists, ["A", "B"])
        .set(Field::AlbumArtist, ["A"])
        .set(Field::AlbumArtists, ["A"])
        .set(Field::Album, ["Album"])
        .set(Field::AlbumVersion, ["Deluxe"])
        .set(Field::Genre, ["Rock", "Shoegaze"])
        .set(Field::Track, ["3"])
        .set(Field::TrackTotal, ["12"])
        .set(Field::Disc, ["1"])
        .set(Field::DiscTotal, ["2"])
        .set(Field::Date, ["1999-05-01"])
        .set(Field::ReleaseDate, ["2001-02-03"])
        .set(Field::OriginalDate, ["2000"])
        .set(Field::Compilation, ["1"])
        .set(Field::Bpm, ["120"])
        .set(Field::Comment, ["Comment"])
        .set(Field::Lyrics, ["First line\nSecond line"])
        .set(Field::Producer, ["P"])
        .set(Field::Composer, ["C1", "C2"])
        .set(Field::ReleaseType, ["album", "live"])
        .set(Field::MusicBrainzAlbumId, [RELEASE])
        .set(Field::MusicBrainzRecordingId, [RECORDING])
        .set(Field::MusicBrainzArtistId, [ARTIST_A, ARTIST_B])
        .set(Field::Website, ["https://example.org/"])
}

#[test]
fn every_format_round_trips_the_full_tag_set() {
    let store = LoftyStore::new();
    let edits = full_edit();
    for &(fixture, format) in FIXTURES {
        let scratch = Scratch::copy_of(fixture);
        let before = store
            .read(&scratch.file)
            .unwrap_or_else(|e| panic!("{fixture}: {e}"));
        assert_eq!(before.format, format, "{fixture}");
        assert!(
            before.tags.is_empty(),
            "{fixture} should start untagged: {before:?}"
        );

        store
            .write(&scratch.file, &edits)
            .unwrap_or_else(|e| panic!("{fixture}: {e}"));
        let after = store.read(&scratch.file).unwrap();
        for (field, expected) in edits.iter() {
            assert_eq!(after.tags.get(field), expected, "{fixture}: {field}");
        }
        // Entries we don't model (ffmpeg's Vorbis `encoder` comment, say) are kept as-is.
        assert_eq!(after.unmapped, before.unmapped, "{fixture}");
    }
}

/// Lyrics are a `USLT` frame in MP3. A Vorbis `DESCRIPTION` is a custom tag (as in Picard),
/// not a second comment, so editing the comment leaves it alone.
#[test]
fn lyrics_and_description() {
    let mp3 = Scratch::copy_of("silence.mp3");
    LoftyStore
        .write(
            &mp3.file,
            &TagEdits::new().set(Field::Lyrics, ["La la\nla"]),
        )
        .unwrap();
    let mut reader = fs::File::open(&mp3.file).unwrap();
    let id3 = MpegFile::read_from(&mut reader, ParseOptions::new())
        .unwrap()
        .id3v2()
        .cloned()
        .unwrap();
    let lyrics: Vec<_> = id3.unsync_text().map(|f| f.content.to_string()).collect();
    assert_eq!(lyrics, ["La la\nla"]);

    let flac = Scratch::copy_of("silence.flac");
    let mut reader = fs::File::open(&flac.file).unwrap();
    let mut file = FlacFile::read_from(&mut reader, ParseOptions::new()).unwrap();
    drop(reader);
    let mut comments = VorbisComments::default();
    comments.push("COMMENT".into(), "old comment".into());
    comments.push("DESCRIPTION".into(), "EAC, secure mode".into());
    comments.push("UNSYNCEDLYRICS".into(), "Old lyrics".into());
    file.set_vorbis_comments(comments);
    file.save_to_path(&flac.file, WriteOptions::default())
        .unwrap();

    let before = LoftyStore.read(&flac.file).unwrap();
    assert_eq!(before.tags.get(Field::Comment), ["old comment"]);
    assert_eq!(
        before.tags.get(Field::Lyrics),
        ["Old lyrics"],
        "UNSYNCEDLYRICS is an alias"
    );
    LoftyStore
        .write(
            &flac.file,
            &TagEdits::new().set(Field::Comment, ["new comment"]),
        )
        .unwrap();
    let after = LoftyStore.read(&flac.file).unwrap();
    assert_eq!(after.tags.get(Field::Comment), ["new comment"]);
    assert!(
        after
            .unmapped
            .contains(&("DESCRIPTION".to_owned(), "EAC, secure mode".to_owned()))
    );
}

/// Custom tags land in each format's custom slot, replace any existing spelling of the key,
/// and can be removed.
#[test]
fn custom_tags_round_trip_in_every_format() {
    let key = CustomKey::new("RIP DATE").unwrap();
    for &(fixture, _) in FIXTURES {
        let scratch = Scratch::copy_of(fixture);
        LoftyStore
            .write(
                &scratch.file,
                &TagEdits::new().set_custom(CustomKey::new("rip date").unwrap(), ["2019"]),
            )
            .unwrap_or_else(|e| panic!("{fixture}: {e}"));
        LoftyStore
            .write(
                &scratch.file,
                &TagEdits::new().set_custom(key.clone(), ["2020", "2021"]),
            )
            .unwrap();
        let read = LoftyStore.read(&scratch.file).unwrap();
        assert_eq!(
            read.custom().get(&key),
            Some(&vec!["2020".to_owned(), "2021".to_owned()]),
            "{fixture}: replaced, whatever the case: {:?}",
            read.unmapped
        );
        LoftyStore
            .write(
                &scratch.file,
                &TagEdits::new().set_custom(key.clone(), Vec::<String>::new()),
            )
            .unwrap();
        assert!(
            !LoftyStore
                .read(&scratch.file)
                .unwrap()
                .custom()
                .contains_key(&key),
            "{fixture}: removed"
        );
    }
}

/// A front cover written with a field edit, then a back cover added, then the front cover
/// removed: each step leaves the rest alone, in every format.
#[test]
fn pictures_round_trip_in_every_format() {
    let front = Image::from_image("", png(600, 600, 3000)).unwrap();
    let back = Image::from_image("Back", png(500, 500, 2000)).unwrap();
    let (front_kind, back_kind) = (PictureKind::FrontCover, PictureKind::BackCover);
    for &(fixture, format) in FIXTURES {
        let scratch = Scratch::copy_of(fixture);
        let f = &scratch.file;
        LoftyStore
            .write(
                f,
                &TagEdits::new()
                    .set(Field::Album, ["A"])
                    .set_pictures(front_kind, vec![front.clone()]),
            )
            .unwrap_or_else(|e| panic!("{fixture}: {e}"));
        assert_eq!(
            LoftyStore.read_pictures(f).unwrap(),
            [(front_kind, front.clone())],
            "{fixture}"
        );
        let listed = LoftyStore.read(f).unwrap();
        assert_eq!(listed.tags.get(Field::Album), ["A"], "{fixture}");
        assert_eq!(
            listed.pictures,
            [PictureInfo {
                kind: front_kind,
                mime: "image/png".into(),
                description: String::new(),
                size: front.data().len() as u64,
                dimensions: Some((600, 600)),
            }],
            "{fixture}: listed with the image's header only"
        );

        let add_back = TagEdits::new().set_pictures(back_kind, vec![back.clone()]);
        if format == AudioFormat::Mp4 {
            assert!(
                matches!(
                    LoftyStore.write(f, &add_back),
                    Err(TagError::Unsupported {
                        reason: Unsupported::Pictures { .. },
                        ..
                    })
                ),
                "MP4 has no back covers"
            );
        } else {
            LoftyStore.write(f, &add_back).unwrap();
            let mut pictures = LoftyStore.read_pictures(f).unwrap();
            pictures.sort_by_key(|(kind, _)| *kind);
            assert_eq!(
                pictures,
                [(front_kind, front.clone()), (back_kind, back.clone())],
                "{fixture}"
            );
        }

        LoftyStore
            .write(f, &TagEdits::new().set_pictures(front_kind, vec![]))
            .unwrap();
        let left: Vec<PictureKind> = LoftyStore
            .read_pictures(f)
            .unwrap()
            .into_iter()
            .map(|(kind, _)| kind)
            .collect();
        let expected: &[PictureKind] = if format == AudioFormat::Mp4 {
            &[]
        } else {
            &[back_kind]
        };
        assert_eq!(left, expected, "{fixture}");
        assert_eq!(LoftyStore.read(f).unwrap().tags.get(Field::Album), ["A"]);
    }
}

/// ID3v2 allows one picture per description, across kinds; a repeat gets a counter, as
/// Picard does, so mutagen-based tools see both.
#[test]
fn id3_picture_descriptions_are_made_unique() {
    let scratch = Scratch::copy_of("silence.mp3");
    let front = Image::from_image("", png(10, 10, 100)).unwrap();
    let back = Image::from_image("", png(20, 20, 100)).unwrap();
    LoftyStore
        .write(
            &scratch.file,
            &TagEdits::new().set_pictures(PictureKind::FrontCover, vec![front]),
        )
        .unwrap();
    LoftyStore
        .write(
            &scratch.file,
            &TagEdits::new().set_pictures(PictureKind::BackCover, vec![back]),
        )
        .unwrap();
    let descriptions: Vec<String> = LoftyStore
        .read_pictures(&scratch.file)
        .unwrap()
        .iter()
        .map(|(_, p)| p.description().to_owned())
        .collect();
    assert_eq!(descriptions, ["", "(1)"]);
}

#[test]
fn ape_holds_one_picture_per_kind() {
    let scratch = Scratch::copy_of("silence.wv");
    let two = vec![
        Image::from_image("", png(10, 10, 10)).unwrap(),
        Image::from_image("", png(20, 20, 10)).unwrap(),
    ];
    assert!(matches!(
        LoftyStore.write(
            &scratch.file,
            &TagEdits::new().set_pictures(PictureKind::FrontCover, two)
        ),
        Err(TagError::Unsupported { .. })
    ));
}

#[test]
fn custom_tag_names_are_checked() {
    assert!(CustomKey::new("QBZ:TID").is_ok());
    for bad in [
        "",
        "X",
        "A=B",
        "caf\u{e9}",
        "ARTIST",
        "musicbrainz_albumid",
        "Album Artist",
    ] {
        assert!(CustomKey::new(bad).is_err(), "{bad:?}");
    }
    assert_eq!(
        CustomKey::new("Encoder").unwrap(),
        CustomKey::new("ENCODER").unwrap()
    );
}

#[test]
fn removing_fields_and_editing_half_a_pair() {
    let store = LoftyStore::new();
    for &(fixture, _) in FIXTURES {
        let scratch = Scratch::copy_of(fixture);
        store.write(&scratch.file, &full_edit()).unwrap();
        let edits = TagEdits::new()
            .remove(Field::Comment)
            .remove(Field::Artists)
            .set(Field::TrackTotal, ["13"]);
        store.write(&scratch.file, &edits).unwrap();

        let tags = store.read(&scratch.file).unwrap().tags;
        assert!(!tags.contains(Field::Comment), "{fixture}");
        assert!(!tags.contains(Field::Artists), "{fixture}");
        assert_eq!(tags.number(Field::Track), Some(3), "{fixture}: number kept");
        assert_eq!(tags.number(Field::TrackTotal), Some(13), "{fixture}");
        assert_eq!(
            tags.first(Field::Album),
            Some("Album"),
            "{fixture}: untouched field"
        );
    }
}

#[test]
fn mp3_is_written_as_id3v24_with_picard_frames() {
    let scratch = Scratch::copy_of("silence.mp3");
    LoftyStore.write(&scratch.file, &full_edit()).unwrap();

    let read = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(read.containers, vec![Container::Id3v2 { version: 4 }]);

    let mut reader = fs::File::open(&scratch.file).unwrap();
    let mp3 = MpegFile::read_from(&mut reader, ParseOptions::new()).unwrap();
    let id3 = mp3.id3v2().unwrap();
    let text = |id: &'static str| id3.get_text(&FrameId::Valid(id.into())).map(str::to_owned);
    assert_eq!(text("TRCK").as_deref(), Some("3/12"));
    assert_eq!(text("TPOS").as_deref(), Some("1/2"));
    assert_eq!(id3.get_user_text("ARTISTS"), Some("A\0B"));
    assert_eq!(id3.get_user_text("MusicBrainz Album Id"), Some(RELEASE));
    assert!(mp3.ape().is_none() && mp3.id3v1().is_none());
}

#[test]
fn mp4_dates_use_the_day_atom_and_a_releasedate_freeform() {
    let scratch = Scratch::copy_of("silence.m4a");
    let edits = TagEdits::new()
        .set(Field::Date, ["1999"])
        .set(Field::ReleaseDate, ["2001-02-03"]);
    LoftyStore.write(&scratch.file, &edits).unwrap();

    let mut reader = fs::File::open(&scratch.file).unwrap();
    let mp4 = Mp4File::read_from(&mut reader, ParseOptions::new()).unwrap();
    let ilst = mp4.ilst().unwrap();
    assert!(ilst.get(&AtomIdent::Fourcc(*b"\xa9day")).is_some());
    let freeform = AtomIdent::Freeform {
        mean: "com.apple.iTunes".into(),
        name: "RELEASEDATE".into(),
    };
    assert!(ilst.get(&freeform).is_some());
}

#[test]
fn unmodelled_frames_and_pictures_survive_a_write() {
    // MP3: a picture, a private binary frame and a custom TXXX.
    let scratch = Scratch::copy_of("silence.mp3");
    let mut tag = Id3v2Tag::new();
    tag.insert_picture(cover());
    tag.insert(Frame::Binary(BinaryFrame::new(
        FrameId::Valid("GEOB".into()),
        vec![1, 2, 3],
    )));
    tag.insert(Frame::UserText(ExtendedTextFrame::new(
        TextEncoding::UTF8,
        "CUSTOM",
        "keep",
    )));
    tag.save_to_path(&scratch.file, WriteOptions::default())
        .unwrap();

    LoftyStore
        .write(&scratch.file, &TagEdits::new().set(Field::Title, ["New"]))
        .unwrap();

    let mut reader = fs::File::open(&scratch.file).unwrap();
    let mp3 = MpegFile::read_from(&mut reader, ParseOptions::new()).unwrap();
    let id3 = mp3.id3v2().unwrap();
    assert_eq!(
        id3.iter()
            .filter(|f| matches!(f, Frame::Picture(_)))
            .count(),
        1
    );
    assert!(id3.get(&FrameId::Valid("GEOB".into())).is_some());
    assert_eq!(id3.get_user_text("CUSTOM"), Some("keep"));
    let read = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(read.tags.first(Field::Title), Some("New"));
    assert!(
        read.unmapped
            .contains(&("TXXX:CUSTOM".to_owned(), "keep".to_owned()))
    );

    // FLAC: pictures live in their own metadata blocks, which saving a bare Vorbis comment
    // block would delete.
    let scratch = Scratch::copy_of("silence.flac");
    let mut reader = fs::File::open(&scratch.file).unwrap();
    let mut flac = FlacFile::read_from(&mut reader, ParseOptions::new()).unwrap();
    drop(reader);
    let picture = cover();
    let info = PictureInformation::from_picture(&picture).unwrap();
    flac.insert_picture(picture, Some(info)).unwrap();
    flac.save_to_path(&scratch.file, WriteOptions::default())
        .unwrap();

    LoftyStore
        .write(&scratch.file, &TagEdits::new().set(Field::Title, ["New"]))
        .unwrap();

    let mut reader = fs::File::open(&scratch.file).unwrap();
    let flac = FlacFile::read_from(&mut reader, ParseOptions::new()).unwrap();
    assert_eq!(flac.pictures().len(), 1);
}

fn cover() -> Picture {
    let mut picture = Picture::from_reader(&mut &PNG[..]).unwrap();
    picture.set_pic_type(PictureType::CoverFront);
    picture
}

#[test]
fn mp3_ape_tag_is_folded_into_id3v2_and_removed() {
    let scratch = Scratch::copy_of("silence.mp3");
    let mut id3 = Id3v2Tag::new();
    id3.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        "From ID3",
    )));
    id3.save_to_path(&scratch.file, WriteOptions::new().use_id3v23(true))
        .unwrap();
    let mut ape = ApeTag::new();
    for (key, value) in [
        ("Title", "From APE"),
        ("Album", "APE album"),
        ("Year", "1998"),
        ("Odd", "x"),
    ] {
        ape.insert(ApeItem::new(key.into(), ItemValue::Text(value.into())).unwrap());
    }
    ape.save_to_path(&scratch.file, WriteOptions::default())
        .unwrap();

    let before = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(
        before.containers,
        vec![Container::Id3v2 { version: 3 }, Container::Ape]
    );
    assert_eq!(
        before.tags.first(Field::Title),
        Some("From ID3"),
        "ID3v2 wins over APE"
    );
    assert_eq!(before.source, Some(Container::Id3v2 { version: 3 }));
    assert_eq!(
        before.tags.first(Field::Album),
        None,
        "TagLib doesn't read the APE tag while ID3v2 has frames"
    );

    let outcome = LoftyStore
        .write(&scratch.file, &TagEdits::new().set(Field::Genre, ["Jazz"]))
        .unwrap();
    assert_eq!(
        outcome.notes,
        vec![WriteNote::ApeMigrated {
            fields: 2,
            extra: 1
        }]
    );

    let after = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(after.containers, vec![Container::Id3v2 { version: 4 }]);
    assert_eq!(after.tags.first(Field::Title), Some("From ID3"));
    assert_eq!(after.tags.first(Field::Album), Some("APE album"));
    assert_eq!(after.tags.first(Field::Date), Some("1998"));
    assert_eq!(after.tags.first(Field::Genre), Some("Jazz"));
    assert!(
        after
            .unmapped
            .contains(&("TXXX:Odd".to_owned(), "x".to_owned()))
    );
}

#[test]
fn invalid_edits_leave_the_file_untouched() {
    let scratch = Scratch::copy_of("silence.flac");
    let original = fs::read(&scratch.file).unwrap();
    let edits = TagEdits::new()
        .set(Field::Title, ["Fine"])
        .set(Field::ReleaseDate, ["sometime"]);
    assert!(matches!(
        LoftyStore.write(&scratch.file, &edits),
        Err(TagError::InvalidValue(_))
    ));
    assert_eq!(fs::read(&scratch.file).unwrap(), original);
}

#[test]
fn damaged_and_unsupported_files_are_typed_errors() {
    let mut flac = b"fLaC".to_vec();
    flac.extend([0xFF; 64]);
    let damaged = Scratch::with_bytes("damaged.flac", &flac);
    let result = LoftyStore.read(&damaged.file);
    assert!(
        matches!(result, Err(TagError::Corrupt { .. })),
        "{result:?}"
    );

    let mut asf = vec![
        0x30, 0x26, 0xB2, 0x75, 0x8E, 0x66, 0xCF, 0x11, 0xA6, 0xD9, 0x00, 0xAA, 0x00, 0x62, 0xCE,
        0x6C,
    ];
    asf.extend([0; 64]);
    let wma = Scratch::with_bytes("song.wma", &asf);
    assert!(matches!(
        LoftyStore.read(&wma.file),
        Err(TagError::Unsupported {
            reason: Unsupported::Wma,
            ..
        })
    ));

    let text = Scratch::with_bytes("notes.mp3", b"definitely not audio\n");
    assert!(matches!(
        LoftyStore.read(&text.file),
        Err(TagError::Unsupported {
            reason: Unsupported::UnknownFormat,
            ..
        })
    ));

    let missing = Path::new("/nonexistent/tagger-core/missing.flac");
    assert!(matches!(LoftyStore.read(missing), Err(TagError::Io { .. })));
}

fn title_frame(title: &str) -> Frame<'static> {
    Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TIT2".into()),
        TextEncoding::UTF8,
        title.to_owned(),
    ))
}

/// A FLAC file whose Vorbis comment block is empty and whose tags sit in a prepended ID3v2
/// tag, as some old rippers wrote them. TagLib reads the ID3v2 tag in that case.
#[test]
fn flac_tagged_only_in_id3v2_is_carried_into_vorbis_comments() {
    let cleared = Scratch::copy_of("silence.flac");
    let mut flac = FlacFile::read_from(
        &mut fs::File::open(&cleared.file).unwrap(),
        ParseOptions::new(),
    )
    .unwrap();
    flac.set_vorbis_comments(VorbisComments::default());
    flac.save_to_path(&cleared.file, WriteOptions::default())
        .unwrap();

    let mut id3 = Id3v2Tag::new();
    id3.insert(title_frame("From ID3"));
    id3.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TRCK".into()),
        TextEncoding::UTF8,
        "abc",
    )));
    let mut bytes = Vec::new();
    id3.dump_to(&mut bytes, WriteOptions::default()).unwrap();
    bytes.extend(fs::read(&cleared.file).unwrap());
    let scratch = Scratch::with_bytes("id3.flac", &bytes);

    let before = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(before.source, Some(Container::Id3v2 { version: 4 }));
    assert_eq!(before.tags.first(Field::Title), Some("From ID3"));

    let outcome = LoftyStore
        .write(&scratch.file, &TagEdits::new().set(Field::Album, ["Album"]))
        .unwrap();
    assert_eq!(
        outcome.notes,
        vec![WriteNote::CarriedOver {
            from: Container::Id3v2 { version: 4 },
            fields: 1,
            skipped: 1,
        }],
        "the title is carried; the non-numeric track is left in ID3v2"
    );

    let after = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(after.source, Some(Container::VorbisComments));
    assert!(
        after.containers.contains(&Container::Id3v2 { version: 4 }),
        "the old tag stays in the file, now unread"
    );
    assert_eq!(after.tags.first(Field::Title), Some("From ID3"));
    assert_eq!(after.tags.first(Field::Album), Some("Album"));
}

#[test]
fn wav_riff_info_is_read_only_without_id3v2() {
    let scratch = Scratch::copy_of("silence.wav");
    let mut info = RiffInfoList::new();
    info.insert("INAM".into(), "Info title".into());
    info.insert("IART".into(), "Info artist".into());
    info.save_to_path(&scratch.file, WriteOptions::default())
        .unwrap();

    let before = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(before.source, Some(Container::RiffInfo));
    assert_eq!(before.tags.first(Field::Artist), Some("Info artist"));

    let outcome = LoftyStore
        .write(&scratch.file, &TagEdits::new().set(Field::Title, ["New"]))
        .unwrap();
    assert_eq!(
        outcome.notes,
        vec![WriteNote::CarriedOver {
            from: Container::RiffInfo,
            fields: 1,
            skipped: 0,
        }]
    );
    let after = LoftyStore.read(&scratch.file).unwrap();
    assert_eq!(after.source, Some(Container::Id3v2 { version: 4 }));
    assert_eq!(
        after.containers,
        vec![Container::Id3v2 { version: 4 }, Container::RiffInfo]
    );
    assert_eq!(after.tags.first(Field::Title), Some("New"));
    assert_eq!(after.tags.first(Field::Artist), Some("Info artist"));

    // Once ID3v2 holds anything, even just a picture, TagLib ignores RIFF INFO entirely.
    let pic_only = Scratch::copy_of("silence.wav");
    info.save_to_path(&pic_only.file, WriteOptions::default())
        .unwrap();
    let mut id3 = Id3v2Tag::new();
    id3.insert_picture(
        Picture::unchecked(vec![0xFF, 0xD8, 0xFF])
            .mime_type(lofty::picture::MimeType::Jpeg)
            .pic_type(PictureType::CoverFront)
            .build(),
    );
    id3.save_to_path(&pic_only.file, WriteOptions::default())
        .unwrap();
    let read = LoftyStore.read(&pic_only.file).unwrap();
    assert_eq!(read.source, Some(Container::Id3v2 { version: 4 }));
    assert!(read.tags.is_empty(), "Navidrome sees no tags in this file");
}

/// One malformed date frame makes lofty's default mode reject the whole file. We still
/// read the rest, flag the file, and refuse to write rather than drop the frame.
#[test]
fn a_malformed_id3v2_date_gives_a_partial_read_and_no_write() {
    let scratch = Scratch::copy_of("silence.wav");
    let mut id3 = Id3v2Tag::new();
    id3.insert(title_frame("Title"));
    id3.insert(Frame::Text(TextInformationFrame::new(
        FrameId::Valid("TDRC".into()),
        TextEncoding::UTF8,
        "unknown",
    )));
    id3.save_to_path(&scratch.file, WriteOptions::default())
        .unwrap();
    let original = fs::read(&scratch.file).unwrap();

    let read = LoftyStore.read(&scratch.file).unwrap();
    assert!(read.partial);
    assert_eq!(read.tags.first(Field::Title), Some("Title"));

    let result = LoftyStore.write(&scratch.file, &TagEdits::new().set(Field::Album, ["A"]));
    assert!(
        matches!(result, Err(TagError::Corrupt { .. })),
        "{result:?}"
    );
    assert_eq!(fs::read(&scratch.file).unwrap(), original);
}
