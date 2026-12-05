//! Canonical tag fields, using the standard names and keys MusicBrainz Picard uses (and
//! that the original Tagger writes too), so files work in any player or server.
//!
//! Each [`Field`] carries:
//!
//! - its name and the case-insensitive keys it's read from. Beyond Picard's keys, these
//!   include common variants, largely taken from Navidrome's `resources/mappings.yaml`
//!   (navidrome/navidrome commit `4ce90c0cf455`, 2026-12-05);
//! - the single native key we write for each tag format (ID3v2, MP4, Vorbis comments and
//!   APEv2): Picard's key.
//!
//! Tag types Navidrome treats as `pair` (lyrics, performer) are not modelled yet. They
//! arrive with the lyrics work. Until then they are preserved untouched on write, like any
//! other unmodelled frame.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

/// How a field's values are interpreted and validated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// Free text, normally a single value.
    Text,
    /// Free text that is meant to hold several values (artists, genres, roles).
    Multi,
    /// A positive integer (track, disc, BPM).
    Number,
    /// A boolean flag, stored as `1` / `0`.
    Flag,
    /// A [`PartialDate`](crate::PartialDate): `YYYY`, `YYYY-MM` or `YYYY-MM-DD`.
    Date,
    /// A single MusicBrainz identifier.
    Mbid,
    /// Several MusicBrainz identifiers (one per credited artist).
    MultiMbid,
}

/// Which half of a combined `number/total` frame a field occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    Number,
    Total,
}

/// Where a field is written in an ID3v2 tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Id3Key {
    /// A standard text frame such as `TIT2`. Multiple values are NUL-separated (ID3v2.4).
    Text(&'static str),
    /// A `TXXX` user text frame with this description.
    Txxx(&'static str),
    /// A timestamp frame (`TDRC`, `TDRL`, `TDOR`).
    Date(&'static str),
    /// An involved-people entry (`TIPL`) with this role.
    Tipl(&'static str),
    /// The MusicBrainz `UFID` frame (owner `http://musicbrainz.org`).
    Ufid,
    /// A `COMM` frame with an empty description.
    Comment,
    /// A `USLT` (unsynchronised lyrics) frame with an empty description.
    Lyrics,
    /// A URL link frame such as `WOAR`.
    Url(&'static str),
    /// One half of a `number/total` text frame (`TRCK`, `TPOS`).
    Pair(&'static str, Part),
}

/// Where a field is written in an MP4 `ilst`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mp4Key {
    /// A text atom such as `©nam`.
    Text([u8; 4]),
    /// A freeform `----:com.apple.iTunes:<name>` atom.
    Freeform(&'static str),
    /// One half of a binary `number/total` atom (`trkn`, `disk`).
    Pair([u8; 4], Part),
    /// A boolean atom (`cpil`).
    Flag([u8; 4]),
    /// An integer atom (`tmpo`, `rtng`).
    Int([u8; 4]),
}

/// The freeform atom namespace used by iTunes, Picard and Navidrome.
pub(crate) const ITUNES_MEAN: &str = "com.apple.iTunes";
/// The `UFID` owner MusicBrainz recording IDs are stored under.
pub(crate) const MUSICBRAINZ_UFID_OWNER: &str = "http://musicbrainz.org";

#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) name: &'static str,
    pub(crate) kind: FieldKind,
    pub(crate) album_level: bool,
    pub(crate) id3: Id3Key,
    pub(crate) mp4: Mp4Key,
    pub(crate) vorbis: &'static str,
    pub(crate) aliases: &'static [&'static str],
}

macro_rules! fields {
    ($(
        $(#[$doc:meta])*
        $variant:ident = $name:literal, $kind:ident, $level:ident,
            id3: $id3:expr, mp4: $mp4:expr, vorbis: $vorbis:literal,
            aliases: [$($alias:literal),* $(,)?];
    )*) => {
        /// A canonical tag field.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        #[non_exhaustive]
        pub enum Field {
            $($(#[$doc])* $variant,)*
        }

        impl Field {
            /// Every field, in declaration order.
            pub const ALL: &'static [Field] = &[$(Field::$variant,)*];
        }

        static SPECS: &[Spec] = &[$(
            Spec {
                name: $name,
                kind: FieldKind::$kind,
                album_level: fields!(@level $level),
                id3: { use Id3Key::*; $id3 },
                mp4: { use Mp4Key::*; $mp4 },
                vorbis: $vorbis,
                aliases: &[$($alias),*],
            },
        )*];
    };
    (@level album) => { true };
    (@level track) => { false };
}

fields! {
    // ---- Titles and artists --------------------------------------------------------------
    /// Track title.
    Title = "title", Text, track,
        id3: Text("TIT2"), mp4: Text(*b"\xa9nam"), vorbis: "TITLE",
        aliases: ["tit2", "title", "©nam", "inam"];
    /// Sort form of the title.
    TitleSort = "titlesort", Text, track,
        id3: Text("TSOT"), mp4: Text(*b"sonm"), vorbis: "TITLESORT",
        aliases: ["tsot", "titlesort", "sonm", "wm/titlesortorder"];
    /// Track artist as credited, for display (singular).
    Artist = "artist", Text, track,
        id3: Text("TPE1"), mp4: Text(*b"\xa9ART"), vorbis: "ARTIST",
        aliases: ["tpe1", "artist", "©art", "author", "iart"];
    /// Sort form of the display artist.
    ArtistSort = "artistsort", Text, track,
        id3: Text("TSOP"), mp4: Text(*b"soar"), vorbis: "ARTISTSORT",
        aliases: ["tsop", "artistsort", "soar", "wm/artistsortorder"];
    /// Individual track artists (multi-valued), used by Navidrome to link artists.
    Artists = "artists", Multi, track,
        id3: Txxx("ARTISTS"), mp4: Freeform("ARTISTS"), vorbis: "ARTISTS",
        aliases: ["txxx:artists", "artists", "----:com.apple.itunes:artists", "wm/artists"];
    /// Sort forms of the individual track artists.
    ArtistsSort = "artistssort", Multi, track,
        id3: Txxx("ARTISTSSORT"), mp4: Freeform("ARTISTSSORT"), vorbis: "ARTISTSSORT",
        aliases: ["artistssort"];

    // ---- Roles ---------------------------------------------------------------------------
    /// Arranger(s).
    Arranger = "arranger", Multi, track,
        id3: Tipl("arranger"), mp4: Freeform("ARRANGER"), vorbis: "ARRANGER",
        aliases: ["tipl:arranger", "ipls:arranger", "arranger"];
    /// Composer(s). Navidrome also reads `WRITER` into this field.
    Composer = "composer", Multi, track,
        id3: Text("TCOM"), mp4: Text(*b"\xa9wrt"), vorbis: "COMPOSER",
        aliases: ["tcom", "composer", "©wrt", "wm/composer", "imus", "writer", "txxx:writer",
                  "iwri"];
    /// Sort form of the composer.
    ComposerSort = "composersort", Text, track,
        id3: Text("TSOC"), mp4: Text(*b"soco"), vorbis: "COMPOSERSORT",
        aliases: ["tsoc", "txxx:composersort", "composersort", "soco",
                  "wm/composersortorder"];
    /// Lyricist(s).
    Lyricist = "lyricist", Multi, track,
        id3: Text("TEXT"), mp4: Freeform("LYRICIST"), vorbis: "LYRICIST",
        aliases: ["text", "lyricist", "----:com.apple.itunes:lyricist", "wm/writer"];
    /// Sort form of the lyricist.
    LyricistSort = "lyricistsort", Text, track,
        id3: Txxx("LYRICISTSORT"), mp4: Freeform("LYRICISTSORT"), vorbis: "LYRICISTSORT",
        aliases: ["lyricistsort"];
    /// Conductor(s).
    Conductor = "conductor", Multi, track,
        id3: Text("TPE3"), mp4: Freeform("CONDUCTOR"), vorbis: "CONDUCTOR",
        aliases: ["tpe3", "conductor", "----:com.apple.itunes:conductor", "wm/conductor"];
    /// Director(s).
    Director = "director", Multi, track,
        id3: Txxx("DIRECTOR"), mp4: Text(*b"\xa9dir"), vorbis: "DIRECTOR",
        aliases: ["txxx:director", "director", "©dir", "wm/director"];
    /// DJ mixer(s).
    DjMixer = "djmixer", Multi, track,
        id3: Tipl("DJ-mix"), mp4: Freeform("DJMIXER"), vorbis: "DJMIXER",
        aliases: ["tipl:dj-mix", "ipls:dj-mix", "djmixer", "----:com.apple.itunes:djmixer",
                  "wm/djmixer"];
    /// Mix engineer(s).
    Mixer = "mixer", Multi, track,
        id3: Tipl("mix"), mp4: Freeform("MIXER"), vorbis: "MIXER",
        aliases: ["tipl:mix", "ipls:mix", "mixer", "----:com.apple.itunes:mixer", "wm/mixer"];
    /// Engineer(s).
    Engineer = "engineer", Multi, track,
        id3: Tipl("engineer"), mp4: Freeform("ENGINEER"), vorbis: "ENGINEER",
        aliases: ["tipl:engineer", "ipls:engineer", "engineer",
                  "----:com.apple.itunes:engineer", "wm/engineer", "ieng"];
    /// Producer(s).
    Producer = "producer", Multi, track,
        id3: Tipl("producer"), mp4: Freeform("PRODUCER"), vorbis: "PRODUCER",
        aliases: ["tipl:producer", "ipls:producer", "producer",
                  "----:com.apple.itunes:producer", "wm/producer", "ipro"];
    /// Remixer(s).
    Remixer = "remixer", Multi, track,
        id3: Text("TPE4"), mp4: Freeform("REMIXER"), vorbis: "REMIXER",
        aliases: ["tpe4", "remixer", "mixartist", "----:com.apple.itunes:remixer",
                  "wm/modifiedby"];

    // ---- Album ---------------------------------------------------------------------------
    /// Album artist as credited, for display (singular).
    AlbumArtist = "albumartist", Text, album,
        id3: Text("TPE2"), mp4: Text(*b"aART"), vorbis: "ALBUMARTIST",
        aliases: ["tpe2", "albumartist", "album artist", "album_artist", "aart",
                  "wm/albumartist"];
    /// Sort form of the display album artist.
    AlbumArtistSort = "albumartistsort", Text, album,
        id3: Text("TSO2"), mp4: Text(*b"soaa"), vorbis: "ALBUMARTISTSORT",
        aliases: ["tso2", "txxx:albumartistsort", "albumartistsort", "soaa",
                  "wm/albumartistsortorder"];
    /// Individual album artists (multi-valued).
    AlbumArtists = "albumartists", Multi, album,
        id3: Txxx("ALBUMARTISTS"), mp4: Freeform("ALBUMARTISTS"), vorbis: "ALBUMARTISTS",
        aliases: ["txxx:album artists", "albumartists"];
    /// Sort forms of the individual album artists.
    AlbumArtistsSort = "albumartistssort", Multi, album,
        id3: Txxx("ALBUMARTISTSSORT"), mp4: Freeform("ALBUMARTISTSSORT"),
        vorbis: "ALBUMARTISTSSORT",
        aliases: ["albumartistssort"];
    /// Album title.
    Album = "album", Text, album,
        id3: Text("TALB"), mp4: Text(*b"\xa9alb"), vorbis: "ALBUM",
        aliases: ["talb", "album", "©alb", "wm/albumtitle", "iprd"];
    /// Sort form of the album title.
    AlbumSort = "albumsort", Text, album,
        id3: Text("TSOA"), mp4: Text(*b"soal"), vorbis: "ALBUMSORT",
        aliases: ["tsoa", "albumsort", "soal", "wm/albumsortorder"];
    /// Release disambiguation, e.g. "Deluxe edition". Keeps editions apart in Navidrome.
    AlbumVersion = "albumversion", Text, album,
        id3: Txxx("ALBUMVERSION"), mp4: Freeform("ALBUMVERSION"), vorbis: "ALBUMVERSION",
        aliases: ["albumversion", "musicbrainz_albumcomment", "musicbrainz album comment"];
    /// Genre(s).
    Genre = "genre", Multi, album,
        id3: Text("TCON"), mp4: Text(*b"\xa9gen"), vorbis: "GENRE",
        aliases: ["tcon", "genre", "©gen", "wm/genre", "ignr"];
    /// Mood(s).
    Mood = "mood", Multi, album,
        id3: Text("TMOO"), mp4: Freeform("MOOD"), vorbis: "MOOD",
        aliases: ["tmoo", "mood", "----:com.apple.itunes:mood", "wm/mood"];
    /// Compilation flag. Navidrome expects it on every track of a various-artists release.
    Compilation = "compilation", Flag, track,
        id3: Text("TCMP"), mp4: Flag(*b"cpil"), vorbis: "COMPILATION",
        aliases: ["tcmp", "compilation", "cpil", "wm/iscompilation"];
    /// Track number.
    Track = "track", Number, track,
        id3: Pair("TRCK", Part::Number), mp4: Pair(*b"trkn", Part::Number), vorbis: "TRACKNUMBER",
        aliases: ["track", "trck", "tracknumber", "trkn", "wm/tracknumber", "itrk"];
    /// Number of tracks on the disc.
    TrackTotal = "tracktotal", Number, album,
        id3: Pair("TRCK", Part::Total), mp4: Pair(*b"trkn", Part::Total), vorbis: "TRACKTOTAL",
        aliases: ["tracktotal", "totaltracks"];
    /// Disc number.
    Disc = "disc", Number, track,
        id3: Pair("TPOS", Part::Number), mp4: Pair(*b"disk", Part::Number), vorbis: "DISCNUMBER",
        aliases: ["tpos", "disc", "discnumber", "disk", "wm/partofset"];
    /// Number of discs in the release.
    DiscTotal = "disctotal", Number, album,
        id3: Pair("TPOS", Part::Total), mp4: Pair(*b"disk", Part::Total), vorbis: "DISCTOTAL",
        aliases: ["disctotal", "totaldiscs"];
    /// Disc (medium) title.
    DiscSubtitle = "discsubtitle", Text, track,
        id3: Text("TSST"), mp4: Freeform("DISCSUBTITLE"), vorbis: "DISCSUBTITLE",
        aliases: ["tsst", "discsubtitle", "----:com.apple.itunes:discsubtitle", "setsubtitle",
                  "wm/setsubtitle"];
    /// Beats per minute.
    Bpm = "bpm", Number, track,
        id3: Text("TBPM"), mp4: Int(*b"tmpo"), vorbis: "BPM",
        aliases: ["tbpm", "bpm", "tmpo", "wm/beatsperminute"];
    /// Comment.
    Comment = "comment", Text, track,
        id3: Comment, mp4: Text(*b"\xa9cmt"), vorbis: "COMMENT",
        aliases: ["comm:description", "comment", "©cmt", "icmt"];
    /// Unsynchronised lyrics, as Picard keys them. Synced lyrics (`SYLT`, LRC) aren't
    /// modelled and are kept as they are.
    Lyrics = "lyrics", Text, track,
        id3: Lyrics, mp4: Text(*b"\xa9lyr"), vorbis: "LYRICS",
        aliases: ["lyrics", "unsyncedlyrics", "©lyr"];

    // ---- Dates (named and keyed as MusicBrainz Picard does) ------------------------------
    /// Date of the original release of this album (first release of the release group).
    OriginalDate = "originaldate", Date, track,
        id3: Date("TDOR"), mp4: Freeform("ORIGINALDATE"), vorbis: "ORIGINALDATE",
        aliases: ["tdor", "originaldate", "----:com.apple.itunes:originaldate",
                  "wm/originalreleasetime", "tory", "originalyear",
                  "----:com.apple.itunes:originalyear", "wm/originalreleaseyear", "origyear",
                  "----:com.apple.itunes:origyear"];
    /// The main date: what taggers show as "Year" or "Date". Picard writes the release date
    /// of this edition here.
    Date = "date", Date, track,
        id3: Date("TDRC"), mp4: Text(*b"\xa9day"), vorbis: "DATE",
        aliases: ["tdrc", "date", "©day", "year", "wm/year", "icrd", "tyer"];
    /// Explicit release date of this edition, alongside the main date.
    ReleaseDate = "releasedate", Date, track,
        id3: Date("TDRL"), mp4: Freeform("RELEASEDATE"), vorbis: "RELEASEDATE",
        aliases: ["tdrl", "releasedate"];

    // ---- Release details -----------------------------------------------------------------
    /// Catalogue number.
    CatalogNumber = "catalognumber", Text, track,
        id3: Txxx("CATALOGNUMBER"), mp4: Freeform("CATALOGNUMBER"), vorbis: "CATALOGNUMBER",
        aliases: ["txxx:catalognumber", "catalognumber", "----:com.apple.itunes:catalognumber",
                  "wm/catalogno"];
    /// MusicBrainz release type(s): album, single, compilation, live…
    ReleaseType = "releasetype", Multi, album,
        id3: Txxx("MusicBrainz Album Type"), mp4: Freeform("MusicBrainz Album Type"),
        vorbis: "RELEASETYPE",
        aliases: ["txxx:musicbrainz album type", "releasetype", "musicbrainz_albumtype",
                  "----:com.apple.itunes:musicbrainz album type", "musicbrainz/album type"];
    /// Release status: official, promotion, bootleg…
    ReleaseStatus = "releasestatus", Text, album,
        id3: Txxx("MusicBrainz Album Status"), mp4: Freeform("MusicBrainz Album Status"),
        vorbis: "RELEASESTATUS",
        aliases: ["txxx:musicbrainz album status", "releasestatus", "musicbrainz_albumstatus",
                  "----:com.apple.itunes:musicbrainz album status", "musicbrainz/album status"];
    /// Release country (ISO 3166 code).
    ReleaseCountry = "releasecountry", Text, album,
        id3: Txxx("MusicBrainz Album Release Country"),
        mp4: Freeform("MusicBrainz Album Release Country"), vorbis: "RELEASECOUNTRY",
        aliases: ["txxx:musicbrainz album release country", "releasecountry",
                  "----:com.apple.itunes:musicbrainz album release country",
                  "musicbrainz/album release country", "icnt"];
    /// Record label(s).
    RecordLabel = "recordlabel", Multi, album,
        id3: Text("TPUB"), mp4: Freeform("LABEL"), vorbis: "LABEL",
        aliases: ["tpub", "label", "publisher", "----:com.apple.itunes:label", "wm/publisher",
                  "organization"];
    /// Medium format: CD, Digital Media, 12" Vinyl…
    Media = "media", Text, album,
        id3: Text("TMED"), mp4: Freeform("MEDIA"), vorbis: "MEDIA",
        aliases: ["tmed", "media", "----:com.apple.itunes:media", "wm/media", "imed"];
    /// Release barcode.
    Barcode = "barcode", Text, track,
        id3: Txxx("BARCODE"), mp4: Freeform("BARCODE"), vorbis: "BARCODE",
        aliases: ["txxx:barcode", "barcode", "----:com.apple.itunes:barcode", "wm/barcode"];
    /// Amazon ASIN.
    Asin = "asin", Text, track,
        id3: Txxx("ASIN"), mp4: Freeform("ASIN"), vorbis: "ASIN",
        aliases: ["txxx:asin", "asin", "----:com.apple.itunes:asin"];
    /// ISRC of the recording.
    Isrc = "isrc", Multi, track,
        id3: Text("TSRC"), mp4: Freeform("ISRC"), vorbis: "ISRC",
        aliases: ["tsrc", "isrc", "----:com.apple.itunes:isrc", "wm/isrc"];
    /// Script of the track listing (ISO 15924).
    Script = "script", Text, track,
        id3: Txxx("SCRIPT"), mp4: Freeform("SCRIPT"), vorbis: "SCRIPT",
        aliases: ["txxx:script", "script", "----:com.apple.itunes:script", "wm/script"];
    /// Language of the lyrics (ISO 639-3).
    Language = "language", Text, track,
        id3: Text("TLAN"), mp4: Freeform("LANGUAGE"), vorbis: "LANGUAGE",
        aliases: ["tlan", "language", "----:com.apple.itunes:language", "wm/language", "ilng"];
    /// Recording disambiguation, shown as a subtitle.
    Subtitle = "subtitle", Text, track,
        id3: Text("TIT3"), mp4: Freeform("SUBTITLE"), vorbis: "SUBTITLE",
        aliases: ["tit3", "subtitle", "----:com.apple.itunes:subtitle", "wm/subtitle"];
    /// Grouping.
    Grouping = "grouping", Text, album,
        id3: Text("GRP1"), mp4: Text(*b"\xa9grp"), vorbis: "GROUPING",
        aliases: ["grp1", "grouping", "©grp", "wm/contentgroupdescription"];
    /// Work title.
    Work = "work", Text, track,
        id3: Txxx("WORK"), mp4: Text(*b"\xa9wrk"), vorbis: "WORK",
        aliases: ["txxx:work", "tit1", "work", "©wrk", "wm/work"];
    /// Musical key.
    Key = "key", Text, track,
        id3: Text("TKEY"), mp4: Freeform("initialkey"), vorbis: "KEY",
        aliases: ["tkey", "key", "initialkey", "----:com.apple.itunes:initialkey",
                  "wm/initialkey"];
    /// Copyright message.
    Copyright = "copyright", Text, track,
        id3: Text("TCOP"), mp4: Text(*b"cprt"), vorbis: "COPYRIGHT",
        aliases: ["tcop", "copyright", "cprt", "icop"];
    /// Licence URL or text.
    License = "license", Text, track,
        id3: Url("WCOP"), mp4: Freeform("LICENSE"), vorbis: "LICENSE",
        aliases: ["wcop", "txxx:license", "license", "----:com.apple.itunes:license"];
    /// Artist website.
    Website = "website", Text, track,
        id3: Url("WOAR"), mp4: Freeform("WEBSITE"), vorbis: "WEBSITE",
        aliases: ["woar", "website", "weblink", "wm/authorurl"];
    /// Person or software that encoded the file.
    EncodedBy = "encodedby", Text, track,
        id3: Text("TENC"), mp4: Text(*b"\xa9too"), vorbis: "ENCODEDBY",
        aliases: ["tenc", "encodedby", "©too", "wm/encodedby", "ienc"];
    /// Encoder settings.
    EncoderSettings = "encodersettings", Text, track,
        id3: Text("TSSE"), mp4: Freeform("ENCODERSETTINGS"), vorbis: "ENCODERSETTINGS",
        aliases: ["tsse", "encodersettings", "----:com.apple.itunes:encodersettings",
                  "wm/encodingsettings"];
    /// iTunes explicit-content advisory.
    ExplicitStatus = "explicitstatus", Text, track,
        id3: Txxx("ITUNESADVISORY"), mp4: Int(*b"rtng"), vorbis: "ITUNESADVISORY",
        aliases: ["itunesadvisory", "rtng"];

    // ---- Loudness ------------------------------------------------------------------------
    /// ReplayGain album gain, e.g. `-6.50 dB`.
    ReplayGainAlbumGain = "replaygain_album_gain", Text, album,
        id3: Txxx("REPLAYGAIN_ALBUM_GAIN"), mp4: Freeform("replaygain_album_gain"),
        vorbis: "REPLAYGAIN_ALBUM_GAIN",
        aliases: ["txxx:replaygain_album_gain", "replaygain_album_gain",
                  "----:com.apple.itunes:replaygain_album_gain"];
    /// ReplayGain album peak.
    ReplayGainAlbumPeak = "replaygain_album_peak", Text, album,
        id3: Txxx("REPLAYGAIN_ALBUM_PEAK"), mp4: Freeform("replaygain_album_peak"),
        vorbis: "REPLAYGAIN_ALBUM_PEAK",
        aliases: ["txxx:replaygain_album_peak", "replaygain_album_peak",
                  "----:com.apple.itunes:replaygain_album_peak"];
    /// ReplayGain track gain.
    ReplayGainTrackGain = "replaygain_track_gain", Text, track,
        id3: Txxx("REPLAYGAIN_TRACK_GAIN"), mp4: Freeform("replaygain_track_gain"),
        vorbis: "REPLAYGAIN_TRACK_GAIN",
        aliases: ["txxx:replaygain_track_gain", "replaygain_track_gain",
                  "----:com.apple.itunes:replaygain_track_gain"];
    /// ReplayGain track peak.
    ReplayGainTrackPeak = "replaygain_track_peak", Text, track,
        id3: Txxx("REPLAYGAIN_TRACK_PEAK"), mp4: Freeform("replaygain_track_peak"),
        vorbis: "REPLAYGAIN_TRACK_PEAK",
        aliases: ["txxx:replaygain_track_peak", "replaygain_track_peak",
                  "----:com.apple.itunes:replaygain_track_peak"];
    /// Opus R128 album gain (Q7.8 fixed point).
    R128AlbumGain = "r128_album_gain", Text, album,
        id3: Txxx("R128_ALBUM_GAIN"), mp4: Freeform("R128_ALBUM_GAIN"),
        vorbis: "R128_ALBUM_GAIN",
        aliases: ["r128_album_gain"];
    /// Opus R128 track gain (Q7.8 fixed point).
    R128TrackGain = "r128_track_gain", Text, track,
        id3: Txxx("R128_TRACK_GAIN"), mp4: Freeform("R128_TRACK_GAIN"),
        vorbis: "R128_TRACK_GAIN",
        aliases: ["r128_track_gain"];

    // ---- MusicBrainz identifiers ---------------------------------------------------------
    /// MusicBrainz recording ID. (Picard's `MUSICBRAINZ_TRACKID` means the recording.)
    MusicBrainzRecordingId = "musicbrainz_recordingid", Mbid, track,
        id3: Ufid, mp4: Freeform("MusicBrainz Track Id"), vorbis: "MUSICBRAINZ_TRACKID",
        aliases: ["ufid:http://musicbrainz.org", "musicbrainz_trackid", "musicbrainz track id",
                  "----:com.apple.itunes:musicbrainz track id", "musicbrainz/track id"];
    /// MusicBrainz release track ID.
    MusicBrainzTrackId = "musicbrainz_trackid", Mbid, track,
        id3: Txxx("MusicBrainz Release Track Id"), mp4: Freeform("MusicBrainz Release Track Id"),
        vorbis: "MUSICBRAINZ_RELEASETRACKID",
        aliases: ["txxx:musicbrainz release track id", "musicbrainz_releasetrackid",
                  "----:com.apple.itunes:musicbrainz release track id",
                  "musicbrainz/release track id"];
    /// MusicBrainz release ID.
    MusicBrainzAlbumId = "musicbrainz_albumid", Mbid, album,
        id3: Txxx("MusicBrainz Album Id"), mp4: Freeform("MusicBrainz Album Id"),
        vorbis: "MUSICBRAINZ_ALBUMID",
        aliases: ["txxx:musicbrainz album id", "musicbrainz_albumid", "musicbrainz album id",
                  "----:com.apple.itunes:musicbrainz album id", "musicbrainz/album id"];
    /// MusicBrainz release group ID.
    MusicBrainzReleaseGroupId = "musicbrainz_releasegroupid", Mbid, album,
        id3: Txxx("MusicBrainz Release Group Id"), mp4: Freeform("MusicBrainz Release Group Id"),
        vorbis: "MUSICBRAINZ_RELEASEGROUPID",
        aliases: ["txxx:musicbrainz release group id", "musicbrainz_releasegroupid",
                  "----:com.apple.itunes:musicbrainz release group id",
                  "musicbrainz/release group id"];
    /// MusicBrainz artist ID(s) of the track artists.
    MusicBrainzArtistId = "musicbrainz_artistid", MultiMbid, track,
        id3: Txxx("MusicBrainz Artist Id"), mp4: Freeform("MusicBrainz Artist Id"),
        vorbis: "MUSICBRAINZ_ARTISTID",
        aliases: ["txxx:musicbrainz artist id", "musicbrainz_artistid", "musicbrainz artist id",
                  "----:com.apple.itunes:musicbrainz artist id", "musicbrainz/artist id"];
    /// MusicBrainz artist ID(s) of the album artists.
    MusicBrainzAlbumArtistId = "musicbrainz_albumartistid", MultiMbid, album,
        id3: Txxx("MusicBrainz Album Artist Id"), mp4: Freeform("MusicBrainz Album Artist Id"),
        vorbis: "MUSICBRAINZ_ALBUMARTISTID",
        aliases: ["txxx:musicbrainz album artist id", "musicbrainz_albumartistid",
                  "musicbrainz album artist id",
                  "----:com.apple.itunes:musicbrainz album artist id",
                  "musicbrainz/album artist id"];
    /// MusicBrainz work ID.
    MusicBrainzWorkId = "musicbrainz_workid", Mbid, track,
        id3: Txxx("MusicBrainz Work Id"), mp4: Freeform("MusicBrainz Work Id"),
        vorbis: "MUSICBRAINZ_WORKID",
        aliases: ["txxx:musicbrainz work id", "musicbrainz_workid", "musicbrainz work id",
                  "----:com.apple.itunes:musicbrainz work id", "musicbrainz/work id"];
    /// MusicBrainz disc ID. Not a UUID: a 28-character base64-like string.
    MusicBrainzDiscId = "musicbrainz_discid", Text, track,
        id3: Txxx("MusicBrainz Disc Id"), mp4: Freeform("MusicBrainz Disc Id"),
        vorbis: "MUSICBRAINZ_DISCID",
        aliases: ["txxx:musicbrainz disc id", "musicbrainz_discid", "musicbrainz disc id",
                  "----:com.apple.itunes:musicbrainz disc id", "musicbrainz/disc id"];
    /// MusicBrainz composer ID(s).
    MusicBrainzComposerId = "musicbrainz_composerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Composer Id"), mp4: Freeform("MusicBrainz Composer Id"),
        vorbis: "MUSICBRAINZ_COMPOSERID",
        aliases: ["txxx:musicbrainz composer id", "musicbrainz_composerid",
                  "musicbrainz_composer_id", "----:com.apple.itunes:musicbrainz composer id",
                  "musicbrainz/composer id"];
    /// MusicBrainz lyricist ID(s).
    MusicBrainzLyricistId = "musicbrainz_lyricistid", MultiMbid, track,
        id3: Txxx("MusicBrainz Lyricist Id"), mp4: Freeform("MusicBrainz Lyricist Id"),
        vorbis: "MUSICBRAINZ_LYRICISTID",
        aliases: ["txxx:musicbrainz lyricist id", "musicbrainz_lyricistid",
                  "musicbrainz_lyricist_id", "----:com.apple.itunes:musicbrainz lyricist id",
                  "musicbrainz/lyricist id"];
    /// MusicBrainz director ID(s).
    MusicBrainzDirectorId = "musicbrainz_directorid", MultiMbid, track,
        id3: Txxx("MusicBrainz Director Id"), mp4: Freeform("MusicBrainz Director Id"),
        vorbis: "MUSICBRAINZ_DIRECTORID",
        aliases: ["txxx:musicbrainz director id", "musicbrainz_directorid",
                  "musicbrainz_director_id", "----:com.apple.itunes:musicbrainz director id",
                  "musicbrainz/director id"];
    /// MusicBrainz producer ID(s).
    MusicBrainzProducerId = "musicbrainz_producerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Producer Id"), mp4: Freeform("MusicBrainz Producer Id"),
        vorbis: "MUSICBRAINZ_PRODUCERID",
        aliases: ["txxx:musicbrainz producer id", "musicbrainz_producerid",
                  "musicbrainz_producer_id", "----:com.apple.itunes:musicbrainz producer id",
                  "musicbrainz/producer id"];
    /// MusicBrainz engineer ID(s).
    MusicBrainzEngineerId = "musicbrainz_engineerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Engineer Id"), mp4: Freeform("MusicBrainz Engineer Id"),
        vorbis: "MUSICBRAINZ_ENGINEERID",
        aliases: ["txxx:musicbrainz engineer id", "musicbrainz_engineerid",
                  "musicbrainz_engineer_id", "----:com.apple.itunes:musicbrainz engineer id",
                  "musicbrainz/engineer id"];
    /// MusicBrainz mixer ID(s).
    MusicBrainzMixerId = "musicbrainz_mixerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Mixer Id"), mp4: Freeform("MusicBrainz Mixer Id"),
        vorbis: "MUSICBRAINZ_MIXERID",
        aliases: ["txxx:musicbrainz mixer id", "musicbrainz_mixerid", "musicbrainz_mixer_id",
                  "----:com.apple.itunes:musicbrainz mixer id", "musicbrainz/mixer id"];
    /// MusicBrainz remixer ID(s).
    MusicBrainzRemixerId = "musicbrainz_remixerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Remixer Id"), mp4: Freeform("MusicBrainz Remixer Id"),
        vorbis: "MUSICBRAINZ_REMIXERID",
        aliases: ["txxx:musicbrainz remixer id", "musicbrainz_remixerid",
                  "musicbrainz_remixer_id", "----:com.apple.itunes:musicbrainz remixer id",
                  "musicbrainz/remixer id"];
    /// MusicBrainz DJ-mixer ID(s).
    MusicBrainzDjMixerId = "musicbrainz_djmixerid", MultiMbid, track,
        id3: Txxx("MusicBrainz DJMixer Id"), mp4: Freeform("MusicBrainz DJMixer Id"),
        vorbis: "MUSICBRAINZ_DJMIXERID",
        aliases: ["txxx:musicbrainz djmixer id", "musicbrainz_djmixerid",
                  "musicbrainz_djmixer_id", "----:com.apple.itunes:musicbrainz djmixer id",
                  "musicbrainz/djmixer id"];
    /// MusicBrainz conductor ID(s).
    MusicBrainzConductorId = "musicbrainz_conductorid", MultiMbid, track,
        id3: Txxx("MusicBrainz Conductor Id"), mp4: Freeform("MusicBrainz Conductor Id"),
        vorbis: "MUSICBRAINZ_CONDUCTORID",
        aliases: ["txxx:musicbrainz conductor id", "musicbrainz_conductorid",
                  "musicbrainz_conductor_id", "----:com.apple.itunes:musicbrainz conductor id",
                  "musicbrainz/conductor id"];
    /// MusicBrainz arranger ID(s).
    MusicBrainzArrangerId = "musicbrainz_arrangerid", MultiMbid, track,
        id3: Txxx("MusicBrainz Arranger Id"), mp4: Freeform("MusicBrainz Arranger Id"),
        vorbis: "MUSICBRAINZ_ARRANGERID",
        aliases: ["txxx:musicbrainz arranger id", "musicbrainz_arrangerid",
                  "musicbrainz_arranger_id", "----:com.apple.itunes:musicbrainz arranger id",
                  "musicbrainz/arranger id"];
}

impl Field {
    pub(crate) fn spec(self) -> &'static Spec {
        &SPECS[self as usize]
    }

    /// The canonical (Navidrome) name of this field, e.g. `albumartists`.
    #[must_use]
    pub fn name(self) -> &'static str {
        self.spec().name
    }

    /// How this field's values are interpreted.
    #[must_use]
    pub fn kind(self) -> FieldKind {
        self.spec().kind
    }

    /// Whether Navidrome treats this as an album-level field, which should hold the same
    /// value on every track of an album.
    #[must_use]
    pub fn is_album_level(self) -> bool {
        self.spec().album_level
    }

    /// Whether the field is meant to hold several values.
    #[must_use]
    pub fn is_multi_valued(self) -> bool {
        matches!(self.kind(), FieldKind::Multi | FieldKind::MultiMbid)
    }

    /// The aliases Navidrome accepts for this field, lower case.
    #[must_use]
    pub fn aliases(self) -> &'static [&'static str] {
        self.spec().aliases
    }

    /// Look up the field a raw tag key maps to, case-insensitively.
    ///
    /// `key` is a key in Navidrome's notation: a Vorbis or APE field name (`ALBUMARTIST`),
    /// an ID3v2 frame (`TPE2`, `TXXX:ARTISTS`), an MP4 atom (`©alb`,
    /// `----:com.apple.iTunes:ARTISTS`), and so on.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Field> {
        ALIASES.get(key.to_lowercase().as_str()).copied()
    }
}

/// Canonical names, for the common exact-case lookup (saved data, CLI arguments).
static NAMES: LazyLock<HashMap<&'static str, Field>> =
    LazyLock::new(|| Field::ALL.iter().map(|&f| (f.name(), f)).collect());

static ALIASES: LazyLock<HashMap<&'static str, Field>> = LazyLock::new(|| {
    let mut map = HashMap::new();
    for &field in Field::ALL {
        for alias in field.aliases() {
            map.insert(*alias, field);
        }
    }
    map
});

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Error returned when parsing an unknown field name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownField(pub String);

impl fmt::Display for UnknownField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unknown tag field `{}`", self.0)
    }
}

impl std::error::Error for UnknownField {}

impl FromStr for Field {
    type Err = UnknownField;

    /// Parse a canonical field name, case-insensitively.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Some(&field) = NAMES.get(s) {
            return Ok(field);
        }
        Field::ALL
            .iter()
            .copied()
            .find(|f| f.name().eq_ignore_ascii_case(s))
            .ok_or_else(|| UnknownField(s.to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_line_up_with_variants() {
        assert_eq!(SPECS.len(), Field::ALL.len());
        for (i, field) in Field::ALL.iter().enumerate() {
            assert_eq!(*field as usize, i);
        }
    }

    #[test]
    fn names_are_unique_and_parse_back() {
        for &field in Field::ALL {
            assert_eq!(field.name().parse::<Field>(), Ok(field));
        }
    }

    #[test]
    fn aliases_are_lowercase_and_unambiguous() {
        let mut seen: HashMap<&str, Field> = HashMap::new();
        for &field in Field::ALL {
            for alias in field.aliases() {
                assert_eq!(*alias, alias.to_lowercase(), "{field}: alias `{alias}`");
                if let Some(other) = seen.insert(alias, field) {
                    assert_eq!(
                        other, field,
                        "alias `{alias}` claimed by {other} and {field}"
                    );
                }
            }
        }
    }

    /// Every key we write must read back as the same field, both in our reader and in
    /// Navidrome, or a round trip would silently move data into another field.
    #[test]
    fn written_keys_read_back_as_the_same_field() {
        let itunes = |name: &str| format!("----:{ITUNES_MEAN}:{name}");
        for &field in Field::ALL {
            let spec = field.spec();
            assert_eq!(
                Field::from_key(spec.vorbis),
                Some(field),
                "{field}: Vorbis/APE key"
            );

            let id3_candidates: Vec<String> = match spec.id3 {
                Id3Key::Text(id) | Id3Key::Date(id) | Id3Key::Url(id) => vec![id.to_owned()],
                Id3Key::Txxx(desc) => vec![format!("TXXX:{desc}"), desc.to_owned()],
                Id3Key::Tipl(role) => vec![format!("TIPL:{role}")],
                Id3Key::Ufid => vec![format!("UFID:{MUSICBRAINZ_UFID_OWNER}")],
                Id3Key::Comment => vec!["comment".to_owned()],
                Id3Key::Lyrics => vec!["lyrics".to_owned()],
                // A combined number/total frame reads as the number field. The total half is
                // split out by the reader; checked below.
                Id3Key::Pair(..) => continue,
            };
            assert!(
                id3_candidates
                    .iter()
                    .any(|k| Field::from_key(k) == Some(field)),
                "{field}: ID3v2 key {id3_candidates:?}"
            );

            let mp4_candidates: Vec<String> = match spec.mp4 {
                Mp4Key::Text(atom) | Mp4Key::Flag(atom) | Mp4Key::Int(atom) => {
                    vec![atom.iter().map(|&b| char::from(b)).collect()]
                }
                Mp4Key::Freeform(name) => vec![itunes(name), name.to_owned()],
                Mp4Key::Pair(..) => continue,
            };
            assert!(
                mp4_candidates
                    .iter()
                    .any(|k| Field::from_key(k) == Some(field)),
                "{field}: MP4 key {mp4_candidates:?}"
            );
        }
    }

    #[test]
    fn pair_frames_cover_number_and_total() {
        for (number, total) in [
            (Field::Track, Field::TrackTotal),
            (Field::Disc, Field::DiscTotal),
        ] {
            let (Id3Key::Pair(a, Part::Number), Id3Key::Pair(b, Part::Total)) =
                (number.spec().id3, total.spec().id3)
            else {
                panic!("{number}/{total} must be an ID3 pair");
            };
            assert_eq!(a, b);
            assert_eq!(Field::from_key(a), Some(number));
        }
    }

    #[test]
    fn dates_follow_picard() {
        for key in ["DATE", "TDRC", "©day", "Year", "ICRD"] {
            assert_eq!(Field::from_key(key), Some(Field::Date), "{key}");
        }
        assert_eq!(Field::from_key("TDRL"), Some(Field::ReleaseDate));
        assert_eq!(Field::from_key("RELEASEDATE"), Some(Field::ReleaseDate));
        assert_eq!(Field::from_key("TDOR"), Some(Field::OriginalDate));
        assert_eq!(Field::from_key("originalyear"), Some(Field::OriginalDate));
    }
}
