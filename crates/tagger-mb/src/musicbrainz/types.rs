//! MusicBrainz web service responses, as JSON (`fmt=json`).
//!
//! Only what tagging needs is kept; other fields are ignored. MusicBrainz sends empty
//! strings for some unset text (a release with no disambiguation has `""`), which these
//! types turn into `None`, so "unset" has one spelling.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};
use tagger_core::Mbid;

/// A page of release search results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseSearch {
    /// How many releases match in all.
    pub count: u32,
    /// Where this page starts.
    pub offset: u32,
    /// This page, best match first. Search results carry no tracks.
    pub releases: Vec<Release>,
}

/// A release: one particular issue of an album, single or compilation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Release {
    /// The release MBID.
    pub id: Mbid,
    /// The release title.
    pub title: String,
    /// Distinguishes releases with the same title, such as "deluxe edition".
    #[serde(default, deserialize_with = "non_empty")]
    pub disambiguation: Option<String>,
    /// "Official", "Promotion", "Bootleg" or "Pseudo-Release".
    #[serde(default, deserialize_with = "non_empty")]
    pub status: Option<String>,
    /// "Jewel Case", "Digipak" and so on.
    #[serde(default, deserialize_with = "non_empty")]
    pub packaging: Option<String>,
    /// The release date: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    #[serde(default, deserialize_with = "non_empty")]
    pub date: Option<String>,
    /// The release country, as an ISO 3166-1 code, or `XW` for worldwide.
    #[serde(default, deserialize_with = "non_empty")]
    pub country: Option<String>,
    /// The barcode (UPC or EAN).
    #[serde(default, deserialize_with = "non_empty")]
    pub barcode: Option<String>,
    /// Language and script of the track list.
    #[serde(default)]
    pub text_representation: Option<TextRepresentation>,
    /// Who the release is credited to.
    #[serde(default)]
    pub artist_credit: ArtistCredit,
    /// The release group this release belongs to.
    #[serde(default)]
    pub release_group: Option<ReleaseGroup>,
    /// Labels and catalogue numbers.
    #[serde(default)]
    pub label_info: Vec<LabelInfo>,
    /// Discs (or other media) in order. In search results, without tracks.
    #[serde(default)]
    pub media: Vec<Medium>,
    /// Search results only: how well this release matches the query, 0 to 100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<u8>,
    /// Search results only: the number of tracks over all media.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_count: Option<u32>,
}

/// The language and script a release's titles are written in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextRepresentation {
    /// ISO 639-3 language code, such as `eng`.
    #[serde(default, deserialize_with = "non_empty")]
    pub language: Option<String>,
    /// ISO 15924 script code, such as `Latn`.
    #[serde(default, deserialize_with = "non_empty")]
    pub script: Option<String>,
}

/// A release group: every release of one album, single or EP.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ReleaseGroup {
    /// The release group MBID.
    pub id: Mbid,
    /// The title.
    pub title: String,
    /// "Album", "Single", "EP", "Broadcast" or "Other".
    #[serde(default, deserialize_with = "non_empty")]
    pub primary_type: Option<String>,
    /// "Compilation", "Live", "Soundtrack" and so on.
    #[serde(default)]
    pub secondary_types: Vec<String>,
    /// The date of the group's earliest release: the original release date.
    #[serde(default, deserialize_with = "non_empty")]
    pub first_release_date: Option<String>,
    /// Distinguishes release groups with the same title.
    #[serde(default, deserialize_with = "non_empty")]
    pub disambiguation: Option<String>,
    /// Who the release group is credited to.
    #[serde(default)]
    pub artist_credit: ArtistCredit,
}

/// One label a release came out on, with its catalogue number there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct LabelInfo {
    /// The catalogue number.
    #[serde(default, deserialize_with = "non_empty")]
    pub catalog_number: Option<String>,
    /// The label, when known.
    #[serde(default)]
    pub label: Option<Label>,
}

/// A record label.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Label {
    /// The label MBID.
    pub id: Mbid,
    /// The label's name.
    pub name: String,
}

/// One disc, or other medium, of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Medium {
    /// The disc number, from 1. Missing (0) in search results.
    #[serde(default)]
    pub position: u32,
    /// The disc's own title, if it has one.
    #[serde(default, deserialize_with = "non_empty")]
    pub title: Option<String>,
    /// "CD", "Digital Media", "12\" Vinyl" and so on.
    #[serde(default, deserialize_with = "non_empty")]
    pub format: Option<String>,
    /// How many tracks the medium has.
    #[serde(default)]
    pub track_count: u32,
    /// The tracks, in order. Empty in search results.
    #[serde(default)]
    pub tracks: Vec<Track>,
}

/// A track: a recording as it appears at one position on one medium.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Track {
    /// The track MBID (Picard's `releasetrackid`).
    pub id: Mbid,
    /// The track number as printed, such as `1` or `A1`.
    pub number: String,
    /// The position on the medium, from 1.
    pub position: u32,
    /// The title as credited on this release.
    pub title: String,
    /// The length in milliseconds.
    #[serde(default)]
    pub length: Option<u64>,
    /// The artists as credited on this release.
    #[serde(default)]
    pub artist_credit: ArtistCredit,
    /// The recording this track is.
    pub recording: Recording,
}

impl Track {
    /// The track's length, falling back to its recording's.
    #[must_use]
    pub fn duration(&self) -> Option<Duration> {
        self.length
            .or(self.recording.length)
            .map(Duration::from_millis)
    }
}

/// A recording: one performance, which may appear on many releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Recording {
    /// The recording MBID (Picard's `musicbrainz_trackid`).
    pub id: Mbid,
    /// The recording's own title.
    pub title: String,
    /// The length in milliseconds.
    #[serde(default)]
    pub length: Option<u64>,
    /// Distinguishes recordings with the same title, such as "live" or "demo".
    #[serde(default, deserialize_with = "non_empty")]
    pub disambiguation: Option<String>,
    /// ISRCs (with `inc=isrcs`).
    #[serde(default)]
    pub isrcs: Vec<String>,
    /// The recording's artists.
    #[serde(default)]
    pub artist_credit: ArtistCredit,
    /// The date of its earliest release.
    #[serde(default, deserialize_with = "non_empty")]
    pub first_release_date: Option<String>,
    /// Whether it's a video.
    #[serde(default)]
    pub video: bool,
}

/// An artist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Artist {
    /// The artist MBID.
    pub id: Mbid,
    /// The artist's name.
    pub name: String,
    /// The name for sorting, such as "Beatles, The".
    #[serde(default)]
    pub sort_name: String,
    /// Distinguishes artists with the same name.
    #[serde(default, deserialize_with = "non_empty")]
    pub disambiguation: Option<String>,
    /// "Person", "Group", "Orchestra" and so on.
    #[serde(default, rename = "type", deserialize_with = "non_empty")]
    pub kind: Option<String>,
    /// Where the artist is from, as an ISO 3166-1 code.
    #[serde(default, deserialize_with = "non_empty")]
    pub country: Option<String>,
}

/// An artist credit: the artists a release, track or recording is credited to, as
/// printed, such as "Simon & Garfunkel" or "Daft Punk feat. Pharrell Williams".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ArtistCredit(pub Vec<CreditedArtist>);

impl ArtistCredit {
    /// The credit as printed: each name with its join phrase.
    #[must_use]
    pub fn display(&self) -> String {
        self.0
            .iter()
            .flat_map(|c| [c.name.as_str(), c.joinphrase.as_str()])
            .collect()
    }

    /// The artists credited, in order.
    pub fn artists(&self) -> impl Iterator<Item = &Artist> {
        self.0.iter().map(|c| &c.artist)
    }

    /// Whether nobody is credited.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One artist within a credit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditedArtist {
    /// The name as credited here, which may differ from the artist's own name.
    pub name: String,
    /// What follows the name, such as " & " or " feat. ". Empty after the last.
    #[serde(default)]
    pub joinphrase: String,
    /// The artist.
    pub artist: Artist,
}

/// `""` and `null` both become `None`.
fn non_empty<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.filter(|s| !s.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn release_lookup() {
        let release: Release = serde_json::from_str(&fixture("release-lookup.json")).unwrap();
        assert_eq!(release.id.as_str(), "83ff6988-2f79-40b9-82d5-437f2a5da5f3");
        assert_eq!(release.title, "Back in Black");
        assert_eq!(release.disambiguation, None, "\"\" is unset");
        assert_eq!(release.status.as_deref(), Some("Official"));
        assert_eq!(release.barcode.as_deref(), Some("696998020726"));
        assert_eq!(release.artist_credit.display(), "AC/DC");
        assert_eq!(
            release
                .text_representation
                .as_ref()
                .unwrap()
                .script
                .as_deref(),
            Some("Latn")
        );

        let group = release.release_group.as_ref().unwrap();
        assert_eq!(group.primary_type.as_deref(), Some("Album"));
        assert!(group.secondary_types.is_empty());
        assert_eq!(group.first_release_date.as_deref(), Some("1980-07-25"));

        assert_eq!(release.label_info.len(), 2);
        assert_eq!(
            release.label_info[0].catalog_number.as_deref(),
            Some("EK 80207")
        );

        assert_eq!(release.media.len(), 1);
        let disc = &release.media[0];
        assert_eq!((disc.position, disc.track_count), (1, 10));
        assert_eq!(disc.format.as_deref(), Some("CD"));
        assert_eq!(disc.tracks.len(), 10);
        let first = &disc.tracks[0];
        assert_eq!((first.number.as_str(), first.position), ("1", 1));
        assert_eq!(first.title, "Hells Bells");
        assert_eq!(first.duration(), Some(Duration::from_millis(311_866)));
        assert_eq!(first.recording.isrcs, ["AUAP08000041"]);
        assert_eq!(
            first
                .recording
                .artist_credit
                .artists()
                .next()
                .unwrap()
                .kind
                .as_deref(),
            Some("Group")
        );
        assert_eq!(release.score, None);
    }

    #[test]
    fn release_search() {
        let search: ReleaseSearch = serde_json::from_str(&fixture("release-search.json")).unwrap();
        assert_eq!(search.count, 229);
        assert_eq!(search.releases.len(), 3);
        let best = &search.releases[0];
        assert_eq!(best.score, Some(100));
        assert_eq!(best.track_count, Some(10));
        assert!(best.media[0].tracks.is_empty());
        assert_eq!(
            best.media[0].position, 0,
            "search results don't number media"
        );
    }

    #[test]
    fn credits_join_and_nulls_are_unset() {
        let credit: ArtistCredit = serde_json::from_str(
            r#"[
                {"name": "Daft Punk", "joinphrase": " feat. ",
                 "artist": {"id": "056e4f3e-d505-4dad-8ec1-d04f521cbb56", "name": "Daft Punk",
                            "sort-name": "Daft Punk", "disambiguation": null}},
                {"name": "Pharrell", "joinphrase": "",
                 "artist": {"id": "149e6720-4e4a-41a4-afca-6d29083fc091",
                            "name": "Pharrell Williams", "sort-name": "Williams, Pharrell"}}
            ]"#,
        )
        .unwrap();
        assert_eq!(credit.display(), "Daft Punk feat. Pharrell");
        let names: Vec<&str> = credit.artists().map(|a| a.sort_name.as_str()).collect();
        assert_eq!(names, ["Daft Punk", "Williams, Pharrell"]);
        assert_eq!(credit.0[0].artist.disambiguation, None);
    }
}
