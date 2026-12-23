//! Matching local files to a MusicBrainz release and proposing tags from it.
//!
//! [`query_for`] turns an album's tracks into a release search; [`match_release`] pairs
//! the files with a looked-up release's tracks and proposes Picard's tags for each pair as
//! a [`Changeset`] (every proposal marked [`Source::MusicBrainz`]). Nothing here touches
//! the network or the disk: the changeset still goes through preview and apply.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use tagger_core::Field;
use tagger_core::changeset::{Changeset, Source};
use tagger_core::library::Track;

use crate::musicbrainz::{ArtistCredit, Medium, Release, ReleaseQuery, Track as ReleaseTrack};

/// MusicBrainz's "Various Artists": Picard marks albums credited to it as compilations.
const VARIOUS_ARTISTS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

/// What [`match_release`] found.
#[derive(Debug, Clone)]
pub struct ReleaseMatch {
    /// Proposed tags for every paired file, all from [`Source::MusicBrainz`]. Proposals
    /// that match what a file already holds drop out at preview.
    pub changeset: Changeset,
    /// The files paired with a release track, in release order.
    pub pairs: Vec<Pair>,
    /// Local files that no release track was paired with, in path order.
    pub unmatched_files: Vec<PathBuf>,
    /// Release tracks with no file, as `disc-position title` (`2-05 Title`).
    pub unmatched_tracks: Vec<String>,
}

/// One file paired with one release track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    /// The file.
    pub path: PathBuf,
    /// The disc (medium) number, from 1.
    pub disc: u32,
    /// The position on that disc, from 1.
    pub position: u32,
    /// The release track's title.
    pub title: String,
}

/// A release search for an album's tracks: the album title, the album artist (else the
/// first track artist), the number of tracks, and the barcode and catalogue number when
/// tagged. Each value is the first one found among the tracks.
#[must_use]
pub fn query_for(tracks: &[&Track]) -> ReleaseQuery {
    let first = |field: Field| {
        tracks
            .iter()
            .find_map(|t| t.tags.tags.first(field).filter(|v| !v.trim().is_empty()))
            .map(str::to_owned)
    };
    ReleaseQuery {
        title: first(Field::Album),
        artist: first(Field::AlbumArtist).or_else(|| first(Field::Artist)),
        tracks: u32::try_from(tracks.len()).ok().filter(|&n| n > 0),
        barcode: first(Field::Barcode),
        catalog_number: first(Field::CatalogNumber),
    }
}

/// Pair `tracks` with `release`'s tracks and propose tags for each pair.
///
/// Files pair by their disc and track numbers. A file without a disc number counts as
/// disc 1 when the release has a single medium; on a multi-disc release it stays
/// unpaired, since its track number alone is ambiguous. When no file has a track number
/// and there are exactly as many files as release tracks, they pair in path order. A
/// release track is never paired with two files: the second (in path order) stays
/// unpaired.
///
/// `release` should come from a lookup ([`crate::musicbrainz::MusicBrainz::release`]);
/// search results carry no tracks, so nothing would pair.
#[must_use]
pub fn match_release(release: &Release, tracks: &[&Track]) -> ReleaseMatch {
    let mut files: Vec<&Track> = tracks.to_vec();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);

    // Release tracks keyed by (disc, position), in release order.
    let mut slots: BTreeMap<(u32, u32), (&Medium, &ReleaseTrack)> = BTreeMap::new();
    for (index, medium) in release.media.iter().enumerate() {
        let disc = disc_number(index, medium);
        for track in &medium.tracks {
            slots
                .entry((disc, track.position))
                .or_insert((medium, track));
        }
    }

    let mut paired: BTreeMap<(u32, u32), &Track> = BTreeMap::new();
    let mut unmatched_files = Vec::new();
    let numbered = files
        .iter()
        .any(|f| f.tags.tags.number(Field::Track).is_some());
    if numbered {
        let single_medium = release.media.len() == 1;
        for file in &files {
            let tags = &file.tags.tags;
            let disc = tags.number(Field::Disc).or(single_medium.then_some(1));
            let key = disc.zip(tags.number(Field::Track));
            match key {
                Some(key) if slots.contains_key(&key) && !paired.contains_key(&key) => {
                    paired.insert(key, file);
                }
                _ => unmatched_files.push(file.path.clone()),
            }
        }
    } else if files.len() == slots.len() {
        paired = slots.keys().copied().zip(files.iter().copied()).collect();
    } else {
        unmatched_files = files.iter().map(|f| f.path.clone()).collect();
    }

    let album = AlbumTags::of(release);
    let mut changeset = Changeset::new();
    let mut pairs = Vec::new();
    let mut unmatched_tracks = Vec::new();
    for (&(disc, position), &(medium, track)) in &slots {
        let Some(file) = paired.get(&(disc, position)) else {
            unmatched_tracks.push(format!("{disc}-{position:02} {}", track.title));
            continue;
        };
        propose(&mut changeset, file, &album, medium, disc, track);
        pairs.push(Pair {
            path: file.path.clone(),
            disc,
            position,
            title: track.title.clone(),
        });
    }

    ReleaseMatch {
        changeset,
        pairs,
        unmatched_files,
        unmatched_tracks,
    }
}

/// A medium's disc number. Lookups number media from 1; fall back to the order given.
fn disc_number(index: usize, medium: &Medium) -> u32 {
    if medium.position > 0 {
        medium.position
    } else {
        u32::try_from(index + 1).unwrap_or(u32::MAX)
    }
}

/// The tags every track of a release shares.
struct AlbumTags {
    values: Vec<(Field, Vec<String>)>,
}

impl AlbumTags {
    fn of(release: &Release) -> Self {
        let mut values = Vec::new();
        let mut put = |field: Field, v: Vec<String>| {
            if !v.is_empty() {
                values.push((field, v));
            }
        };
        let one = |v: Option<&String>| v.cloned().into_iter().collect::<Vec<_>>();

        put(Field::Album, vec![release.title.clone()]);
        let credit = &release.artist_credit;
        if !credit.is_empty() {
            put(Field::AlbumArtist, vec![credit.display()]);
            put(Field::AlbumArtistSort, vec![sort_display(credit)]);
            put(Field::AlbumArtists, credited_names(credit));
            put(Field::AlbumArtistsSort, sort_names(credit));
            put(Field::MusicBrainzAlbumArtistId, artist_ids(credit));
            if artist_ids(credit) == [VARIOUS_ARTISTS] {
                put(Field::Compilation, vec!["1".to_owned()]);
            }
        }
        put(Field::Date, one(release.date.as_ref()));
        put(Field::ReleaseCountry, one(release.country.as_ref()));
        put(Field::Barcode, one(release.barcode.as_ref()));
        put(
            Field::ReleaseStatus,
            one(release.status.as_ref())
                .into_iter()
                .map(|s| s.to_lowercase())
                .collect(),
        );
        put(Field::MusicBrainzAlbumId, vec![release.id.to_string()]);
        if let Some(group) = &release.release_group {
            put(Field::MusicBrainzReleaseGroupId, vec![group.id.to_string()]);
            put(Field::OriginalDate, one(group.first_release_date.as_ref()));
            let types = group
                .primary_type
                .iter()
                .chain(&group.secondary_types)
                .map(|t| t.to_lowercase())
                .collect();
            put(Field::ReleaseType, types);
        }
        if let Some(text) = &release.text_representation {
            put(Field::Script, one(text.script.as_ref()));
        }
        let labels = release.label_info.iter();
        put(
            Field::RecordLabel,
            distinct(
                labels
                    .clone()
                    .filter_map(|l| l.label.as_ref().map(|l| &l.name)),
            ),
        );
        put(
            Field::CatalogNumber,
            distinct(labels.filter_map(|l| l.catalog_number.as_ref())),
        );
        put(Field::DiscTotal, vec![release.media.len().to_string()]);
        Self { values }
    }
}

fn propose(
    changeset: &mut Changeset,
    file: &Track,
    album: &AlbumTags,
    medium: &Medium,
    disc: u32,
    track: &ReleaseTrack,
) {
    let mut put = |field: Field, values: Vec<String>| {
        if !values.is_empty() {
            changeset.set(&file.path, field, values, Source::MusicBrainz);
        }
    };
    for (field, values) in &album.values {
        put(*field, values.clone());
    }

    put(Field::Title, vec![track.title.clone()]);
    let credit = if track.artist_credit.is_empty() {
        &track.recording.artist_credit
    } else {
        &track.artist_credit
    };
    if !credit.is_empty() {
        put(Field::Artist, vec![credit.display()]);
        put(Field::ArtistSort, vec![sort_display(credit)]);
        put(Field::Artists, credited_names(credit));
        put(Field::ArtistsSort, sort_names(credit));
        put(Field::MusicBrainzArtistId, artist_ids(credit));
    }
    put(Field::Track, vec![track.position.to_string()]);
    let total = if medium.track_count > 0 {
        medium.track_count as usize
    } else {
        medium.tracks.len()
    };
    put(Field::TrackTotal, vec![total.to_string()]);
    put(Field::Disc, vec![disc.to_string()]);
    put(Field::DiscSubtitle, medium.title.iter().cloned().collect());
    put(Field::Media, medium.format.iter().cloned().collect());
    put(Field::Isrc, distinct(track.recording.isrcs.iter()));
    put(
        Field::MusicBrainzRecordingId,
        vec![track.recording.id.to_string()],
    );
    put(Field::MusicBrainzTrackId, vec![track.id.to_string()]);
}

/// The names as credited on this release, in order.
fn credited_names(credit: &ArtistCredit) -> Vec<String> {
    credit.0.iter().map(|c| c.name.clone()).collect()
}

/// Each artist's sort name (their name when MusicBrainz has none).
fn sort_names(credit: &ArtistCredit) -> Vec<String> {
    credit.artists().map(sort_name).collect()
}

/// The credit with each name in its sort form, as Picard writes `artistsort`:
/// "Simon, Paul & Garfunkel, Art".
fn sort_display(credit: &ArtistCredit) -> String {
    credit.0.iter().fold(String::new(), |mut out, c| {
        out.push_str(&sort_name(&c.artist));
        out.push_str(&c.joinphrase);
        out
    })
}

fn sort_name(artist: &crate::musicbrainz::Artist) -> String {
    if artist.sort_name.is_empty() {
        artist.name.clone()
    } else {
        artist.sort_name.clone()
    }
}

fn artist_ids(credit: &ArtistCredit) -> Vec<String> {
    credit.artists().map(|a| a.id.to_string()).collect()
}

/// The values once each, in first-seen order.
fn distinct<'a>(values: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    values
        .filter(|v| seen.insert(v.as_str()))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tagger_core::TagSet;
    use tagger_core::library::Stamp;
    use tagger_core::store::{AudioFormat, FileTags};

    use super::*;

    fn fixture() -> Release {
        let path = format!(
            "{}/tests/fixtures/release-lookup.json",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    /// The fixture split into two discs of five tracks.
    fn two_discs() -> Release {
        let mut release = fixture();
        let mut first = release.media.remove(0);
        let mut second = first.clone();
        second.tracks = first.tracks.split_off(5);
        for (i, track) in second.tracks.iter_mut().enumerate() {
            track.position = u32::try_from(i + 1).unwrap();
        }
        first.track_count = 5;
        second.track_count = 5;
        second.position = 2;
        second.title = Some("Bonus".to_owned());
        release.media = vec![first, second];
        release
    }

    fn track(path: &str, fields: &[(Field, &str)]) -> Track {
        let mut tags = TagSet::new();
        for (field, value) in fields {
            tags.set(*field, [*value]);
        }
        Track {
            path: PathBuf::from(path),
            stamp: Stamp {
                modified: None,
                size: 0,
            },
            tags: FileTags {
                format: AudioFormat::Flac,
                containers: Vec::new(),
                source: None,
                tags,
                unmapped: Vec::new(),
                pictures: Vec::new(),
                partial: false,
            },
        }
    }

    fn numbered(path: &str, disc: Option<u32>, n: u32) -> Track {
        let n = n.to_string();
        let d = disc.map(|d| d.to_string());
        let mut fields = vec![(Field::Track, n.as_str())];
        if let Some(d) = &d {
            fields.push((Field::Disc, d.as_str()));
        }
        track(path, &fields)
    }

    fn proposed(m: &ReleaseMatch, path: &str, field: Field) -> Vec<String> {
        m.changeset
            .edits(Path::new(path))
            .and_then(|e| e.get(field).map(<[String]>::to_vec))
            .unwrap_or_default()
    }

    #[test]
    fn single_medium_pairs_without_disc_numbers() {
        let release = fixture();
        let files: Vec<Track> = (1..=10)
            .map(|n| numbered(&format!("/a/{n:02}.flac"), None, n))
            .collect();
        let refs: Vec<&Track> = files.iter().collect();
        let m = match_release(&release, &refs);

        assert_eq!(m.pairs.len(), 10);
        assert!(m.unmatched_files.is_empty() && m.unmatched_tracks.is_empty());
        assert_eq!(m.pairs[0].title, "Hells Bells");
        let p = "/a/01.flac";
        assert_eq!(proposed(&m, p, Field::Title), ["Hells Bells"]);
        assert_eq!(proposed(&m, p, Field::Album), ["Back in Black"]);
        assert_eq!(proposed(&m, p, Field::AlbumArtist), ["AC/DC"]);
        assert_eq!(proposed(&m, p, Field::Track), ["1"]);
        assert_eq!(proposed(&m, p, Field::TrackTotal), ["10"]);
        assert_eq!(proposed(&m, p, Field::Disc), ["1"]);
        assert_eq!(proposed(&m, p, Field::DiscTotal), ["1"]);
        assert_eq!(proposed(&m, p, Field::Date), ["2003-02-18"]);
        assert_eq!(proposed(&m, p, Field::OriginalDate), ["1980-07-25"]);
        assert_eq!(proposed(&m, p, Field::ReleaseType), ["album"]);
        assert_eq!(proposed(&m, p, Field::ReleaseStatus), ["official"]);
        assert_eq!(proposed(&m, p, Field::Media), ["CD"]);
        assert_eq!(
            proposed(&m, p, Field::RecordLabel),
            ["Albert Productions", "Epic"]
        );
        assert_eq!(proposed(&m, p, Field::CatalogNumber), ["EK 80207"]);
        assert_eq!(proposed(&m, p, Field::Isrc), ["AUAP08000041"]);
        assert!(
            proposed(&m, p, Field::DiscSubtitle).is_empty(),
            "no disc title"
        );
        assert!(proposed(&m, p, Field::Compilation).is_empty());
    }

    #[test]
    fn mbids_map_as_picard_does() {
        let release = fixture();
        let file = numbered("/a/01.flac", Some(1), 1);
        let m = match_release(&release, &[&file]);
        let p = "/a/01.flac";
        // Recording ID → MUSICBRAINZ_TRACKID; release track ID → MUSICBRAINZ_RELEASETRACKID.
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzRecordingId),
            ["c7c25302-69ab-4a9d-b967-23cbc6793854"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzTrackId),
            ["1342ecee-79f1-3477-adcd-9ab5ff7a6a4c"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzAlbumId),
            ["83ff6988-2f79-40b9-82d5-437f2a5da5f3"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzReleaseGroupId),
            ["d3bc1a64-7561-3787-b680-0003aa50f8f1"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzArtistId),
            ["66c662b6-6e2f-4930-8610-912e24c63ed1"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzAlbumArtistId),
            ["66c662b6-6e2f-4930-8610-912e24c63ed1"]
        );
        // The one file pairs; the other nine release tracks are listed.
        assert_eq!(m.unmatched_tracks.len(), 9);
        assert_eq!(m.unmatched_tracks[0], "1-02 Shoot to Thrill");
    }

    #[test]
    fn multi_value_artists_and_sort_forms() {
        let mut release = fixture();
        let credit: ArtistCredit = serde_json::from_str(
            r#"[
                {"name": "Simon", "joinphrase": " & ",
                 "artist": {"id": "05517043-ff78-4988-9c22-88c68588ebb9", "name": "Paul Simon",
                            "sort-name": "Simon, Paul"}},
                {"name": "Garfunkel", "joinphrase": "",
                 "artist": {"id": "5d02f264-e225-41ff-83f7-d9b1f0b1874a", "name": "Art Garfunkel",
                            "sort-name": "Garfunkel, Art"}}
            ]"#,
        )
        .unwrap();
        release.media[0].tracks[0].artist_credit = credit;
        let file = numbered("/a/01.flac", None, 1);
        let m = match_release(&release, &[&file]);
        let p = "/a/01.flac";
        assert_eq!(proposed(&m, p, Field::Artist), ["Simon & Garfunkel"]);
        assert_eq!(proposed(&m, p, Field::Artists), ["Simon", "Garfunkel"]);
        assert_eq!(
            proposed(&m, p, Field::ArtistSort),
            ["Simon, Paul & Garfunkel, Art"]
        );
        assert_eq!(
            proposed(&m, p, Field::ArtistsSort),
            ["Simon, Paul", "Garfunkel, Art"]
        );
        assert_eq!(
            proposed(&m, p, Field::MusicBrainzArtistId),
            [
                "05517043-ff78-4988-9c22-88c68588ebb9",
                "5d02f264-e225-41ff-83f7-d9b1f0b1874a"
            ]
        );
        // The album credit stays the release's.
        assert_eq!(proposed(&m, p, Field::AlbumArtist), ["AC/DC"]);
    }

    #[test]
    #[allow(clippy::many_single_char_names)]
    fn two_discs_pair_by_disc_and_track() {
        let release = two_discs();
        let a = numbered("/a/1-01.flac", Some(1), 1);
        let b = numbered("/a/2-01.flac", Some(2), 1);
        let c = numbered("/a/2-05.flac", Some(2), 5);
        // Ambiguous on a two-disc release: no disc number.
        let d = numbered("/a/x-03.flac", None, 3);
        // No such track.
        let e = numbered("/a/2-09.flac", Some(2), 9);
        let m = match_release(&release, &[&e, &d, &c, &b, &a]);

        let got: Vec<(u32, u32, &str)> = m
            .pairs
            .iter()
            .map(|p| (p.disc, p.position, p.path.to_str().unwrap()))
            .collect();
        assert_eq!(
            got,
            [
                (1, 1, "/a/1-01.flac"),
                (2, 1, "/a/2-01.flac"),
                (2, 5, "/a/2-05.flac")
            ]
        );
        assert_eq!(
            m.unmatched_files,
            [PathBuf::from("/a/2-09.flac"), PathBuf::from("/a/x-03.flac")]
        );
        assert_eq!(m.unmatched_tracks.len(), 7);
        assert!(
            m.unmatched_tracks
                .contains(&"2-02 You Shook Me All Night Long".to_owned())
        );

        let p = "/a/2-01.flac";
        assert_eq!(proposed(&m, p, Field::Title), ["Back in Black"]);
        assert_eq!(proposed(&m, p, Field::Disc), ["2"]);
        assert_eq!(proposed(&m, p, Field::DiscTotal), ["2"]);
        assert_eq!(proposed(&m, p, Field::TrackTotal), ["5"]);
        assert_eq!(proposed(&m, p, Field::DiscSubtitle), ["Bonus"]);
        assert_eq!(m.changeset.file_count(), 3);
    }

    #[test]
    fn a_track_pairs_with_one_file_only() {
        let release = fixture();
        let a = numbered("/a/01.flac", None, 1);
        let b = numbered("/a/01 copy.flac", None, 1);
        let m = match_release(&release, &[&a, &b]);
        assert_eq!(m.pairs.len(), 1);
        assert_eq!(m.pairs[0].path, PathBuf::from("/a/01 copy.flac"));
        assert_eq!(m.unmatched_files, [PathBuf::from("/a/01.flac")]);
    }

    #[test]
    fn unnumbered_files_pair_in_path_order_when_counts_agree() {
        let release = fixture();
        let files: Vec<Track> = (0..10)
            .map(|n| track(&format!("/a/{}.flac", char::from(b'a' + n)), &[]))
            .collect();
        let refs: Vec<&Track> = files.iter().rev().collect();
        let m = match_release(&release, &refs);
        assert_eq!(m.pairs.len(), 10);
        assert_eq!(m.pairs[0].path, PathBuf::from("/a/a.flac"));
        assert_eq!(m.pairs[0].title, "Hells Bells");
        assert_eq!(m.pairs[9].path, PathBuf::from("/a/j.flac"));

        // One file short: nothing pairs.
        let m = match_release(&release, &refs[1..]);
        assert!(m.pairs.is_empty());
        assert_eq!(m.unmatched_files.len(), 9);
        assert_eq!(m.unmatched_tracks.len(), 10);
        assert!(m.changeset.is_empty());
    }

    #[test]
    fn various_artists_is_a_compilation() {
        let mut release = fixture();
        release.artist_credit = serde_json::from_str(&format!(
            r#"[{{"name": "Various Artists", "joinphrase": "",
                 "artist": {{"id": "{VARIOUS_ARTISTS}", "name": "Various Artists",
                            "sort-name": "Various Artists"}}}}]"#
        ))
        .unwrap();
        let file = numbered("/a/01.flac", None, 1);
        let m = match_release(&release, &[&file]);
        assert_eq!(proposed(&m, "/a/01.flac", Field::Compilation), ["1"]);
    }

    #[test]
    fn query_from_album_tags() {
        let a = track(
            "/a/01.flac",
            &[(Field::Artist, "AC/DC"), (Field::Barcode, "696998020726")],
        );
        let b = track(
            "/a/02.flac",
            &[(Field::Album, "Back in Black"), (Field::Artist, "Other")],
        );
        let q = query_for(&[&a, &b]);
        assert_eq!(q.title.as_deref(), Some("Back in Black"));
        assert_eq!(q.artist.as_deref(), Some("AC/DC"), "no album artist");
        assert_eq!(q.tracks, Some(2));
        assert_eq!(q.barcode.as_deref(), Some("696998020726"));
        assert_eq!(q.catalog_number, None);

        let c = track(
            "/a/03.flac",
            &[(Field::AlbumArtist, "AC/DC"), (Field::Artist, "x")],
        );
        assert_eq!(query_for(&[&b, &c]).artist.as_deref(), Some("AC/DC"));
        assert!(query_for(&[]).is_empty());
    }
}
